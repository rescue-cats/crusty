use std::fs;
use std::path::{Path, PathBuf};

use crate::error::DaemonError;

/// Manages a daemon PID file and guards against starting a duplicate instance
/// over a live Unix socket.
#[derive(Debug)]
pub struct PidLock {
    pid_path: Option<PathBuf>,
    socket_path: Option<PathBuf>,
}

impl PidLock {
    /// Acquires the PID lock and checks for stale socket/PID files.
    ///
    /// - If `socket_path` exists and accepts a connection, returns [`DaemonError::AlreadyRunning`].
    /// - If `pid_path` exists and points to a live process, returns [`DaemonError::AlreadyRunning`].
    /// - Otherwise removes any stale PID/socket files and writes the current PID.
    pub fn acquire(
        pid_path: Option<PathBuf>,
        socket_path: Option<PathBuf>,
    ) -> Result<Self, DaemonError> {
        #[cfg(unix)]
        if let Some(ref sock) = socket_path {
            if sock.exists() {
                if std::os::unix::net::UnixStream::connect(sock).is_ok() {
                    let pid = pid_path.as_deref().and_then(read_pid).unwrap_or(0);
                    return Err(DaemonError::AlreadyRunning { pid });
                }
                tracing::warn!(path = %sock.display(), "removing stale IPC unix socket");
                let _ = fs::remove_file(sock);
            }
        }

        if let Some(ref pid_file) = pid_path {
            if let Some(existing_pid) = read_pid(pid_file) {
                if existing_pid != std::process::id() && is_process_alive(existing_pid) {
                    return Err(DaemonError::AlreadyRunning { pid: existing_pid });
                }
                tracing::warn!(
                    path = %pid_file.display(),
                    pid = existing_pid,
                    "removing stale PID file"
                );
                let _ = fs::remove_file(pid_file);
            }

            if let Some(parent) = pid_file.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(pid_file, format!("{}\n", std::process::id()))?;
        }

        Ok(Self {
            pid_path,
            socket_path,
        })
    }

    /// Explicitly removes the PID file and Unix socket.
    pub fn cleanup(&mut self) {
        if let Some(sock) = self.socket_path.take() {
            let _ = fs::remove_file(sock);
        }
        if let Some(pid_file) = self.pid_path.take() {
            let _ = fs::remove_file(pid_file);
        }
    }
}

impl Drop for PidLock {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse::<u32>().ok()
}

/// Checks if a PID is alive without using `unsafe` (on Linux via `/proc/<pid>`).
fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquires_and_cleans_up_pid_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_path = dir.path().join("crustyd.pid");

        let lock = PidLock::acquire(Some(pid_path.clone()), None).unwrap();
        assert_eq!(read_pid(&pid_path), Some(std::process::id()));
        drop(lock);
        assert!(!pid_path.exists());
    }

    #[test]
    fn cleans_up_stale_pid_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_path = dir.path().join("crustyd.pid");
        // Very high PID unlikely to exist
        fs::write(&pid_path, "4194300\n").unwrap();

        let lock = PidLock::acquire(Some(pid_path.clone()), None).unwrap();
        assert_eq!(read_pid(&pid_path), Some(std::process::id()));
        drop(lock);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_live_unix_socket() {
        let dir = tempfile::TempDir::new().unwrap();
        let sock_path = dir.path().join("crustyd.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();

        let err = PidLock::acquire(None, Some(sock_path)).unwrap_err();
        assert!(matches!(err, DaemonError::AlreadyRunning { .. }));
    }
}
