use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug)]
pub enum IpcCommand {
    Sync { file: PathBuf, line: usize },
    SetVmacsSock(PathBuf),
    Reload,
}

pub struct IpcServer {
    pub sock_path: PathBuf,
    listener: UnixListener,
}

impl IpcServer {
    pub fn bind_for_pdf(pdf_path: &Path) -> Result<Self, String> {
        let sock_path = socket_path_for_pdf(pdf_path);
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)
            .map_err(|e| format!("Failed to bind IPC socket {}: {e}", sock_path.display()))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Failed to set IPC socket nonblocking: {e}"))?;
        Ok(Self {
            sock_path,
            listener,
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    pub fn poll_commands(&self) -> Vec<IpcCommand> {
        let mut out = Vec::new();
        while let Ok((stream, _)) = self.listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
            let reader = BufReader::new(stream);
            for line in reader.lines().map_while(Result::ok) {
                if let Some(cmd) = parse_command(&line) {
                    out.push(cmd);
                }
            }
        }
        out
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.sock_path);
    }
}

pub fn socket_path_for_pdf(pdf_path: &Path) -> PathBuf {
    let canon = fs::canonicalize(pdf_path).unwrap_or_else(|_| pdf_path.to_path_buf());
    let hash = fnv1a_64(canon.to_string_lossy().as_bytes());
    let dir = env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    dir.join(format!("vue-{hash:016x}.sock"))
}

/// Try to send commands to an already-running `vue` instance for `pdf_path`.
/// Returns `true` if delivered (caller should exit instead of opening a second window).
pub fn try_send_to_existing(pdf_path: &Path, lines: &[String]) -> bool {
    let sock_path = socket_path_for_pdf(pdf_path);
    let Ok(mut stream) = UnixStream::connect(&sock_path) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    for line in lines {
        if writeln!(stream, "{line}").is_err() {
            return false;
        }
    }
    let _ = stream.flush();
    true
}

/// Send inverse-search jump (`GOTO\t<line>\t<file>`) to a running `vmacs` socket.
pub fn send_to_vmacs(sock_path: &Path, file: &Path, line: usize) -> bool {
    let Ok(mut stream) = UnixStream::connect(sock_path) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    writeln!(stream, "GOTO\t{line}\t{}", file.display()).is_ok()
}

fn parse_command(line: &str) -> Option<IpcCommand> {
    let mut parts = line.splitn(3, '\t');
    match parts.next()? {
        "SYNC" => {
            let line_num: usize = parts.next()?.parse().ok()?;
            let file = PathBuf::from(parts.next()?);
            Some(IpcCommand::Sync {
                file,
                line: line_num,
            })
        }
        "VMACS" => {
            let sock = PathBuf::from(parts.next()?);
            Some(IpcCommand::SetVmacsSock(sock))
        }
        "RELOAD" => Some(IpcCommand::Reload),
        _ => None,
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
