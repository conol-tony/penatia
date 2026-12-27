//! Bounded external command runner (no shell, hard deadline, stdout cap, error propagation).
//!
//! Both Unix (`O_NONBLOCK` + `rustix::event::poll`) and Windows (`PeekNamedPipe` + Job Object)
//! poll stdout and stderr non-blockingly on the calling thread with **zero helper threads**,
//! so neither a hanging child nor an orphaned descendant holding inherited pipes open can
//! leak reader threads. Each drain pass is bounded in read count and checks the shared
//! deadline so continuous stdout/stderr output cannot bypass the timeout.
//!
//! Shared command execution utility matching the penatia#12 convention:
//! `run(program, args, timeout, max_stdout)`.

use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const MAX_STDERR_BYTES: usize = 16 * 1024;
const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(200);
/// Cap reads per pipe per drain pass so continuous output on one stream
/// always yields back to check the sibling stream, child exit, and deadline.
const MAX_DRAIN_READS_PER_PASS: usize = 16;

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

#[cfg(any(unix, windows))]
fn kill_and_reap(child: &mut std::process::Child) {
    #[cfg(unix)]
    kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

enum PollRead {
    Bytes(usize),
    Pending,
    Eof,
}

trait PolledPipe {
    fn poll_read(&mut self, buf: &mut [u8]) -> io::Result<PollRead>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DrainOutcome {
    Pending,
    MoreReady,
    Eof,
}

fn drain_polled(
    pipe: &mut impl PolledPipe,
    out: &mut Vec<u8>,
    limit: usize,
    truncated: &mut bool,
    deadline: Instant,
) -> io::Result<DrainOutcome> {
    let mut buf = [0u8; 4096];
    for _ in 0..MAX_DRAIN_READS_PER_PASS {
        if Instant::now() >= deadline {
            return Ok(DrainOutcome::MoreReady);
        }
        match pipe.poll_read(&mut buf)? {
            PollRead::Eof => return Ok(DrainOutcome::Eof),
            PollRead::Pending => return Ok(DrainOutcome::Pending),
            PollRead::Bytes(n) => {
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
        }
    }
    Ok(DrainOutcome::MoreReady)
}

/// Shared single-thread, zero-helper-thread polling loop used on both Unix and Windows.
#[allow(clippy::too_many_arguments)]
fn run_polled_loop<Out, ErrPipe, TryWait, Kill, WaitReady>(
    mut stdout_pipe: Option<Out>,
    mut stderr_pipe: Option<ErrPipe>,
    timeout: Duration,
    max_stdout: usize,
    mut try_wait: TryWait,
    mut kill: Kill,
    mut wait_ready: WaitReady,
) -> Result<Output, RunError>
where
    Out: PolledPipe,
    ErrPipe: PolledPipe,
    TryWait: FnMut() -> io::Result<Option<ExitStatus>>,
    Kill: FnMut(bool),
    WaitReady: FnMut(Option<&Out>, Option<&ErrPipe>, Duration) -> io::Result<()>,
{
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut truncated = false;
    let mut err_truncated = false;
    let mut exit_status: Option<ExitStatus> = None;

    let hard_deadline = Instant::now() + timeout;
    let mut effective_deadline = hard_deadline;

    loop {
        if exit_status.is_none() {
            match try_wait() {
                Ok(Some(st)) => {
                    exit_status = Some(st);
                    // Once the parent exits, bound remaining pipe drain tightly.
                    effective_deadline = hard_deadline.min(Instant::now() + PIPE_DRAIN_GRACE);
                }
                Ok(None) => {}
                Err(e) => {
                    kill(false);
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    return Err(RunError::Io(e));
                }
            }
        }

        let mut more_ready = false;
        if let Some(p) = stdout_pipe.as_mut() {
            match drain_polled(
                p,
                &mut stdout,
                max_stdout,
                &mut truncated,
                effective_deadline,
            ) {
                Ok(DrainOutcome::Eof) => stdout_pipe = None,
                Ok(DrainOutcome::Pending) => {}
                Ok(DrainOutcome::MoreReady) => more_ready = true,
                Err(e) => {
                    kill(exit_status.is_some());
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    return Err(RunError::Io(e));
                }
            }
        }
        if let Some(p) = stderr_pipe.as_mut() {
            match drain_polled(
                p,
                &mut stderr,
                MAX_STDERR_BYTES,
                &mut err_truncated,
                effective_deadline,
            ) {
                Ok(DrainOutcome::Eof) => stderr_pipe = None,
                Ok(DrainOutcome::Pending) => {}
                Ok(DrainOutcome::MoreReady) => more_ready = true,
                Err(e) => {
                    kill(exit_status.is_some());
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    return Err(RunError::Io(e));
                }
            }
        }

        if stdout_pipe.is_none()
            && stderr_pipe.is_none()
            && let Some(status) = exit_status
        {
            return Ok(Output {
                status,
                stdout,
                stderr,
                truncated,
            });
        }

        let now = Instant::now();
        if now >= effective_deadline {
            kill(exit_status.is_some());
            drop(stdout_pipe);
            drop(stderr_pipe);
            return Err(RunError::Timeout);
        }

        if !more_ready {
            let step = effective_deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(20));
            if let Err(e) = wait_ready(stdout_pipe.as_ref(), stderr_pipe.as_ref(), step) {
                kill(exit_status.is_some());
                drop(stdout_pipe);
                drop(stderr_pipe);
                return Err(RunError::Io(e));
            }
        }
    }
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
    #[cfg(windows)]
    {
        win_pipes::run_windows(&mut child, timeout, max_stdout)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (child.kill(), child.wait(), timeout, max_stdout);
        Err(RunError::Io(io::Error::other(
            "unsupported platform for bounded command runner",
        )))
    }
}

#[cfg(unix)]
fn set_nonblocking<F: std::os::fd::AsFd>(fd: &F) -> io::Result<()> {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    let flags = fcntl_getfl(fd).map_err(io::Error::from)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(io::Error::from)
}

#[cfg(unix)]
struct UnixPipe<R>(R);

#[cfg(unix)]
impl<R: std::io::Read> PolledPipe for UnixPipe<R> {
    fn poll_read(&mut self, buf: &mut [u8]) -> io::Result<PollRead> {
        loop {
            match self.0.read(buf) {
                Ok(0) => return Ok(PollRead::Eof),
                Ok(n) => return Ok(PollRead::Bytes(n)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(PollRead::Pending),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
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
    let stdout_pipe = match child.stdout.take() {
        Some(p) => {
            if let Err(e) = set_nonblocking(&p) {
                kill_and_reap(child);
                return Err(RunError::Io(e));
            }
            Some(UnixPipe(p))
        }
        None => None,
    };
    let stderr_pipe = match child.stderr.take() {
        Some(p) => {
            if let Err(e) = set_nonblocking(&p) {
                kill_and_reap(child);
                return Err(RunError::Io(e));
            }
            Some(UnixPipe(p))
        }
        None => None,
    };

    let child_cell = std::cell::RefCell::new(child);
    run_polled_loop(
        stdout_pipe,
        stderr_pipe,
        timeout,
        max_stdout,
        || child_cell.borrow_mut().try_wait(),
        |exited| {
            if exited {
                kill_process_group(child_pid);
            } else {
                kill_and_reap(&mut child_cell.borrow_mut());
            }
        },
        |out, err, step| {
            if out.is_some() || err.is_some() {
                let ts = Timespec::try_from(step).ok();
                let mut fds = Vec::with_capacity(2);
                if let Some(p) = out {
                    fds.push(PollFd::new(&p.0, PollFlags::IN));
                }
                if let Some(p) = err {
                    fds.push(PollFd::new(&p.0, PollFlags::IN));
                }
                match poll(&mut fds, ts.as_ref()) {
                    Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
                    Err(e) => Err(io::Error::from(e)),
                }
            } else {
                std::thread::sleep(step);
                Ok(())
            }
        },
    )
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win_pipes {
    use std::io::{self, Read};
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED, GetLastError, HANDLE,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    use super::{Output, PollRead, PolledPipe, RunError, kill_and_reap, run_polled_loop};

    /// Windows Job Object containing the child and all descendants so timeouts
    /// terminate the entire process tree cleanly.
    struct WinJob(HANDLE);

    impl WinJob {
        fn create_and_assign(child: &std::process::Child) -> Option<Self> {
            // SAFETY: Creating an anonymous Job Object with default security attributes.
            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                return None;
            }
            let job = Self(handle);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `job.0` is a valid Job Object handle and `info` matches
            // `JobObjectExtendedLimitInformation` size and alignment.
            let configured = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).ok()?,
                )
            };
            if configured == 0 {
                return None;
            }
            let proc_handle: HANDLE = child.as_raw_handle().cast();
            // SAFETY: Both `job.0` and `proc_handle` are valid open Windows handles.
            let assigned = unsafe { AssignProcessToJobObject(job.0, proc_handle) };
            if assigned == 0 {
                return None;
            }
            Some(job)
        }

        fn terminate(&self) {
            // SAFETY: `self.0` is a valid Job Object handle owned by `self`.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for WinJob {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Closing our owned Job Object handle once on drop.
                unsafe {
                    CloseHandle(self.0);
                }
                self.0 = ptr::null_mut();
            }
        }
    }

    /// Non-blocking anonymous pipe reader via `PeekNamedPipe` (zero helper threads).
    struct WinPipe<R>(R);

    impl<R: Read + AsRawHandle> PolledPipe for WinPipe<R> {
        fn poll_read(&mut self, buf: &mut [u8]) -> io::Result<PollRead> {
            let handle: HANDLE = self.0.as_raw_handle().cast();
            let mut avail: u32 = 0;
            // SAFETY: `handle` is an open read-end pipe handle owned by `self.0`;
            // querying `lpTotalBytesAvail` does not write into any data buffer.
            let ok = unsafe {
                PeekNamedPipe(
                    handle,
                    ptr::null_mut(),
                    0,
                    ptr::null_mut(),
                    &mut avail,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                // SAFETY: Reading thread-local Win32 error immediately after `PeekNamedPipe` failed.
                let err = unsafe { GetLastError() };
                if err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED {
                    return Ok(PollRead::Eof);
                }
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            if avail == 0 {
                return Ok(PollRead::Pending);
            }
            let take = (avail as usize).min(buf.len()).max(1);
            match self.0.read(&mut buf[..take]) {
                Ok(0) => Ok(PollRead::Eof),
                Ok(n) => Ok(PollRead::Bytes(n)),
                Err(e) => Err(e),
            }
        }
    }

    pub fn run_windows(
        child: &mut std::process::Child,
        timeout: Duration,
        max_stdout: usize,
    ) -> Result<Output, RunError> {
        let job = WinJob::create_and_assign(child);
        let stdout_pipe = child.stdout.take().map(WinPipe);
        let stderr_pipe = child.stderr.take().map(WinPipe);
        let child_cell = std::cell::RefCell::new(child);

        run_polled_loop(
            stdout_pipe,
            stderr_pipe,
            timeout,
            max_stdout,
            || child_cell.borrow_mut().try_wait(),
            |exited| {
                if let Some(j) = &job {
                    j.terminate();
                }
                if !exited {
                    kill_and_reap(&mut child_cell.borrow_mut());
                }
            },
            |_out, _err, step| {
                std::thread::sleep(step.min(Duration::from_millis(5)));
                Ok(())
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AlwaysReadyPipe {
        reads: usize,
        byte: u8,
    }

    impl PolledPipe for AlwaysReadyPipe {
        fn poll_read(&mut self, buf: &mut [u8]) -> io::Result<PollRead> {
            self.reads += 1;
            buf[0] = self.byte;
            Ok(PollRead::Bytes(1))
        }
    }

    struct PendingPipe;

    impl PolledPipe for PendingPipe {
        fn poll_read(&mut self, _buf: &mut [u8]) -> io::Result<PollRead> {
            Ok(PollRead::Pending)
        }
    }

    struct ErrorPipe;

    impl PolledPipe for ErrorPipe {
        fn poll_read(&mut self, _buf: &mut [u8]) -> io::Result<PollRead> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "synthetic read failure",
            ))
        }
    }

    #[test]
    fn drain_polled_caps_reads_per_pass_and_stops_at_deadline() {
        let mut pipe = AlwaysReadyPipe {
            reads: 0,
            byte: b'x',
        };
        let mut out = Vec::new();
        let mut truncated = false;
        let outcome = drain_polled(
            &mut pipe,
            &mut out,
            4096,
            &mut truncated,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(outcome, DrainOutcome::MoreReady);
        assert_eq!(pipe.reads, MAX_DRAIN_READS_PER_PASS);
        assert_eq!(out.len(), MAX_DRAIN_READS_PER_PASS);

        // Already-expired deadline performs zero reads.
        let before = pipe.reads;
        let outcome2 = drain_polled(
            &mut pipe,
            &mut out,
            4096,
            &mut truncated,
            Instant::now() - Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(outcome2, DrainOutcome::MoreReady);
        assert_eq!(pipe.reads, before);
    }

    #[test]
    fn polled_runner_handles_inherited_open_pipe_and_read_error_without_leaking_threads() {
        let thread_count =
            || -> Option<usize> { std::fs::read_dir("/proc/self/task").ok().map(|d| d.count()) };
        let status_ok = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .status()
            .unwrap();

        // 1. Three consecutive inherited-open-pipe timeouts (simulating Windows PeekNamedPipe
        //    where parent exits immediately while a descendant keeps stdout/stderr Pending):
        //    each times out at PIPE_DRAIN_GRACE, invokes kill (Job Object), and leaks ZERO threads.
        let before = thread_count();
        for _ in 0..3 {
            let mut killed = false;
            let start = Instant::now();
            let res = run_polled_loop(
                Some(PendingPipe),
                Some(PendingPipe),
                Duration::from_secs(2),
                4096,
                || Ok(Some(status_ok)),
                |exited| {
                    assert!(exited);
                    killed = true;
                },
                |_, _, step| {
                    std::thread::sleep(step.min(Duration::from_millis(5)));
                    Ok(())
                },
            );
            assert!(matches!(res, Err(RunError::Timeout)), "{res:?}");
            assert!(
                killed,
                "kill callback (Job Object / process group) must run on timeout"
            );
            assert!(
                start.elapsed() < Duration::from_millis(600),
                "timeout exceeded drain grace: {:?}",
                start.elapsed()
            );
        }
        if let (Some(b), Some(a)) = (before, thread_count()) {
            assert!(
                a <= b,
                "polled runner leaked threads: before={b}, after={a}"
            );
        }

        // 2. Non-interrupted pipe read error kills child/job and propagates RunError::Io.
        let mut killed_on_err = false;
        let err_res = run_polled_loop(
            Some(ErrorPipe),
            Some(PendingPipe),
            Duration::from_secs(2),
            4096,
            || Ok(None),
            |_| killed_on_err = true,
            |_, _, _| Ok(()),
        );
        assert!(matches!(err_res, Err(RunError::Io(_))), "{err_res:?}");
        assert!(killed_on_err);
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn continuous_stdout_and_stderr_respect_deadline() {
        for script in [
            "while :; do printf aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa; done",
            "while :; do printf bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb >&2; done",
        ] {
            let start = Instant::now();
            let res = run(
                Path::new("/bin/sh"),
                &["-c", script],
                Duration::from_millis(250),
                4096,
            );
            let elapsed = start.elapsed();
            assert!(
                matches!(res, Err(RunError::Timeout)),
                "continuous output must time out ({script}): {res:?}"
            );
            assert!(
                elapsed < Duration::from_secs(1),
                "continuous output bypassed deadline ({script}): {elapsed:?}"
            );
        }
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn independent_setsid_descendant_never_leaks_threads_and_errors() {
        if !Path::new("/usr/bin/setsid").exists() {
            return;
        }
        let thread_count =
            || -> Option<usize> { std::fs::read_dir("/proc/self/task").ok().map(|d| d.count()) };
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
