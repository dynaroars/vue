mod ipc;
mod pdf;
mod render;
mod synctex;
mod wayland;
mod xkb;

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn usage() -> String {
    format!(
        "\
vue {VERSION} — minimal Wayland PDF viewer with built-in SyncTeX

Usage:
  vue [OPTIONS] [--] <file.pdf>

Options:
  --sync <file>:<line>       Forward-search to source file and line via SyncTeX
  --vmacs-sock <path>        vmacs Unix socket for SyncTeX inverse search (Ctrl+Click)
  --synctex-editor <cmd>     Fallback inverse-search shell command (%f file, %l line)
  --invert                   Start in dark/inverted mode
  -v, --version              Print version and exit
  -h, --help                 Show this help

Keys:
  j/k, Up/Down, Wheel        Scroll (auto-advances page at top/bottom)
  Space/PgDn/n, Bksp/PgUp/p  Next / previous page
  g / G, : or M-g            First / last / goto page
  + / - / Ctrl+Wheel         Zoom in / out
  w or 0 / f                 Fit width / fit page
  / or C-s, n / N            Search text, next / previous occurrence
  Esc                        Cancel prompt or clear search highlights
  i                          Toggle dark/inverted mode
  r                          Reload PDF and SyncTeX (also auto-reloads on change)
  Click                      Follow an internal PDF link
  Ctrl+Click                 Open an external link or jump to source via SyncTeX
  q / C-q                    Quit"
    )
}

fn parse_sync_arg(s: &str) -> Option<(PathBuf, usize)> {
    let (file, line_s) = s.rsplit_once(':')?;
    let line: usize = line_s.parse().ok()?;
    if file.is_empty() || line == 0 {
        return None;
    }
    Some((PathBuf::from(file), line))
}

fn main() {
    let mut args = env::args().skip(1);
    let mut pdf_path: Option<PathBuf> = None;
    let mut sync_target: Option<(PathBuf, usize)> = None;
    let mut vmacs_sock: Option<PathBuf> = None;
    let mut synctex_editor: Option<String> = None;
    let mut invert = false;

    let mut options = true;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" if options => options = false,
            path if !options || !path.starts_with('-') || path == "-" => {
                if pdf_path.replace(PathBuf::from(path)).is_some() {
                    eprintln!("vue: expected one PDF");
                    process::exit(1);
                }
            }
            "-h" | "--help" => {
                println!("{}", usage());
                return;
            }
            "-v" | "--version" => {
                println!("vue {VERSION}");
                return;
            }
            "--invert" => invert = true,
            "--sync" => {
                let Some(val) = args.next() else {
                    eprintln!("vue: --sync requires <file>:<line>");
                    process::exit(1);
                };
                match parse_sync_arg(&val) {
                    Some(t) => sync_target = Some(t),
                    None => {
                        eprintln!("vue: invalid --sync target '{val}' (expected <file>:<line>)");
                        process::exit(1);
                    }
                }
            }
            "--vmacs-sock" => {
                let Some(val) = args.next() else {
                    eprintln!("vue: --vmacs-sock requires <path>");
                    process::exit(1);
                };
                vmacs_sock = Some(PathBuf::from(val));
            }
            "--synctex-editor" => {
                let Some(val) = args.next() else {
                    eprintln!("vue: --synctex-editor requires <cmd>");
                    process::exit(1);
                };
                synctex_editor = Some(val);
            }
            other => {
                eprintln!("vue: unknown option '{other}'");
                process::exit(1);
            }
        }
    }

    let Some(raw_pdf) = pdf_path else {
        eprintln!("{}", usage());
        process::exit(1);
    };

    let pdf_path = fs::canonicalize(&raw_pdf).unwrap_or(raw_pdf);

    // If an instance of vue is already open for this PDF, forward commands to it and exit.
    let mut ipc_cmds = Vec::new();
    if let Some(sock) = &vmacs_sock {
        ipc_cmds.push(format!("VMACS\t{}", sock.display()));
    }
    if let Some((file, line)) = &sync_target {
        let canon = fs::canonicalize(file).unwrap_or_else(|_| file.clone());
        ipc_cmds.push(format!("SYNC\t{line}\t{}", canon.display()));
    } else {
        ipc_cmds.push("RELOAD".to_string());
    }
    if ipc::try_send_to_existing(&pdf_path, &ipc_cmds) {
        return;
    }

    let cfg = wayland::ViewerConfig {
        pdf_path,
        initial_sync: sync_target,
        vmacs_sock,
        synctex_editor,
        invert,
    };

    if let Err(e) = wayland::run(cfg) {
        eprintln!("vue: {e}");
        process::exit(1);
    }
}
