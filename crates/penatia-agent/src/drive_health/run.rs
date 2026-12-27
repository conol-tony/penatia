//! Bounded, shell-free subprocess execution for drive health probes.

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const MAX_STDOUT: usize = 1024 * 1024;
pub const MAX_STDERR: usize = 8 * 1024;
pub const CMD_TIMEOUT: Duration = Duration::from_secs(20);

const POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug)]
#[allow(dead_code)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
}

#[derive(Debug)]
#[allow(dead_code)]
pub enum RunError {
    Spawn(io::Error),
    Timeout,
}

/// Run a command with no shell, minimal environment, capped stdout/stderr, and
/// a hard timeout that kills and reaps the child.
pub fn run(
    program: &Path,
    args: &[&str],
    timeout: Duration,
    max_stdout: usize,
) -> Result<Output, RunError> {
    run_with_stdin(program, args, None, timeout, max_stdout)
}

/// Same as [`run`], optionally piping `stdin_data` to the child's stdin.
pub fn run_with_stdin(
    program: &Path,
    args: &[&str],
    stdin_data: Option<&[u8]>,
    timeout: Duration,
    max_stdout: usize,
) -> Result<Output, RunError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("LC_ALL", "C");

    #[cfg(unix)]
    cmd.env(
        "PATH",
        "/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/sbin:/usr/local/bin:/opt/homebrew/sbin:/opt/homebrew/bin",
    );

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
        if let Ok(root) = std::env::var("SystemRoot") {
            cmd.env("SystemRoot", root);
        }
    }

    let mut child = cmd.spawn().map_err(RunError::Spawn)?;

    let stdin_handle = stdin_data.map(|data| {
        let bytes = data.to_vec();
        let mut stdin = child.stdin.take().expect("piped stdin");
        thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        })
    });

    let stdout_pipe = child.stdout.take().expect("piped stdout");
    let stderr_pipe = child.stderr.take().expect("piped stderr");

    let stdout_thread = thread::spawn(move || read_capped(stdout_pipe, max_stdout));
    let stderr_thread = thread::spawn(move || read_capped(stderr_pipe, MAX_STDERR));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdin_handle {
                        let _ = h.join();
                    }
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    return Err(RunError::Timeout);
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(RunError::Spawn(e));
            }
        }
    };

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let (stdout, stdout_truncated) = stdout_thread.join().unwrap_or_default();
    let (stderr, _) = stderr_thread.join().unwrap_or_default();

    Ok(Output {
        status,
        stdout,
        stderr,
        stdout_truncated,
    })
}

fn read_capped<R: Read>(mut reader: R, cap: usize) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() < cap {
                    let keep = (cap - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..keep]);
                    if keep < n {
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
    (buf, truncated)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn kills_and_reaps_a_hung_child() {
        let started = Instant::now();
        let err = run(
            Path::new("/bin/sh"),
            &["-c", "sleep 30"],
            Duration::from_millis(120),
            MAX_STDOUT,
        )
        .unwrap_err();
        assert!(matches!(err, RunError::Timeout));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "hung child took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn caps_stdout() {
        let out = run(
            Path::new("/bin/sh"),
            &["-c", "head -c 4096 /dev/zero | tr '\\0' 'x'"],
            Duration::from_secs(5),
            512,
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 512);
        assert!(out.stdout_truncated);
    }

    #[test]
    fn nonzero_exit_keeps_output() {
        let out = run(
            Path::new("/bin/sh"),
            &["-c", "printf '{\"ok\":true}'; exit 4"],
            Duration::from_secs(5),
            MAX_STDOUT,
        )
        .unwrap();
        assert_eq!(out.status.code(), Some(4));
        assert_eq!(out.stdout, br#"{"ok":true}"#);
        assert!(!out.stdout_truncated);
    }
}
