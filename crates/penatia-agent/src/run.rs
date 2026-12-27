//! Bounded external command runner (no shell, hard timeout with process-group kill+reap, stdout cap).
//!
//! Shared command execution utility matching the penatia#12 convention:
//! `run(program, args, timeout, max_stdout)`.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const MAX_STDERR_BYTES: usize = 16 * 1024;
const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(200);

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

#[derive(Debug)]
pub enum RunError {
    NotFound,
    Timeout,
    Io(io::Error),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("binary not found"),
            Self::Timeout => f.write_str("command timed out"),
            Self::Io(e) => write!(f, "command I/O error: {e}"),
        }
    }
}

impl std::error::Error for RunError {}

fn read_bounded(mut reader: impl Read, limit: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut truncated = false;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < limit {
                    let take = (limit - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (out, truncated)
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    if let Ok(raw) = i32::try_from(pid)
        && let Some(pgid) = rustix::process::Pid::from_raw(raw)
    {
        let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
    }
}

fn kill_and_reap(child: &mut std::process::Child) {
    #[cfg(unix)]
    kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

fn finish_reader<T>(
    rx: &mpsc::Receiver<T>,
    handle: thread::JoinHandle<()>,
    grace: Duration,
) -> Option<T> {
    match rx.recv_timeout(grace) {
        Ok(val) => {
            let _ = handle.join();
            Some(val)
        }
        Err(_) => None,
    }
}

/// Run `program` directly (no shell) with `stdin` null, minimal environment,
/// a hard `timeout` (killing the child's process group and reaping on expiry,
/// never blocking on leaked grandchild pipes), and a `max_stdout` cap.
pub fn run(
    program: &Path,
    args: &[&str],
    timeout: Duration,
    max_stdout: usize,
) -> Result<Output, RunError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.env("LC_ALL", "C").env("LANG", "C").process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", root);
        }
    }

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            RunError::NotFound
        } else {
            RunError::Io(e)
        }
    })?;

    let child_pid = child.id();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();

    let out_handle = thread::spawn(move || {
        let res = match stdout_pipe {
            Some(p) => read_bounded(p, max_stdout),
            None => (Vec::new(), false),
        };
        let _ = out_tx.send(res);
    });
    let err_handle = thread::spawn(move || {
        let res = match stderr_pipe {
            Some(p) => read_bounded(p, MAX_STDERR_BYTES).0,
            None => Vec::new(),
        };
        let _ = err_tx.send(res);
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_and_reap(&mut child);
                    break Err(RunError::Timeout);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(e) => {
                kill_and_reap(&mut child);
                break Err(RunError::Io(e));
            }
        }
    };

    let status = match status {
        Ok(status) => status,
        Err(err) => {
            // Process group was killed; drain and join reader threads cleanly.
            let _ = finish_reader(&out_rx, out_handle, PIPE_DRAIN_GRACE);
            let _ = finish_reader(&err_rx, err_handle, PIPE_DRAIN_GRACE);
            return Err(err);
        }
    };

    // Bound pipe draining so an orphaned grandchild holding stdout/stderr cannot stall us.
    // If either pipe stays open past PIPE_DRAIN_GRACE after the parent exits, kill the
    // process group to clean up descendants and reader threads, and fail the command
    // rather than returning silently truncated or empty stdout.
    let (stdout, truncated) = match out_rx.recv_timeout(PIPE_DRAIN_GRACE) {
        Ok(res) => {
            let _ = out_handle.join();
            res
        }
        Err(_) => {
            #[cfg(unix)]
            kill_process_group(child_pid);
            let _ = finish_reader(&out_rx, out_handle, PIPE_DRAIN_GRACE);
            let _ = finish_reader(&err_rx, err_handle, PIPE_DRAIN_GRACE);
            return Err(RunError::Timeout);
        }
    };
    let stderr = match err_rx.recv_timeout(PIPE_DRAIN_GRACE) {
        Ok(res) => {
            let _ = err_handle.join();
            res
        }
        Err(_) => {
            #[cfg(unix)]
            kill_process_group(child_pid);
            let _ = finish_reader(&err_rx, err_handle, PIPE_DRAIN_GRACE);
            return Err(RunError::Timeout);
        }
    };

    let _ = child_pid;
    Ok(Output {
        status,
        stdout,
        stderr,
        truncated,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn timeout_kills_process_group_and_returns_promptly() {
        let start = Instant::now();
        let res = run(
            Path::new("/bin/sh"),
            &["-c", "sleep 5 & exec sleep 5"],
            Duration::from_millis(250),
            4096,
        );
        let elapsed = start.elapsed();
        assert!(matches!(res, Err(RunError::Timeout)), "{res:?}");
        assert!(
            elapsed < Duration::from_secs(1),
            "timeout took too long: {elapsed:?}"
        );

        // Next invocation succeeds immediately.
        let ok = run(
            Path::new("/bin/sh"),
            &["-c", "printf ok"],
            Duration::from_secs(1),
            4096,
        )
        .unwrap();
        assert!(ok.status.success());
        assert_eq!(ok.stdout, b"ok");
    }

    #[test]
    fn early_exit_with_open_pipe_kills_descendant_and_errors() {
        let start = Instant::now();
        let res = run(
            Path::new("/bin/sh"),
            &["-c", "printf useful; sleep 3 & exit 0"],
            Duration::from_secs(2),
            4096,
        );
        let elapsed = start.elapsed();
        assert!(
            matches!(res, Err(RunError::Timeout)),
            "open descendant pipe must fail, not return empty stdout: {res:?}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "pipe drain cleanup took too long: {elapsed:?}"
        );
    }
}
