use std::fs::{self, OpenOptions};
use std::io::Write;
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
    /// - If `socket_path` exists and accepts a connection (or cannot be proved stale),
    ///   returns [`DaemonError::AlreadyRunning`].
    /// - If `pid_path` exists and points to a live process, returns [`DaemonError::AlreadyRunning`].
    /// - Uses atomic `create_new(true)` when creating `pid_path` so concurrent startups race safely.
    pub fn acquire(
        pid_path: Option<PathBuf>,
        socket_path: Option<PathBuf>,
    ) -> Result<Self, DaemonError> {
        #[cfg(unix)]
        if let Some(ref sock) = socket_path {
            if let Ok(meta) = fs::symlink_metadata(sock) {
                use std::os::unix::fs::FileTypeExt;
                if meta.file_type().is_socket() {
                    match std::os::unix::net::UnixStream::connect(sock) {
                        Ok(_) => {
                            let pid = pid_path.as_deref().and_then(read_pid).unwrap_or(0);
                            return Err(DaemonError::AlreadyRunning { pid });
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::ConnectionRefused
                                    | std::io::ErrorKind::NotFound
                            ) =>
                        {
                            tracing::warn!(path = %sock.display(), "removing stale IPC unix socket");
                            let _ = fs::remove_file(sock);
                        }
                        Err(_) => {
                            let pid = pid_path.as_deref().and_then(read_pid).unwrap_or(0);
                            return Err(DaemonError::AlreadyRunning { pid });
                        }
                    }
                }
            }
        }

        if let Some(ref pid_file) = pid_path {
            if let Some(parent) = pid_file.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }

            let pid_line = format!("{}\n", std::process::id());
            let mut acquired = false;
            for attempt in 0..2 {
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(pid_file)
                {
                    Ok(mut file) => {
                        file.write_all(pid_line.as_bytes())?;
                        acquired = true;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt == 0 => {
                        if let Some(existing_pid) = read_pid(pid_file) {
                            if existing_pid != std::process::id() && is_process_alive(existing_pid)
                            {
                                return Err(DaemonError::AlreadyRunning { pid: existing_pid });
                            }
                            tracing::warn!(
                                path = %pid_file.display(),
                                pid = existing_pid,
                                "removing stale PID file"
                            );
                        }
                        let _ = fs::remove_file(pid_file);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        let pid = read_pid(pid_file).unwrap_or(0);
                        return Err(DaemonError::AlreadyRunning { pid });
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            if !acquired {
                let pid = read_pid(pid_file).unwrap_or(0);
                return Err(DaemonError::AlreadyRunning { pid });
            }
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

/// Checks if a PID is alive (and not a zombie) without using `unsafe`.
fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{pid}/stat");
        match fs::read_to_string(&stat_path) {
            Ok(stat) => {
                // Format: "<pid> (<comm>) <state> ..." — find last ')' to handle spaces in comm.
                let state = stat
                    .rfind(')')
                    .and_then(|idx| stat.get(idx + 2..idx + 3))
                    .unwrap_or("");
                state != "Z" && state != "X"
            }
            Err(_) => false,
        }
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
