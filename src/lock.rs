//! Screen locker lifecycle and `--ready-fd` synchronization.

use std::io::Read;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::warn;

const DEFAULT_LOCKER_BIN: &str = "conchy-lock";

/// Launches and tracks the screen locker process without spawning duplicates.
#[derive(Debug)]
pub struct LockerManager {
    program: String,
    extra_args: Vec<String>,
    child: Option<Child>,
}

impl Default for LockerManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LockerManager {
    pub fn new() -> Self {
        Self {
            program: DEFAULT_LOCKER_BIN.to_owned(),
            extra_args: Vec::new(),
            child: None,
        }
    }

    #[cfg(test)]
    pub fn with_command(program: impl Into<String>, extra_args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            extra_args,
            child: None,
        }
    }

    /// Returns `true` if a previously spawned `conchy-lock` child is still alive.
    pub fn is_running(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(Some(_status)) => {
                self.child = None;
                false
            }
            Ok(None) => true,
            Err(err) => {
                warn!("failed to query conchy-lock child status: {err}");
                self.child = None;
                false
            }
        }
    }

    /// Spawns `conchy-lock --ready-fd <fd>` unless already running, and waits up to `timeout`
    /// for `READY=1\n` before returning.
    ///
    /// Returns `Ok(true)` if the locker confirmed `READY=1`, or `Ok(false)` if already running,
    /// exited early, or timed out waiting for readiness.
    pub async fn lock_and_wait_ready(&mut self, timeout: Duration) -> Result<bool> {
        if self.is_running() {
            return Ok(false);
        }

        let (read_fd, write_fd) = create_cloexec_pipe()?;
        let write_raw = write_fd.as_raw_fd();

        let mut cmd = Command::new(&self.program);
        cmd.args(&self.extra_args);
        cmd.arg("--ready-fd").arg(write_raw.to_string());
        cmd.stdin(Stdio::null());

        // SAFETY: `pre_exec` runs post-fork/pre-exec inside the child process; `fcntl` is
        // async-signal-safe and clears `FD_CLOEXEC` only on `write_raw` so `conchy-lock`
        // inherits the readiness pipe fd.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(write_raw, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn {}", self.program))?;
        self.child = Some(child);
        // Close parent's copy immediately so EOF happens if child exits before locking.
        drop(write_fd);

        let confirmed = tokio::task::spawn_blocking(move || wait_ready_pipe(read_fd, timeout))
            .await
            .context("ready-fd waiter task panicked")?;
        Ok(confirmed)
    }

    #[cfg(test)]
    pub fn terminate_for_test(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn create_cloexec_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` points to a valid 2-element array of `c_int`.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error()).context("pipe2 failed");
    }
    // SAFETY: `pipe2` succeeded and returned valid open file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: `pipe2` succeeded and returned valid open file descriptors.
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn wait_ready_pipe(read_fd: OwnedFd, timeout: Duration) -> bool {
    let mut file = std::fs::File::from(read_fd);
    let raw = file.as_raw_fd();
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64];

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            warn!("timed out waiting for conchy-lock READY=1 signal");
            return false;
        }
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: raw,
            events: libc::POLLIN,
            revents: 0,
        };

        // SAFETY: `pfd` points to a valid `pollfd` struct with 1 element.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            warn!("poll on conchy-lock ready pipe failed: {err}");
            return false;
        }
        if rc == 0 {
            warn!("timed out waiting for conchy-lock READY=1 signal");
            return false;
        }

        match file.read(&mut chunk) {
            Ok(0) => return String::from_utf8_lossy(&buf).contains("READY=1"),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if String::from_utf8_lossy(&buf).contains("READY=1") {
                    return true;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                warn!("failed to read conchy-lock ready pipe: {err}");
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waits_until_locker_writes_ready_and_prevents_duplicates() {
        let script = r#"
while [ $# -gt 0 ] && [ "$1" != "--ready-fd" ]; do shift; done
fd="${2:?missing ready fd}"
sleep 0.05
printf 'READY=1\n' >&"$fd"
eval "exec $fd>&-"
sleep 5
"#;
        let mut mgr = LockerManager::with_command(
            "sh",
            vec!["-c".into(), script.into(), "mock-locker".into()],
        );
        assert!(!mgr.is_running());

        let t0 = Instant::now();
        let confirmed = mgr
            .lock_and_wait_ready(Duration::from_secs(2))
            .await
            .unwrap();
        assert!(confirmed);
        assert!(t0.elapsed() >= Duration::from_millis(40));
        assert!(mgr.is_running());

        // Second call while still running must not launch another locker.
        let second = mgr
            .lock_and_wait_ready(Duration::from_secs(1))
            .await
            .unwrap();
        assert!(!second);

        mgr.terminate_for_test();
    }

    #[tokio::test]
    async fn early_exit_without_ready_does_not_hang_for_timeout() {
        let mut mgr = LockerManager::with_command("sh", vec!["-c".into(), "exit 1".into()]);
        let t0 = Instant::now();
        let confirmed = mgr
            .lock_and_wait_ready(Duration::from_secs(5))
            .await
            .unwrap();
        assert!(!confirmed);
        assert!(t0.elapsed() < Duration::from_secs(2));
    }
}
