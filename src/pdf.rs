use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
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
    completed: Vec<(RenderKey, RenderedPage)>,
}

pub struct PdfDoc {
    pub path: PathBuf,
    pub page_count: usize,
    pub page_sizes: Vec<PageSize>,
    pub generation: u64,
    cache: HashMap<(usize, u32), RenderedPage>,
    cache_order: VecDeque<(usize, u32)>,
    in_flight: HashMap<(usize, u32), ()>,
    worker: Arc<(Mutex<WorkerShared>, Condvar)>,
    last_mtime: Option<SystemTime>,
    last_len: u64,
    pending_reload_since: Option<Instant>,
    pub page_texts: Option<Vec<String>>,
    word_cache: HashMap<usize, Vec<TextWord>>,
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
            in_flight: HashMap::new(),
            worker,
            last_mtime,
            last_len,
            pending_reload_since: None,
            page_texts: None,
            word_cache: HashMap::new(),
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
            let words = extract_page_words(&self.path, page);
            self.word_cache.insert(page, words);
        }
        &self.word_cache[&page]
    }

    pub fn cached_page_words(&self, page: usize) -> Option<&[TextWord]> {
        self.word_cache.get(&page).map(Vec::as_slice)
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
        self.in_flight.clear();
        let (lock, _) = &*self.worker;
        let mut st = lock.lock().unwrap();
        st.queue.clear();
    }

    /// Request rendering `page` at `dpi`. Priority requests jump to the front of the queue.
    pub fn request_render(&mut self, page: usize, dpi: u32, priority: bool) {
        if page == 0 || page > self.page_count {
            return;
        }
        if self.cache.contains_key(&(page, dpi)) || self.in_flight.contains_key(&(page, dpi)) {
            return;
        }
        self.in_flight.insert((page, dpi), ());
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
            self.insert_cache(key.page, key.dpi, img);
            got = true;
        }
        got
    }

    fn insert_cache(&mut self, page: usize, dpi: u32, img: RenderedPage) {
        let k = (page, dpi);
        if self.cache.contains_key(&k) {
            self.cache.insert(k, img);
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
    pub fn check_file_changed(&mut self) -> bool {
        let (mtime, len) = file_stamp(&self.path);
        if len == 0 {
            return false;
        }
        if mtime != self.last_mtime || len != self.last_len {
            self.last_mtime = mtime;
            self.last_len = len;
            self.pending_reload_since = Some(Instant::now());
            return false;
        }
        if let Some(since) = self.pending_reload_since {
            if since.elapsed() >= Duration::from_millis(150) {
                self.pending_reload_since = None;
                return self.reload().is_ok();
            }
        }
        false
    }

    pub fn reload(&mut self) -> Result<(), String> {
        let (page_count, page_sizes) = query_pdfinfo(&self.path)?;
        self.page_count = page_count;
        self.page_sizes = page_sizes;
        self.generation += 1;
        self.cache.clear();
        self.cache_order.clear();
        self.in_flight.clear();
        self.page_texts = None;
        self.word_cache.clear();
        let (mtime, len) = file_stamp(&self.path);
        self.last_mtime = mtime;
        self.last_len = len;

        let (lock, _) = &*self.worker;
        let mut st = lock.lock().unwrap();
        st.generation = self.generation;
        st.queue.clear();
        st.completed.clear();
        Ok(())
    }

    /// Search for `query` (case-insensitive) across all pages using `pdftotext`.
    /// Returns sorted 1-based page numbers containing the query.
    pub fn search(&mut self, query: &str) -> Vec<usize> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        if self.page_texts.is_none() {
            self.page_texts = Some(extract_page_texts(&self.path));
        }
        let Some(texts) = &self.page_texts else {
            return Vec::new();
        };
        texts
            .iter()
            .enumerate()
            .filter_map(|(idx, txt)| {
                if txt.to_ascii_lowercase().contains(&q) {
                    Some(idx + 1)
                } else {
                    None
                }
            })
            .collect()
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

        if let Ok(img) = render_page_ppm(&job.path, job.key.page, job.key.dpi) {
            let (lock, _) = &*shared;
            let mut st = lock.lock().unwrap();
            if job.key.generation == st.generation {
                st.completed.push((job.key, img));
            }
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
    let mut pages: usize = 0;
    let mut default_size = PageSize::default();

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Pages:") {
            pages = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("Page size:") {
            if let Some(sz) = parse_page_size(rest) {
                default_size = sz;
            }
        }
    }

    if pages == 0 {
        return Err("PDF has 0 pages or could not be parsed".to_string());
    }

    Ok((pages, vec![default_size; pages]))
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
    if w > 0.0 && h > 0.0 {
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
        .args(["-r", &dpi_str, "-f", &page_str, "-l", &page_str, "-singlefile"])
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
    let expected = w * h * 3;
    if data.len() < i + expected {
        return Err("Truncated PPM pixel data".to_string());
    }
    Ok((w, h, data[i..i + expected].to_vec()))
}

fn extract_page_texts(path: &Path) -> Vec<String> {
    let out = Command::new("pdftotext")
        .arg(path)
        .arg("-")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.split('\x0c').map(|s| s.to_string()).collect()
}

fn extract_page_words(path: &Path, page: usize) -> Vec<TextWord> {
    let p_str = page.to_string();
    let out = Command::new("pdftotext")
        .args(["-tsv", "-f", &p_str, "-l", &p_str])
        .arg(path)
        .arg("-")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_tsv_words(&String::from_utf8_lossy(&out.stdout))
}

fn parse_tsv_words(tsv: &str) -> Vec<TextWord> {
    let mut words = Vec::new();
    for line in tsv.lines().skip(1) {
        let mut cols = line.splitn(12, '\t');
        let Some(level) = cols.next() else { continue };
        if level != "5" {
            continue;
        }
        let Some(_page) = cols.next() else { continue };
        let Ok(par) = cols.next().unwrap_or("").parse::<u32>() else { continue };
        let Ok(block) = cols.next().unwrap_or("").parse::<u32>() else { continue };
        let Ok(line_num) = cols.next().unwrap_or("").parse::<u32>() else { continue };
        let Some(_word_num) = cols.next() else { continue };
        let Ok(left) = cols.next().unwrap_or("").parse::<f64>() else { continue };
        let Ok(top) = cols.next().unwrap_or("").parse::<f64>() else { continue };
        let Ok(width) = cols.next().unwrap_or("").parse::<f64>() else { continue };
        let Ok(height) = cols.next().unwrap_or("").parse::<f64>() else { continue };
        let Some(_conf) = cols.next() else { continue };
        let Some(text) = cols.next() else { continue };
        if text.is_empty() {
            continue;
        }
        words.push(TextWord {
            x_pt: left,
            y_pt: top,
            w_pt: width,
            h_pt: height,
            line_key: (par, block, line_num),
            text: text.to_string(),
        });
    }
    words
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
        let words = parse_tsv_words(sample);
        assert_eq!(words.len(), 3);
        assert_eq!(join_selected_words(&words, 0, 2), "Hello World\nNext");
        assert_eq!(join_selected_words(&words, 1, 0), "Hello World");
    }
}
