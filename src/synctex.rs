use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SP_PER_BP: f64 = 65781.76; // 65536 * 72.27 / 72.0

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeKind {
    HBox,
    VBox,
    Point,
}

#[derive(Clone, Copy, Debug)]
struct SyncNode {
    tag: u32,
    line: u32,
    kind: NodeKind,
    x: f64, // left (PDF pt)
    y: f64, // top (PDF pt, downward from top of page)
    w: f64,
    h: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct ForwardResult {
    pub page: usize, // 1-based
    pub x_pt: f64,
    pub y_pt: f64,
    pub w_pt: f64,
    pub h_pt: f64,
}

#[derive(Clone, Debug)]
pub struct InverseResult {
    pub file: PathBuf,
    pub line: usize, // 1-based
}

pub struct SyncTex {
    pdf_dir: PathBuf,
    inputs: HashMap<u32, PathBuf>,
    pages: HashMap<usize, Vec<SyncNode>>,
}

impl SyncTex {
    /// Load `<stem>.synctex.gz` or `<stem>.synctex` next to `pdf_path`, if present.
    pub fn load_for_pdf(pdf_path: &Path) -> Option<Self> {
        let pdf_dir = pdf_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));

        let stem = pdf_path.file_stem()?.to_string_lossy();
        let gz_path = pdf_dir.join(format!("{stem}.synctex.gz"));
        let plain_path = pdf_dir.join(format!("{stem}.synctex"));

        let content = if gz_path.exists() {
            let out = Command::new("gzip")
                .args(["-dc"])
                .arg(&gz_path)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            String::from_utf8_lossy(&out.stdout).into_owned()
        } else if plain_path.exists() {
            fs::read_to_string(&plain_path).ok()?
        } else {
            return None;
        };

