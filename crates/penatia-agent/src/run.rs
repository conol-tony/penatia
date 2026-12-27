//! Bounded external command runner (no shell, hard deadline, stdout cap, error propagation).
//!
//! On Unix, stdout and stderr pipes are polled non-blockingly on the calling thread
//! via `rustix::event::poll` (zero helper threads, so even a `setsid` descendant holding
//! pipes open cannot leak reader threads), with process-group `SIGKILL` on timeout.
//!
//! Shared command execution utility matching the penatia#12 convention:
//! `run(program, args, timeout, max_stdout)`.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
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

#[cfg(unix)]
fn set_nonblocking<F: std::os::fd::AsFd>(fd: &F) -> io::Result<()> {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    let flags = fcntl_getfl(fd).map_err(io::Error::from)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(io::Error::from)
}

#[cfg(unix)]
enum DrainOutcome {
    Open,
    Eof,
}

#[cfg(unix)]
fn drain_nonblocking(
    reader: &mut impl Read,
    out: &mut Vec<u8>,
    limit: usize,
    truncated: &mut bool,
) -> io::Result<DrainOutcome> {
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(DrainOutcome::Eof),
            Ok(n) => {
                if out.len() < limit {
                    let take = (limit - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                    if take < n {
                        *truncated = true;
                    }
                } else {
                    *truncated = true;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(DrainOutcome::Open),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(not(unix))]
fn read_bounded(mut reader: impl Read, limit: usize) -> io::Result<(Vec<u8>, bool)> {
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
            Err(e) => return Err(e),
        }
    }
    Ok((out, truncated))
}

/// Run `program` directly (no shell) with `stdin` null, minimal environment,
/// a hard `timeout`, and a `max_stdout` cap.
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

    #[cfg(unix)]
    {
        run_unix(&mut child, timeout, max_stdout)
    }
    #[cfg(not(unix))]
    {
        run_non_unix(&mut child, timeout, max_stdout)
    }
}

#[cfg(unix)]
fn run_unix(
    child: &mut std::process::Child,
    timeout: Duration,
    max_stdout: usize,
) -> Result<Output, RunError> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let child_pid = child.id();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    if let Some(p) = &stdout_pipe
        && let Err(e) = set_nonblocking(p)
    {
        kill_and_reap(child);
        return Err(RunError::Io(e));
    }
    if let Some(p) = &stderr_pipe
        && let Err(e) = set_nonblocking(p)
    {
        kill_and_reap(child);
        return Err(RunError::Io(e));
    }

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut truncated = false;
    let mut err_truncated = false;
    let mut exit_status: Option<ExitStatus> = None;

    let hard_deadline = Instant::now() + timeout;
    let mut effective_deadline = hard_deadline;

    loop {
        // Check child exit status without blocking.
        if exit_status.is_none() {
            match child.try_wait() {
                Ok(Some(st)) => {
                    exit_status = Some(st);
                    // Once the parent exits, bound remaining pipe drain tightly.
                    effective_deadline = hard_deadline.min(Instant::now() + PIPE_DRAIN_GRACE);
                }
                Ok(None) => {}
                Err(e) => {
                    kill_and_reap(child);
                    return Err(RunError::Io(e));
                }
            }
        }

        // Non-blocking drain of any immediately ready bytes before polling.
        if let Some(p) = stdout_pipe.as_mut() {
            match drain_nonblocking(p, &mut stdout, max_stdout, &mut truncated) {
                Ok(DrainOutcome::Eof) => stdout_pipe = None,
                Ok(DrainOutcome::Open) => {}
                Err(e) => {
                    if exit_status.is_none() {
                        kill_and_reap(child);
                    } else {
                        kill_process_group(child_pid);
                    }
                    return Err(RunError::Io(e));
                }
            }
        }
        if let Some(p) = stderr_pipe.as_mut() {
            match drain_nonblocking(p, &mut stderr, MAX_STDERR_BYTES, &mut err_truncated) {
                Ok(DrainOutcome::Eof) => stderr_pipe = None,
                Ok(DrainOutcome::Open) => {}
                Err(e) => {
                    if exit_status.is_none() {
                        kill_and_reap(child);
                    } else {
                        kill_process_group(child_pid);
                    }
                    return Err(RunError::Io(e));
                }
            }
        }

        if stdout_pipe.is_none() && stderr_pipe.is_none() && let Some(status) = exit_status {
            return Ok(Output {
                status,
                stdout,
                stderr,
                truncated,
            });
        }

        let now = Instant::now();
        if now >= effective_deadline {
            if exit_status.is_none() {
                kill_and_reap(child);
            } else {
                kill_process_group(child_pid);
            }
            drop(stdout_pipe);
            drop(stderr_pipe);
            return Err(RunError::Timeout);
        }

        let step = effective_deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(20));

        if stdout_pipe.is_some() || stderr_pipe.is_some() {
            let ts = Timespec::try_from(step).ok();
            let mut fds = Vec::with_capacity(2);
            if let Some(p) = &stdout_pipe {
                fds.push(PollFd::new(p, PollFlags::IN));
            }
            if let Some(p) = &stderr_pipe {
                fds.push(PollFd::new(p, PollFlags::IN));
            }
            match poll(&mut fds, ts.as_ref()) {
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => {}
                Err(e) => {
                    if exit_status.is_none() {
                        kill_and_reap(child);
                    } else {
                        kill_process_group(child_pid);
                    }
                    return Err(RunError::Io(io::Error::from(e)));
                }
            }
        } else {
            std::thread::sleep(step);
        }
    }
}

