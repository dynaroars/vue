use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// Page dimensions in PDF points (1 pt = 1/72 inch).
#[derive(Clone, Copy, Debug)]
pub struct PageSize {
    pub width_pt: f64,
    pub height_pt: f64,
}

impl Default for PageSize {
    fn default() -> Self {
        Self {
            width_pt: 612.0,
            height_pt: 792.0,
        }
    }
}

/// A single word bounding box extracted from `pdftotext -tsv`, in PDF points.
#[derive(Clone, Debug)]
pub struct TextWord {
    pub x_pt: f64,
    pub y_pt: f64,
    pub w_pt: f64,
    pub h_pt: f64,
    pub line_key: (u32, u32, u32), // (par_num, block_num, line_num)
    pub text: String,
}

/// Target of a clickable PDF link annotation.
#[derive(Clone, Debug, PartialEq)]
pub enum LinkTarget {
    Uri(String),
    GotoPage { page: usize, y_pt: Option<f64> },
    RemoteFile { path: String, page: Option<usize> },
    NamedAction(String),
}

impl LinkTarget {
    pub fn display_label(&self) -> String {
        match self {
            LinkTarget::Uri(u) => u.clone(),
            LinkTarget::GotoPage { page, .. } => format!("-> Page {page}"),
            LinkTarget::RemoteFile {
                path,
                page: Some(p),
            } => format!("{path} (p.{p})"),
            LinkTarget::RemoteFile { path, page: None } => path.clone(),
            LinkTarget::NamedAction(name) => name.clone(),
        }
    }
}

/// A clickable link annotation bounding box in top-left PDF points.
#[derive(Clone, Debug, PartialEq)]
pub struct PdfLink {
    pub x_pt: f64,
    pub y_pt: f64,
    pub w_pt: f64,
    pub h_pt: f64,
    pub target: LinkTarget,
}

/// Rasterized RGB24 page image.
#[derive(Clone)]
pub struct RenderedPage {
    pub width: usize,
    pub height: usize,
    pub rgb: Arc<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RenderKey {
    page: usize, // 1-based
    dpi: u32,
    generation: u64,
}

struct RenderJob {
    key: RenderKey,
    path: PathBuf,
}

struct WorkerShared {
    queue: VecDeque<RenderJob>,
    shutdown: bool,
    generation: u64,
    completed: Vec<(RenderKey, Result<RenderedPage, String>)>,
}

pub struct PdfDoc {
    pub path: PathBuf,
    pub page_count: usize,
    pub page_sizes: Vec<PageSize>,
    pub generation: u64,
    cache: HashMap<(usize, u32), RenderedPage>,
    cache_order: VecDeque<(usize, u32)>,
    in_flight: HashSet<(usize, u32)>,
    worker: Arc<(Mutex<WorkerShared>, Condvar)>,
    last_mtime: Option<SystemTime>,
    last_len: u64,
    pending_reload_since: Option<Instant>,
    word_cache: HashMap<usize, Vec<TextWord>>,
    link_cache: HashMap<usize, Vec<PdfLink>>,
}

const MAX_CACHE_PAGES: usize = 16;

impl PdfDoc {
    pub fn open(path: PathBuf) -> Result<Self, String> {
        if !path.exists() {
            return Err(format!("PDF not found: {}", path.display()));
        }
        let (page_count, page_sizes) = query_pdfinfo(&path)?;
        let (last_mtime, last_len) = file_stamp(&path);

        let worker = Arc::new((
            Mutex::new(WorkerShared {
                queue: VecDeque::new(),
                shutdown: false,
                generation: 1,
                completed: Vec::new(),
            }),
            Condvar::new(),
        ));

        let worker_bg = Arc::clone(&worker);
        thread::spawn(move || worker_loop(worker_bg));

        Ok(Self {
            path,
            page_count,
            page_sizes,
            generation: 1,
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            in_flight: HashSet::new(),
            worker,
            last_mtime,
            last_len,
            pending_reload_since: None,
            word_cache: HashMap::new(),
            link_cache: HashMap::new(),
        })
    }

    pub fn page_size(&self, page: usize) -> PageSize {
        if page == 0 || page > self.page_sizes.len() {
            return self.page_sizes.first().copied().unwrap_or_default();
        }
        self.page_sizes[page - 1]
    }

    pub fn page_words(&mut self, page: usize) -> &[TextWord] {
        if !self.word_cache.contains_key(&page) {
            let words = extract_words(&self.path, Some(page))
                .remove(&page)
                .unwrap_or_default();
            self.word_cache.insert(page, words);
        }
        &self.word_cache[&page]
    }

    pub fn cached_page_words(&self, page: usize) -> Option<&[TextWord]> {
        self.word_cache.get(&page).map(Vec::as_slice)
    }

