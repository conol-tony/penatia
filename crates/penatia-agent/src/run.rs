//! Bounded external command runner (no shell, timeout with kill+reap, stdout cap).
//!
//! Shared command execution utility matching the penatia#12 convention:
//! `run(program, args, timeout, max_stdout)`.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MAX_STDERR_BYTES: usize = 16 * 1024;

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    #[allow(dead_code)]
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

/// Run `program` directly (no shell) with `stdin` null, minimal environment,
/// a hard `timeout` (killing and reaping the child on expiry), and a `max_stdout` cap.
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
        cmd.env("LC_ALL", "C").env("LANG", "C");
    }
    #[cfg(windows)]
    {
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

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_thread = thread::spawn(move || match stdout_pipe {
        Some(p) => read_bounded(p, max_stdout),
        None => (Vec::new(), false),
    });
    let stderr_thread = thread::spawn(move || match stderr_pipe {
        Some(p) => read_bounded(p, MAX_STDERR_BYTES).0,
        None => Vec::new(),
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(RunError::Timeout);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(RunError::Io(e));
            }
        }
    };

    let (stdout, truncated) = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();

    Ok(Output {
        status: status?,
        stdout,
        stderr,
        truncated,
    })
}