        Some(Self::parse(&content, pdf_dir))
    }

    pub fn parse(content: &str, pdf_dir: PathBuf) -> Self {
        let mut inputs: HashMap<u32, PathBuf> = HashMap::new();
        let mut pages: HashMap<usize, Vec<SyncNode>> = HashMap::new();

        let mut mag: f64 = 1000.0;
        let mut unit: f64 = 1.0;
        let mut x_off: f64 = 0.0;
        let mut y_off: f64 = 0.0;
        let mut cur_page: Option<usize> = None;

        for raw in content.lines() {
            let line = raw.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }

            if let Some(rest) = line.strip_prefix("Input:") {
                if let Some((tag_s, path_s)) = rest.split_once(':')
                    && let Ok(tag) = tag_s.parse::<u32>()
                {
                    let resolved = resolve_input_path(&pdf_dir, path_s);
                    inputs.insert(tag, resolved);
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("Magnification:") {
                if let Ok(v) = rest.trim().parse::<f64>() {
                    mag = v;
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("Unit:") {
                if let Ok(v) = rest.trim().parse::<f64>() {
                    unit = v;
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("X Offset:") {
                if let Ok(v) = rest.trim().parse::<f64>() {
                    x_off = v;
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("Y Offset:") {
                if let Ok(v) = rest.trim().parse::<f64>() {
                    y_off = v;
                }
                continue;
            }

            let bytes = line.as_bytes();
            let first = bytes[0];

            if first == b'{' {
                if let Ok(p) = line[1..].trim().parse::<usize>() {
                    cur_page = Some(p);
                }
                continue;
            }
            if first == b'}' {
                cur_page = None;
                continue;
            }

            let Some(page) = cur_page else {
                continue;
            };

            let kind = match first {
                b'h' | b'(' => NodeKind::HBox,
                b'v' | b'[' => NodeKind::VBox,
                b'x' | b'k' | b'g' | b'$' => NodeKind::Point,
                _ => continue,
            };

            let scale = unit * (mag / 1000.0) / SP_PER_BP;
            if let Some(node) = parse_node(&line[1..], kind, x_off, y_off, scale) {
                pages.entry(page).or_default().push(node);
            }
        }

        Self {
            pdf_dir,
            inputs,
            pages,
        }
    }

    /// Forward search: `(source_file, 1-based line)` -> PDF page and highlight box.
    pub fn forward(&self, source_file: &Path, target_line: usize) -> Option<ForwardResult> {
        let tag = self.match_input_tag(source_file)?;
        let target = target_line as i64;

        // Find the closest line distance (0 = exact match), preferring HBox/Point over VBox.
        let mut best_dist = i64::MAX;
        let mut best_page: Option<usize> = None;
        let mut best_nodes: Vec<&SyncNode> = Vec::new();

        for (&page, nodes) in &self.pages {
            for n in nodes {
                if n.tag != tag || n.line == 0 {
                    continue;
                }
                let dist = (n.line as i64 - target).abs();
                if dist > 15 {
                    continue;
                }
                if dist < best_dist {
                    best_dist = dist;
                    best_page = Some(page);
                    best_nodes.clear();
                    best_nodes.push(n);
                } else if dist == best_dist && best_page == Some(page) {
                    best_nodes.push(n);
                }
            }
        }

        let page = best_page?;
        // Prefer horizontal/point nodes over giant outer vboxes if available.
        let non_vbox: Vec<&SyncNode> = best_nodes
            .iter()
            .copied()
            .filter(|n| n.kind != NodeKind::VBox)
            .collect();
        let chosen = if !non_vbox.is_empty() {
            non_vbox
        } else {
            best_nodes
        };

        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;

        for n in chosen {
            min_x = min_x.min(n.x);
            min_y = min_y.min(n.y);
            max_x = max_x.max(n.x + n.w.max(12.0));
            max_y = max_y.max(n.y + n.h.max(12.0));
        }

        Some(ForwardResult {
            page,
            x_pt: min_x.max(0.0),
            y_pt: min_y.max(0.0),
            w_pt: (max_x - min_x).max(24.0),
            h_pt: (max_y - min_y).max(12.0),
        })
    }

    /// Inverse search: `(1-based page, x_pt, y_pt)` -> `(source_file, 1-based line)`.
    pub fn inverse(&self, page: usize, x_pt: f64, y_pt: f64) -> Option<InverseResult> {
        let nodes = self.pages.get(&page)?;

        // Pass 1: smallest-area HBox containing the click point.
        let mut best_inside: Option<(&SyncNode, f64)> = None;
        for n in nodes {
            if n.line == 0 || !self.inputs.contains_key(&n.tag) {
                continue;
            }
            let w = n.w.max(4.0);
            let h = n.h.max(8.0);
            if x_pt >= n.x - 4.0
                && x_pt <= n.x + w + 4.0
                && y_pt >= n.y - 4.0
                && y_pt <= n.y + h + 4.0
            {
                let mut score = w * h;
                if n.kind == NodeKind::VBox {
                    score *= 8.0; // prefer line-level hboxes over enclosing vboxes
                }
                if best_inside.is_none_or(|(_, s)| score < s) {
                    best_inside = Some((n, score));
                }
            }
        }

        let chosen = if let Some((n, _)) = best_inside {
            n
        } else {
            // Pass 2: nearest node by distance to box.
            let mut best_near: Option<(&SyncNode, f64)> = None;
            for n in nodes {
                if n.line == 0 || !self.inputs.contains_key(&n.tag) {
                    continue;
                }
                let dx = if x_pt < n.x {
                    n.x - x_pt
                } else if x_pt > n.x + n.w {
                    x_pt - (n.x + n.w)
                } else {
                    0.0
                };
                let dy = if y_pt < n.y {
                    n.y - y_pt
                } else if y_pt > n.y + n.h {
                    y_pt - (n.y + n.h)
                } else {
                    0.0
                };
                let d2 = dx * dx + dy * dy * 4.0; // weight vertical proximity more
                if best_near.is_none_or(|(_, best)| d2 < best) {
                    best_near = Some((n, d2));
                }
            }
            best_near?.0
        };

        let file = self.inputs.get(&chosen.tag)?.clone();
        Some(InverseResult {
            file,
            line: chosen.line as usize,
        })
    }

    fn match_input_tag(&self, source_file: &Path) -> Option<u32> {
        let target_canon = fs::canonicalize(source_file)
            .unwrap_or_else(|_| resolve_input_path(&self.pdf_dir, &source_file.to_string_lossy()));

        // Exact canonical path match.
        for (&tag, path) in &self.inputs {
            let p_canon = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            if p_canon == target_canon {
                return Some(tag);
            }
        }

        // Fallback: filename match.
        let target_name = source_file.file_name()?;
        for (&tag, path) in &self.inputs {
            if path.file_name() == Some(target_name) {
                return Some(tag);
            }
        }

        None
    }
}

fn resolve_input_path(pdf_dir: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        pdf_dir.join(p)
    };
    fs::canonicalize(&joined).unwrap_or(joined)
}

fn parse_node(rest: &str, kind: NodeKind, x_off: f64, y_off: f64, scale: f64) -> Option<SyncNode> {
    // Format: `<tag>,<line>[,<col>]:<x>,<y>[:<w>,<h>,<d>]`
    let mut parts = rest.split(':');
    let head = parts.next()?;
    let coords = parts.next()?;
    let dims = parts.next();

    let mut head_it = head.split(',');
    let tag: u32 = head_it.next()?.parse().ok()?;
    let line: u32 = head_it.next()?.parse().ok()?;

    let mut coord_it = coords.split(',');
    let x_raw: f64 = coord_it.next()?.parse().ok()?;
    let y_raw: f64 = coord_it.next()?.parse().ok()?;

    let (w_raw, h_raw, d_raw) = if let Some(d_str) = dims {
        let mut d_it = d_str.split(',');
        let w = d_it
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let h = d_it
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let d = d_it
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        (w, h, d)
    } else {
        (0.0, 0.0, 0.0)
    };

    let x = (x_raw + x_off) * scale;
    let baseline_y = (y_raw + y_off) * scale;
    let w = (w_raw * scale).max(0.0);
    let asc = (h_raw * scale).max(0.0);
    let desc = (d_raw * scale).max(0.0);
    let y = baseline_y - asc;
    let h = (asc + desc).max(10.0);

    Some(SyncNode {
        tag,
        line,
        kind,
        x,
        y,
        w,
        h,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forward_and_inverse_basic() {
        let sample = "\
SyncTeX Version:1
Input:1:/tmp/paper.tex
Output:pdf
Magnification:1000
Unit:1
X Offset:0
Y Offset:0
Content:
{1
h1,42:4736286,9472573:26312704,657817,131563
}1
";
        let st = SyncTex::parse(sample, PathBuf::from("/tmp"));
        let fwd = st.forward(Path::new("/tmp/paper.tex"), 42).unwrap();
        assert_eq!(fwd.page, 1);
        assert!((fwd.x_pt - 72.0).abs() < 0.5);
        assert!((fwd.y_pt - 134.0).abs() < 1.0);

        let inv = st.inverse(1, 100.0, 140.0).unwrap();
        assert_eq!(inv.line, 42);
        assert_eq!(inv.file, PathBuf::from("/tmp/paper.tex"));
    }
}