    pub fn page_links(&mut self, page: usize) -> &[PdfLink] {
        if !self.link_cache.contains_key(&page) {
            let links = extract_page_links(&self.path, page);
            self.link_cache.insert(page, links);
        }
        &self.link_cache[&page]
    }

    /// Returns the best cached render for `page` (exact `dpi` if available, else nearest dpi).
    pub fn get_cached(&self, page: usize, dpi: u32) -> Option<(&RenderedPage, bool)> {
        if let Some(img) = self.cache.get(&(page, dpi)) {
            return Some((img, true));
        }
        let mut best: Option<&RenderedPage> = None;
        let mut best_diff = u32::MAX;
        for (&(p, d), img) in &self.cache {
            if p == page {
                let diff = d.abs_diff(dpi);
                if diff < best_diff {
                    best_diff = diff;
                    best = Some(img);
                }
            }
        }
        best.map(|img| (img, false))
    }

    /// Drop queued/in-flight renders (e.g. stale intermediate DPIs during window resize)
    /// while keeping already-cached pages for instant scaled preview.
    pub fn cancel_pending_renders(&mut self) {
        self.generation += 1;
        self.in_flight.clear();
        let (lock, _) = &*self.worker;
        let mut st = lock.lock().unwrap();
        st.generation = self.generation;
        st.queue.clear();
        st.completed.clear();
    }

    /// Request rendering `page` at `dpi`. Priority requests jump to the front of the queue.
    pub fn request_render(&mut self, page: usize, dpi: u32, priority: bool) {
        if page == 0 || page > self.page_count {
            return;
        }
        if self.cache.contains_key(&(page, dpi)) || !self.in_flight.insert((page, dpi)) {
            return;
        }
        let job = RenderJob {
            key: RenderKey {
                page,
                dpi,
                generation: self.generation,
            },
            path: self.path.clone(),
        };
        let (lock, cvar) = &*self.worker;
        let mut st = lock.lock().unwrap();
        if priority {
            st.queue.push_front(job);
        } else {
            st.queue.push_back(job);
        }
        cvar.notify_one();
    }

    /// Drain completed renders from the worker thread. Returns true if any new page arrived.
    pub fn poll_completed(&mut self) -> bool {
        let mut got = false;
        let completed = {
            let (lock, _) = &*self.worker;
            let mut st = lock.lock().unwrap();
            std::mem::take(&mut st.completed)
        };
        for (key, img) in completed {
            if key.generation != self.generation {
                continue;
            }
            self.in_flight.remove(&(key.page, key.dpi));
            match img {
                Ok(img) => {
                    self.insert_cache(key.page, key.dpi, img);
                    got = true;
                }
                Err(err) => eprintln!("vue: page {}: {err}", key.page),
            }
        }
        got
    }

    fn insert_cache(&mut self, page: usize, dpi: u32, img: RenderedPage) {
        let k = (page, dpi);
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.cache.entry(k) {
            e.insert(img);
            return;
        }
        while self.cache.len() >= MAX_CACHE_PAGES {
            if let Some(old) = self.cache_order.pop_front() {
                self.cache.remove(&old);
            } else {
                break;
            }
        }
        self.cache.insert(k, img);
        self.cache_order.push_back(k);
    }

    /// Check if the underlying PDF file changed on disk (with 150ms debounce so we don't read
    /// half-written files during `pdflatex` / `typst compile`).
    pub fn check_file_changed(&mut self, immediate: bool) -> bool {
        let (mtime, len) = file_stamp(&self.path);
        if len == 0 {
            return false;
        }
        if mtime != self.last_mtime || len != self.last_len {
            self.last_mtime = mtime;
            self.last_len = len;
            self.pending_reload_since = Some(Instant::now());
        }
        if let Some(since) = self.pending_reload_since
            && (immediate || since.elapsed() >= Duration::from_millis(150))
        {
            self.pending_reload_since = None;
            return self.reload().is_ok();
        }
        false
    }

    pub fn reload(&mut self) -> Result<(), String> {
        let (page_count, page_sizes) = query_pdfinfo(&self.path)?;
        self.page_count = page_count;
        self.page_sizes = page_sizes;
        self.cancel_pending_renders();
        self.pending_reload_since = None;
        self.cache.clear();
        self.cache_order.clear();
        self.word_cache.clear();
        self.link_cache.clear();
        let (mtime, len) = file_stamp(&self.path);
        self.last_mtime = mtime;
        self.last_len = len;

        Ok(())
    }

    pub fn search(&mut self, query: &str) -> Vec<SearchMatch> {
        let query = query
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let mut hits = Vec::new();
        if query.is_empty() {
            return hits;
        }
        // One Poppler invocation for the document, including pages without text.
        if self.word_cache.len() < self.page_count {
            self.word_cache.extend(extract_words(&self.path, None));
        }
        for page in 1..=self.page_count {
            if let Some(words) = self.cached_page_words(page) {
                search_words(page, words, &query, &mut hits);
            }
        }
        hits
    }
}

impl Drop for PdfDoc {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.worker;
        if let Ok(mut st) = lock.lock() {
            st.shutdown = true;
            cvar.notify_all();
        }
    }
}

