use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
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
    inode: u64,
}

impl IpcServer {
    pub fn bind_for_pdf(pdf_path: &Path) -> Result<Self, String> {
        let sock_path = socket_path_for_pdf(pdf_path);
        let listener = bind_socket(&sock_path)
            .map_err(|e| format!("Failed to bind IPC socket {}: {e}", sock_path.display()))?;
        let inode = fs::symlink_metadata(&sock_path)
            .map_err(|e| e.to_string())?
            .ino();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Failed to set IPC socket nonblocking: {e}"))?;
        Ok(Self {
            sock_path,
            listener,
            inode,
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
        if fs::symlink_metadata(&self.sock_path).is_ok_and(|m| m.ino() == self.inode) {
            let _ = fs::remove_file(&self.sock_path);
        }
    }
}

fn bind_socket(path: &Path) -> std::io::Result<UnixListener> {
    use std::io::ErrorKind;
    match UnixListener::bind(path) {
        Err(e) if e.kind() == ErrorKind::AddrInUse => {
            let meta = fs::symlink_metadata(path)?;
            if !meta.file_type().is_socket()
                || !UnixStream::connect(path)
                    .is_err_and(|e| e.kind() == ErrorKind::ConnectionRefused)
            {
                return Err(e);
            }
            fs::remove_file(path)?;
            UnixListener::bind(path)
        }
        result => result,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_replaces_stale_sockets() {
        let path = env::temp_dir().join(format!("vue_bind_{}.sock", std::process::id()));
        fs::write(&path, "keep").unwrap();
        assert!(bind_socket(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep");
        fs::remove_file(&path).unwrap();
        let listener = bind_socket(&path).unwrap();
        assert!(bind_socket(&path).is_err());
        assert!(UnixStream::connect(&path).is_ok());
        drop(listener);
        // A concurrently spawned process can hold the listener until exec.
        // Check the stale-socket precondition before exercising bind_socket.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while UnixStream::connect(&path).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "listener still active"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(bind_socket(&path).unwrap());
        fs::remove_file(path).unwrap();
    }
}