#[cfg(not(unix))]
fn run_non_unix(
    child: &mut std::process::Child,
    timeout: Duration,
    max_stdout: usize,
) -> Result<Output, RunError> {
    use std::sync::mpsc;
    use std::thread;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();

    let out_handle = thread::spawn(move || {
        let res = match stdout_pipe {
            Some(p) => read_bounded(p, max_stdout),
            None => Ok((Vec::new(), false)),
        };
        let _ = out_tx.send(res);
    });
    let err_handle = thread::spawn(move || {
        let res = match stderr_pipe {
            Some(p) => read_bounded(p, MAX_STDERR_BYTES).map(|(b, _)| b),
            None => Ok(Vec::new()),
        };
        let _ = err_tx.send(res);
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_and_reap(child);
                    break Err(RunError::Timeout);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(e) => {
                kill_and_reap(child);
                break Err(RunError::Io(e));
            }
        }
    };

    let drain_deadline = deadline.min(Instant::now() + PIPE_DRAIN_GRACE);
    let wait_until = |dl: Instant| dl.saturating_duration_since(Instant::now());

    let status = match status {
        Ok(status) => status,
        Err(err) => {
            if out_rx.recv_timeout(wait_until(drain_deadline)).is_ok() {
                let _ = out_handle.join();
            }
            if err_rx.recv_timeout(wait_until(drain_deadline)).is_ok() {
                let _ = err_handle.join();
            }
            return Err(err);
        }
    };

    let (stdout, truncated) = match out_rx.recv_timeout(wait_until(drain_deadline)) {
        Ok(Ok(res)) => {
            let _ = out_handle.join();
            res
        }
        Ok(Err(e)) => {
            let _ = out_handle.join();
            return Err(RunError::Io(e));
        }
        Err(_) => return Err(RunError::Timeout),
    };
    let stderr = match err_rx.recv_timeout(wait_until(drain_deadline)) {
        Ok(Ok(res)) => {
            let _ = err_handle.join();
            res
        }
        Ok(Err(e)) => {
            let _ = err_handle.join();
            return Err(RunError::Io(e));
        }
        Err(_) => return Err(RunError::Timeout),
    };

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

    #[test]
    fn independent_setsid_descendant_never_leaks_threads_and_errors() {
        if !Path::new("/usr/bin/setsid").exists() {
            return;
        }
        let thread_count = || -> Option<usize> {
            std::fs::read_dir("/proc/self/task")
                .ok()
                .map(|d| d.count())
        };
        let before = thread_count();
        for _ in 0..3 {
            let start = Instant::now();
            let res = run(
                Path::new("/bin/sh"),
                &["-c", "/usr/bin/setsid /bin/sleep 2 & exit 0"],
                Duration::from_secs(2),
                4096,
            );
            let elapsed = start.elapsed();
            assert!(
                matches!(res, Err(RunError::Timeout)),
                "setsid descendant holding pipe must time out: {res:?}"
            );
            assert!(
                elapsed < Duration::from_millis(600),
                "setsid pipe drain took too long: {elapsed:?}"
            );
        }
        if let (Some(b), Some(a)) = (before, thread_count()) {
            assert!(
                a <= b,
                "runner leaked reader threads across setsid timeouts: before={b}, after={a}"
            );
        }
    }
}