fn worker_loop(shared: Arc<(Mutex<WorkerShared>, Condvar)>) {
    loop {
        let job = {
            let (lock, cvar) = &*shared;
            let mut st = lock.lock().unwrap();
            while st.queue.is_empty() && !st.shutdown {
                st = cvar.wait(st).unwrap();
            }
            if st.shutdown {
                return;
            }
            st.queue.pop_front()
        };

        let Some(job) = job else {
            continue;
        };

        // Drop stale jobs from older generations.
        {
            let (lock, _) = &*shared;
            let st = lock.lock().unwrap();
            if job.key.generation != st.generation {
                continue;
            }
        }

        let result = render_page_ppm(&job.path, job.key.page, job.key.dpi);
        let (lock, _) = &*shared;
        let mut st = lock.lock().unwrap();
        if job.key.generation == st.generation {
            st.completed.push((job.key, result));
        }
    }
}

fn file_stamp(path: &Path) -> (Option<SystemTime>, u64) {
    match fs::metadata(path) {
        Ok(m) => (m.modified().ok(), m.len()),
        Err(_) => (None, 0),
    }
}

fn query_pdfinfo(path: &Path) -> Result<(usize, Vec<PageSize>), String> {
    let out = Command::new("pdfinfo")
        .args(["-f", "1", "-l", "2147483647"])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Failed to run `pdfinfo`: {e} (install poppler-utils)"))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("pdfinfo failed: {}", err.trim()));
    }

    let text = String::from_utf8_lossy(&out.stdout);
    let mut sizes = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Pages:") {
            let count: usize = rest.trim().parse().map_err(|_| "Invalid page count")?;
            sizes.resize(count, PageSize::default());
            continue;
        }
        let Some(rest) = line.strip_prefix("Page ") else {
            continue;
        };
        let Some((number, field)) = rest.trim_start().split_once(' ') else {
            continue;
        };
        let Ok(page) = number.parse::<usize>() else {
            continue;
        };
        let Some(size) = page.checked_sub(1).and_then(|i| sizes.get_mut(i)) else {
            continue;
        };
        if let Some(value) = field.strip_prefix("size:") {
            *size = parse_page_size(value).ok_or("Invalid PDF page dimensions")?;
        } else if let Some(value) = field.strip_prefix("rot:")
            && matches!(value.trim(), "90" | "270")
        {
            std::mem::swap(&mut size.width_pt, &mut size.height_pt);
        }
    }
    if sizes.is_empty() {
        return Err("PDF has 0 pages or could not be parsed".to_string());
    }
    Ok((sizes.len(), sizes))
}

fn parse_page_size(s: &str) -> Option<PageSize> {
    // Format: "612 x 792 pts (letter)"
    let mut parts = s.split_whitespace();
    let w: f64 = parts.next()?.parse().ok()?;
    let x = parts.next()?;
    if x != "x" {
        return None;
    }
    let h: f64 = parts.next()?.parse().ok()?;
    if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
        Some(PageSize {
            width_pt: w,
            height_pt: h,
        })
    } else {
        None
    }
}

fn render_page_ppm(path: &Path, page: usize, dpi: u32) -> Result<RenderedPage, String> {
    let page_str = page.to_string();
    let dpi_str = dpi.to_string();
    let out = Command::new("pdftoppm")
        .args([
            "-r",
            &dpi_str,
            "-f",
            &page_str,
            "-l",
            &page_str,
            "-singlefile",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Failed to run `pdftoppm`: {e}"))?;

    if !out.status.success() {
        return Err(format!(
            "pdftoppm failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let (width, height, rgb) = parse_p6_ppm(&out.stdout)?;
    Ok(RenderedPage {
        width,
        height,
        rgb: Arc::new(rgb),
    })
}

/// Parse binary PPM (`P6`) header and return `(width, height, rgb_bytes)`.
fn parse_p6_ppm(data: &[u8]) -> Result<(usize, usize, Vec<u8>), String> {
    let mut i = 0;
    let next_token = |i: &mut usize| -> Option<&[u8]> {
        while *i < data.len() {
            if data[*i] == b'#' {
                while *i < data.len() && data[*i] != b'\n' {
                    *i += 1;
                }
            } else if data[*i].is_ascii_whitespace() {
                *i += 1;
            } else {
                break;
            }
        }
        let start = *i;
        while *i < data.len() && !data[*i].is_ascii_whitespace() {
            *i += 1;
        }
        if *i > start {
            Some(&data[start..*i])
        } else {
            None
        }
    };

    let magic = next_token(&mut i).ok_or("Empty PPM output")?;
    if magic != b"P6" {
        return Err("Unexpected PPM magic (expected P6)".to_string());
    }
    let w: usize = std::str::from_utf8(next_token(&mut i).ok_or("Missing PPM width")?)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or("Invalid PPM width")?;
    let h: usize = std::str::from_utf8(next_token(&mut i).ok_or("Missing PPM height")?)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or("Invalid PPM height")?;
    let maxval: usize = std::str::from_utf8(next_token(&mut i).ok_or("Missing PPM maxval")?)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or("Invalid PPM maxval")?;
    if maxval != 255 {
        return Err(format!("Unsupported PPM maxval {maxval}"));
    }
    // Skip single whitespace byte after maxval.
    if i < data.len() && data[i].is_ascii_whitespace() {
        i += 1;
    }
    let expected = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(3))
        .filter(|&n| n != 0)
        .ok_or("Invalid PPM dimensions")?;
    if data.len() - i < expected {
        return Err("Truncated PPM pixel data".to_string());
    }
    Ok((w, h, data[i..i + expected].to_vec()))
}

pub struct SearchMatch {
    pub page: usize,
    first: usize,
    last: usize,
    // Poppler gives word boxes. Estimate partial word bounds by character count.
    start: f64,
    end: f64,
}

impl SearchMatch {
    pub fn rects(&self, words: &[TextWord]) -> impl Iterator<Item = (f64, f64, f64, f64)> {
        (self.first..=self.last).map(move |i| {
            let word = &words[i];
            let start = if i == self.first { self.start } else { 0.0 };
            let end = if i == self.last { self.end } else { 1.0 };
            (
                word.x_pt + start * word.w_pt,
                word.y_pt,
                (end - start) * word.w_pt,
                word.h_pt,
            )
        })
    }
}

fn search_words(page: usize, words: &[TextWord], query: &str, hits: &mut Vec<SearchMatch>) {
    let mut text = String::new();
    let mut offsets = Vec::with_capacity(words.len());
    for word in words {
        if !text.is_empty() {
            text.push(' ');
        }
        offsets.push(text.len());
        text.push_str(&word.text.to_lowercase());
    }
    for (pos, _) in text.match_indices(query) {
        let end = pos + query.len();
        let first = offsets.partition_point(|&x| x <= pos) - 1;
        let last = offsets.partition_point(|&x| x < end) - 1;
        let fraction = |i: usize, at: usize| {
            let limit = offsets.get(i + 1).map_or(text.len(), |x| x - 1);
            let word = &text[offsets[i]..limit];
            word[..at - offsets[i]].chars().count() as f64 / word.chars().count() as f64
        };
        hits.push(SearchMatch {
            page,
            first,
            last,
            start: fraction(first, pos),
            end: fraction(last, end),
        });
    }
}

fn extract_words(path: &Path, page: Option<usize>) -> HashMap<usize, Vec<TextWord>> {
    let mut cmd = Command::new("pdftotext");
    cmd.arg("-tsv");
    if let Some(page) = page {
        let n = page.to_string();
        cmd.args(["-f", &n, "-l", &n]);
    }
    let Ok(mut child) = cmd
        .arg(path)
        .arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return HashMap::new();
    };
    let pages = parse_tsv_words(BufReader::new(child.stdout.take().unwrap()));
    if child.wait().is_ok_and(|status| status.success()) {
        pages
    } else {
        HashMap::new()
    }
}

fn parse_tsv_words(mut tsv: impl BufRead) -> HashMap<usize, Vec<TextWord>> {
    let mut pages = HashMap::<usize, Vec<TextWord>>::new();
    let mut row = String::new();
    loop {
        row.clear();
        match tsv.read_line(&mut row) {
            Ok(0) => break,
            Err(_) => return HashMap::new(),
            Ok(_) => {}
        }
        let line = row.trim_end_matches(['\r', '\n']);
        let mut cols = line.splitn(12, '\t');
        let Some(level) = cols.next() else { continue };
        let Ok(page) = cols.next().unwrap_or("").parse::<usize>() else {
            continue;
        };
        if level == "1" {
            pages.entry(page).or_default();
        }
        if level != "5" {
            continue;
        }
        let Ok(par) = cols.next().unwrap_or("").parse::<u32>() else {
            continue;
        };
        let Ok(block) = cols.next().unwrap_or("").parse::<u32>() else {
            continue;
        };
        let Ok(line_num) = cols.next().unwrap_or("").parse::<u32>() else {
            continue;
        };
        let Some(_word_num) = cols.next() else {
            continue;
        };
        let Ok(left) = cols.next().unwrap_or("").parse::<f64>() else {
            continue;
        };
        let Ok(top) = cols.next().unwrap_or("").parse::<f64>() else {
            continue;
        };
        let Ok(width) = cols.next().unwrap_or("").parse::<f64>() else {
            continue;
        };
        let Ok(height) = cols.next().unwrap_or("").parse::<f64>() else {
            continue;
        };
        let Some(_conf) = cols.next() else { continue };
        let Some(text) = cols.next() else { continue };
        if text.is_empty() {
            continue;
        }
        pages.entry(page).or_default().push(TextWord {
            x_pt: left,
            y_pt: top,
            w_pt: width,
            h_pt: height,
            line_key: (par, block, line_num),
            text: text.to_string(),
        });
    }
    pages
}

/// Join selected words in reading order, inserting spaces within a line and newlines across lines.
pub fn join_selected_words(words: &[TextWord], start: usize, end: usize) -> String {
    if words.is_empty() {
        return String::new();
    }
    let lo = start.min(end).min(words.len() - 1);
    let hi = start.max(end).min(words.len() - 1);
    let mut out = String::new();
    for i in lo..=hi {
        if i > lo {
            if words[i].line_key == words[i - 1].line_key {
                out.push(' ');
            } else {
                out.push('\n');
            }
        }
        out.push_str(&words[i].text);
    }
    out
}

#[repr(C)]
struct GList {
    data: *mut c_void,
    next: *mut GList,
    prev: *mut GList,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PopplerRectangle {
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
}

#[repr(C)]
struct PopplerLinkMapping {
    area: PopplerRectangle,
    action: *mut c_void,
}

#[repr(C)]
struct PopplerActionAny {
    action_type: c_int,
    title: *const c_char,
}

#[repr(C)]
struct PopplerActionUri {
    action_type: c_int,
    title: *const c_char,
    uri: *const c_char,
}

#[repr(C)]
struct PopplerActionGotoDest {
    action_type: c_int,
    title: *const c_char,
    dest: *const PopplerDest,
}

#[repr(C)]
struct PopplerActionGotoRemote {
    action_type: c_int,
    title: *const c_char,
    file_name: *const c_char,
    dest: *const PopplerDest,
}

#[repr(C)]
struct PopplerActionLaunch {
    action_type: c_int,
    title: *const c_char,
    file_name: *const c_char,
    params: *const c_char,
}

#[repr(C)]
struct PopplerActionNamed {
    action_type: c_int,
    title: *const c_char,
    named_dest: *const c_char,
}

#[repr(C)]
struct PopplerDest {
    dest_type: c_int,
    page_num: c_int,
    left: f64,
    bottom: f64,
    right: f64,
    top: f64,
    zoom: f64,
    named_dest: *const c_char,
    flags: c_uint,
}

const POPPLER_ACTION_GOTO_DEST: c_int = 2;
const POPPLER_ACTION_GOTO_REMOTE: c_int = 3;
const POPPLER_ACTION_LAUNCH: c_int = 4;
const POPPLER_ACTION_URI: c_int = 5;
const POPPLER_ACTION_NAMED: c_int = 6;

const POPPLER_DEST_XYZ: c_int = 1;
const POPPLER_DEST_FITH: c_int = 3;
const POPPLER_DEST_FITR: c_int = 5;
const POPPLER_DEST_FITBH: c_int = 7;
const POPPLER_DEST_NAMED: c_int = 9;

struct PopplerGlib {
    document_new_from_file: unsafe extern "C" fn(
        uri: *const c_char,
        password: *const c_char,
        error: *mut *mut c_void,
    ) -> *mut c_void,
    document_get_page: unsafe extern "C" fn(doc: *mut c_void, index: c_int) -> *mut c_void,
    document_find_dest:
        unsafe extern "C" fn(doc: *mut c_void, link_name: *const c_char) -> *mut PopplerDest,
    page_get_size: unsafe extern "C" fn(page: *mut c_void, width: *mut f64, height: *mut f64),
    page_get_link_mapping: unsafe extern "C" fn(page: *mut c_void) -> *mut GList,
    page_free_link_mapping: unsafe extern "C" fn(list: *mut GList),
    dest_free: unsafe extern "C" fn(dest: *mut PopplerDest),
    g_object_unref: unsafe extern "C" fn(obj: *mut c_void),
    g_error_free: unsafe extern "C" fn(err: *mut c_void),
    g_filename_to_uri: unsafe extern "C" fn(
        filename: *const c_char,
        hostname: *const c_char,
        error: *mut *mut c_void,
    ) -> *mut c_char,
    g_free: unsafe extern "C" fn(mem: *mut c_void),
}

// Function pointers loaded from a process-lifetime dlopen handle are safe to share across threads.
unsafe impl Sync for PopplerGlib {}
unsafe impl Send for PopplerGlib {}

fn poppler_glib() -> Option<&'static PopplerGlib> {
    static LIB: OnceLock<Option<PopplerGlib>> = OnceLock::new();
    LIB.get_or_init(|| unsafe {
        let handle = libc::dlopen(
            c"libpoppler-glib.so.8".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        if handle.is_null() {
            return None;
        }
        macro_rules! load_sym {
            ($name:literal, $ty:ty) => {{
                let ptr = libc::dlsym(handle, $name.as_ptr());
                if ptr.is_null() {
                    return None;
                }
                std::mem::transmute::<*mut c_void, $ty>(ptr)
            }};
        }
        Some(PopplerGlib {
            document_new_from_file: load_sym!(
                c"poppler_document_new_from_file",
                unsafe extern "C" fn(*const c_char, *const c_char, *mut *mut c_void) -> *mut c_void
            ),
            document_get_page: load_sym!(
                c"poppler_document_get_page",
                unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void
            ),
            document_find_dest: load_sym!(
                c"poppler_document_find_dest",
                unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut PopplerDest
            ),
            page_get_size: load_sym!(
                c"poppler_page_get_size",
                unsafe extern "C" fn(*mut c_void, *mut f64, *mut f64)
            ),
            page_get_link_mapping: load_sym!(
                c"poppler_page_get_link_mapping",
                unsafe extern "C" fn(*mut c_void) -> *mut GList
            ),
            page_free_link_mapping: load_sym!(
                c"poppler_page_free_link_mapping",
                unsafe extern "C" fn(*mut GList)
            ),
            dest_free: load_sym!(c"poppler_dest_free", unsafe extern "C" fn(*mut PopplerDest)),
            g_object_unref: load_sym!(c"g_object_unref", unsafe extern "C" fn(*mut c_void)),
            g_error_free: load_sym!(c"g_error_free", unsafe extern "C" fn(*mut c_void)),
            g_filename_to_uri: load_sym!(
                c"g_filename_to_uri",
                unsafe extern "C" fn(*const c_char, *const c_char, *mut *mut c_void) -> *mut c_char
            ),
            g_free: load_sym!(c"g_free", unsafe extern "C" fn(*mut c_void)),
        })
    })
    .as_ref()
}

unsafe fn cstr_to_string(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    if s.is_empty() { None } else { Some(s) }
}

unsafe fn resolve_dest(
    api: &PopplerGlib,
    doc: *mut c_void,
    dest: *const PopplerDest,
) -> Option<(usize, Option<f64>)> {
    if dest.is_null() {
        return None;
    }
    let d = unsafe { &*dest };
    if d.dest_type == POPPLER_DEST_NAMED {
        if d.named_dest.is_null() {
            return None;
        }
        let resolved = unsafe { (api.document_find_dest)(doc, d.named_dest) };
        if resolved.is_null() {
            return None;
        }
        let res = unsafe { resolve_dest_direct(api, doc, &*resolved) };
        unsafe { (api.dest_free)(resolved) };
        res
    } else {
        unsafe { resolve_dest_direct(api, doc, d) }
    }
}

unsafe fn resolve_dest_direct(
    api: &PopplerGlib,
    doc: *mut c_void,
    d: &PopplerDest,
) -> Option<(usize, Option<f64>)> {
    if d.page_num <= 0 {
        return None;
    }
    let page_num = d.page_num as usize;
    let has_top = match d.dest_type {
        POPPLER_DEST_XYZ => (d.flags & 2) != 0,
        POPPLER_DEST_FITH | POPPLER_DEST_FITR | POPPLER_DEST_FITBH => true,
        _ => false,
    };
    let y_pt = if has_top && d.top.is_finite() {
        let target_page = unsafe { (api.document_get_page)(doc, d.page_num - 1) };
        if !target_page.is_null() {
            let mut w = 0.0;
            let mut h = 0.0;
            unsafe {
                (api.page_get_size)(target_page, &mut w, &mut h);
                (api.g_object_unref)(target_page);
            }
            if h > 0.0 {
                Some((h - d.top).clamp(0.0, h))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };
    Some((page_num, y_pt))
}

pub fn extract_page_links(path: &Path, page: usize) -> Vec<PdfLink> {
    if page == 0 {
        return Vec::new();
    }
    let Some(api) = poppler_glib() else {
        return Vec::new();
    };
    let abs_path = fs::canonicalize(path).unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    });
    let Ok(c_path) = CString::new(abs_path.as_os_str().as_encoded_bytes()) else {
        return Vec::new();
    };

    unsafe {
        let mut err: *mut c_void = ptr::null_mut();
        let uri = (api.g_filename_to_uri)(c_path.as_ptr(), ptr::null(), &mut err);
        if !err.is_null() {
            (api.g_error_free)(err);
            err = ptr::null_mut();
        }
        if uri.is_null() {
            return Vec::new();
        }

        let doc = (api.document_new_from_file)(uri, ptr::null(), &mut err);
        (api.g_free)(uri.cast());
        if !err.is_null() {
            (api.g_error_free)(err);
        }
        if doc.is_null() {
            return Vec::new();
        }

        let mut links = Vec::new();
        let p = (api.document_get_page)(doc, (page - 1) as c_int);
        if !p.is_null() {
            let mut page_w = 0.0;
            let mut page_h = 0.0;
            (api.page_get_size)(p, &mut page_w, &mut page_h);

            let list = (api.page_get_link_mapping)(p);
            let mut node = list;
            while !node.is_null() {
                let mapping = (*node).data as *const PopplerLinkMapping;
                if !mapping.is_null() && !(*mapping).action.is_null() {
                    let area = (*mapping).area;
                    let x_pt = area.x1.min(area.x2);
                    let w_pt = (area.x2 - area.x1).abs();
                    let y_pt = page_h - area.y1.max(area.y2);
                    let h_pt = (area.y2 - area.y1).abs();

                    let action = (*mapping).action;
                    let action_type = (*(action as *const PopplerActionAny)).action_type;
                    let target = match action_type {
                        POPPLER_ACTION_URI => {
                            let a = &*(action as *const PopplerActionUri);
                            cstr_to_string(a.uri).map(LinkTarget::Uri)
                        }
                        POPPLER_ACTION_GOTO_DEST => {
                            let a = &*(action as *const PopplerActionGotoDest);
                            resolve_dest(api, doc, a.dest)
                                .map(|(p, y)| LinkTarget::GotoPage { page: p, y_pt: y })
                        }
                        POPPLER_ACTION_GOTO_REMOTE => {
                            let a = &*(action as *const PopplerActionGotoRemote);
                            cstr_to_string(a.file_name).map(|file| {
                                let p = if !a.dest.is_null() && (*a.dest).page_num > 0 {
                                    Some((*a.dest).page_num as usize)
                                } else {
                                    None
                                };
                                LinkTarget::RemoteFile {
                                    path: file,
                                    page: p,
                                }
                            })
                        }
                        POPPLER_ACTION_LAUNCH => {
                            let a = &*(action as *const PopplerActionLaunch);
                            cstr_to_string(a.file_name).map(|file| LinkTarget::RemoteFile {
                                path: file,
                                page: None,
                            })
                        }
                        POPPLER_ACTION_NAMED => {
                            let a = &*(action as *const PopplerActionNamed);
                            cstr_to_string(a.named_dest).map(LinkTarget::NamedAction)
                        }
                        _ => None,
                    };

                    if let Some(target) = target
                        && w_pt > 0.0
                        && h_pt > 0.0
                    {
                        links.push(PdfLink {
                            x_pt,
                            y_pt,
                            w_pt,
                            h_pt,
                            target,
                        });
                    }
                }
                node = (*node).next;
            }
            if !list.is_null() {
                (api.page_free_link_mapping)(list);
            }
            (api.g_object_unref)(p);
        }
        (api.g_object_unref)(doc);
        links
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tsv_words_and_joins_lines() {
        let sample = "\
level\tpage_num\tpar_num\tblock_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext
1\t1\t0\t0\t0\t0\t0\t0\t612\t792\t-1\t###PAGE###
5\t1\t0\t0\t0\t0\t81.42\t114.75\t61.29\t15.29\t100\tHello
5\t1\t0\t0\t0\t1\t149.16\t114.75\t75.92\t15.29\t100\tWorld
5\t1\t0\t1\t0\t0\t81.42\t140.00\t40.00\t12.00\t100\tNext
";
        let words = parse_tsv_words(sample.as_bytes()).remove(&1).unwrap();
        assert_eq!(words.len(), 3);
        let mut hits = Vec::new();
        search_words(1, &words, "world next", &mut hits);
        let boxes: Vec<_> = hits[0].rects(&words).collect();
        assert_eq!(
            boxes,
            [(149.16, 114.75, 75.92, 15.29), (81.42, 140.0, 40.0, 12.0)]
        );
        assert_eq!(join_selected_words(&words, 0, 2), "Hello World\nNext");
        assert_eq!(join_selected_words(&words, 1, 0), "Hello World");
    }

    #[test]
    fn searches_occurrences_and_phrases() {
        let mut doc = PdfDoc::open(PathBuf::from("examples/proposal.pdf")).unwrap();
        let hits = doc.search("sample   RESEARCH");
        assert_eq!((hits[0].page, hits[0].first, hits[0].last), (1, 0, 1));
        assert!(doc.search("the").iter().any(|m| m.page == 2));
        assert!(doc.search(" ").is_empty());
        let mut word = doc.page_words(1)[0].clone();
        word.text = "ĐIỆNđiện".into();
        let mut hits = Vec::new();
        search_words(1, &[word], "điện", &mut hits);
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[0].end, hits[1].start), (0.5, 0.5));
    }

    #[test]
    fn extracts_uri_and_internal_links_from_pdf() {
        if poppler_glib().is_none() {
            return;
        }
        // Minimal valid 2-page PDF (612x792) with a URI link and a GoTo link on page 1.
        let pdf_bytes = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Annots [5 0 R 6 0 R] >> endobj\n\
4 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >> endobj\n\
5 0 obj << /Type /Annot /Subtype /Link /Rect [100 600 250 620] /A << /Type /Action /S /URI /URI (https://example.com/test) >> >> endobj\n\
6 0 obj << /Type /Annot /Subtype /Link /Rect [100 500 220 520] /A << /Type /Action /S /GoTo /D [4 0 R /XYZ 0 700 0] >> >> endobj\n\
trailer << /Root 1 0 R >>\n\
%%EOF\n";

        let path = std::env::temp_dir().join(format!("vue_link_test_{}.pdf", std::process::id()));
        fs::write(&path, pdf_bytes).unwrap();
        let links = extract_page_links(&path, 1);
        let _ = fs::remove_file(&path);

        assert_eq!(links.len(), 2, "links = {links:?}");

        let uri_link = links
            .iter()
            .find(|l| matches!(&l.target, LinkTarget::Uri(u) if u == "https://example.com/test"))
            .expect("missing URI link");
        assert!((uri_link.x_pt - 100.0).abs() < 0.5);
        assert!((uri_link.y_pt - 172.0).abs() < 0.5); // 792 - 620
        assert!((uri_link.w_pt - 150.0).abs() < 0.5);
        assert!((uri_link.h_pt - 20.0).abs() < 0.5);

        let goto_link = links
            .iter()
            .find(|l| matches!(&l.target, LinkTarget::GotoPage { page: 2, .. }))
            .expect("missing GoTo link");
        assert!((goto_link.x_pt - 100.0).abs() < 0.5);
        assert!((goto_link.y_pt - 272.0).abs() < 0.5); // 792 - 520
        if let LinkTarget::GotoPage { y_pt, .. } = goto_link.target {
            assert!((y_pt.unwrap_or(-1.0) - 92.0).abs() < 0.5); // 792 - 700
        }
    }

    #[test]
    fn extracts_named_destination_links_from_pdf() {
        if poppler_glib().is_none() {
            return;
        }
        // Minimal PDF with a named destination (/Names /Dests) like pdflatex hyperref produces.
        let pdf_bytes = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R /Names << /Dests << /Names [(sec2) [4 0 R /XYZ 72 650 0]] >> >> >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Annots [5 0 R] >> endobj\n\
4 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >> endobj\n\
5 0 obj << /Type /Annot /Subtype /Link /Rect [50 400 180 416] /A << /Type /Action /S /GoTo /D (sec2) >> >> endobj\n\
trailer << /Root 1 0 R >>\n\
%%EOF\n";

        let path =
            std::env::temp_dir().join(format!("vue_named_dest_test_{}.pdf", std::process::id()));
        fs::write(&path, pdf_bytes).unwrap();
        let links = extract_page_links(&path, 1);
        let _ = fs::remove_file(&path);

        assert_eq!(links.len(), 1, "links = {links:?}");
        assert_eq!(
            links[0].target,
            LinkTarget::GotoPage {
                page: 2,
                y_pt: Some(142.0) // 792 - 650
            }
        );
    }

    #[test]
    fn ppm_validates_dimensions_without_eating_pixel_whitespace() {
        assert!(parse_p6_ppm(b"P6\n0 1\n255\n").is_err());
        let header = format!("P6\n{} 2\n255\n", usize::MAX);
        assert!(parse_p6_ppm(header.as_bytes()).is_err());
        assert!(parse_p6_ppm(b"P6\n1 1\n255\nxx").is_err());
        assert_eq!(parse_p6_ppm(b"P6\n1 1\n255\n \t\n").unwrap().2, b" \t\n");
    }

    #[test]
    fn mixed_page_sizes_rotation_and_render_retry() {
        let path = std::env::temp_dir().join(format!("vue_mixed_{}.pdf", std::process::id()));
        let pdf = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >> endobj\n\
4 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 320 640] /Rotate 90 >> endobj\n\
trailer << /Root 1 0 R >>\n%%EOF\n";
        fs::write(&path, pdf).unwrap();
        let mut doc = PdfDoc::open(path.clone()).unwrap();
        assert_eq!(doc.page_size(1).width_pt, 612.0);
        let size = doc.page_size(2);
        assert_eq!((size.width_pt, size.height_pt), (640.0, 320.0));
        for missing in [true, false] {
            if missing {
                fs::remove_file(&path).unwrap();
            } else {
                fs::write(&path, pdf).unwrap();
            }
            doc.request_render(2, 72, true);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !doc.in_flight.is_empty() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
                doc.poll_completed();
            }
            assert!(doc.in_flight.is_empty());
            assert_eq!(doc.get_cached(2, 72).is_none(), missing);
        }
        let (img, _) = doc.get_cached(2, 72).unwrap();
        assert_eq!((img.width, img.height), (640, 320));
        fs::remove_file(path).unwrap();
    }
}
