//! Bounded, shell-free subprocess execution for drive health probes.

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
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

#[cfg(unix)]
fn kill_tree(child: &mut std::process::Child) {
    if let Some(pid) = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(unix))]
fn kill_tree(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Run a command with no shell, minimal environment, capped stdout/stderr, and
/// a hard deadline that bounds both the child and any descendant holding pipes.
pub fn run(
    program: &Path,
    args: &[&str],
    timeout: Duration,
    max_stdout: usize,
) -> Result<Output, RunError> {
    run_with_stdin(program, args, None, timeout, max_stdout)
}

#[cfg(any(windows, test))]
const WINDOWS_PASSTHROUGH_ENV: &[&str] = &["SystemRoot", "SystemDrive", "windir"];

/// Populate the minimal Windows environment on a `env_clear()`ed child command.
/// `windir` is required by Windows PowerShell 5.1 to autoload the `Storage` module
/// (`Get-PhysicalDisk` / `Get-Disk` / `Get-Partition`), falling back to `SystemRoot`
/// if `windir` is absent from a stripped service environment.
#[cfg(any(windows, test))]
fn apply_windows_env<F>(cmd: &mut Command, mut get_var: F)
where
    F: FnMut(&str) -> Option<String>,
{
    let mut system_root = None;
    let mut has_windir = false;
    for &var in WINDOWS_PASSTHROUGH_ENV {
        if let Some(val) = get_var(var).filter(|v| !v.is_empty()) {
            if var == "SystemRoot" {
                system_root = Some(val.clone());
            } else if var == "windir" {
                has_windir = true;
            }
            cmd.env(var, val);
        }
    }
    if !has_windir && let Some(root) = system_root {
        cmd.env("windir", root);
    }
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
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        cmd.env(
            "PATH",
            "/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/sbin:/usr/local/bin:/opt/homebrew/sbin:/opt/homebrew/bin",
        );
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
        apply_windows_env(&mut cmd, |var| std::env::var(var).ok());
    }

    let deadline = Instant::now() + timeout;
    let mut child = cmd.spawn().map_err(RunError::Spawn)?;

    if let Some(data) = stdin_data {
        let bytes = data.to_vec();
        let mut stdin = child.stdin.take().expect("piped stdin");
        thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }

    let stdout_pipe = child.stdout.take().expect("piped stdout");
    let stderr_pipe = child.stderr.take().expect("piped stderr");

    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = out_tx.send(read_capped(stdout_pipe, max_stdout));
    });
    thread::spawn(move || {
        let _ = err_tx.send(read_capped(stderr_pipe, MAX_STDERR));
    });

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_tree(&mut child);
                    return Err(RunError::Timeout);
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(e) => {
                kill_tree(&mut child);
                return Err(RunError::Spawn(e));
            }
        }
    };

    // Bound pipe draining to the SAME deadline so a grandchild retaining a pipe
    // cannot hang future sweeps after the direct child exits.
    let rem_out = deadline.saturating_duration_since(Instant::now());
    let Ok((stdout, stdout_truncated)) = out_rx.recv_timeout(rem_out) else {
        kill_tree(&mut child);
        return Err(RunError::Timeout);
    };
    let rem_err = deadline.saturating_duration_since(Instant::now());
    let Ok((stderr, _)) = err_rx.recv_timeout(rem_err) else {
        kill_tree(&mut child);
        return Err(RunError::Timeout);
    };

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

#[cfg(test)]
mod windows_env_tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::ffi::OsStr;

    fn collect_envs(cmd: &Command) -> BTreeMap<String, Option<String>> {
        cmd.get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    #[test]
    fn windows_child_env_passes_windir_systemroot_and_systemdrive_only() {
        let parent = BTreeMap::from([
            ("SystemRoot", r"C:\Windows"),
            ("SystemDrive", "C:"),
            ("windir", r"C:\Windows"),
            ("PATH", r"C:\evil;C:\Windows\System32"),
            ("PSModulePath", r"C:\evil\Modules"),
        ]);

        let mut cmd = Command::new(OsStr::new("powershell.exe"));
        cmd.env_clear();
        apply_windows_env(&mut cmd, |k| parent.get(k).map(|v| (*v).to_owned()));

        let envs = collect_envs(&cmd);
        assert_eq!(envs.len(), 3);
        assert_eq!(
            envs.get("SystemRoot").and_then(Option::as_deref),
            Some(r"C:\Windows")
        );
        assert_eq!(
            envs.get("SystemDrive").and_then(Option::as_deref),
            Some("C:")
        );
        assert_eq!(
            envs.get("windir").and_then(Option::as_deref),
            Some(r"C:\Windows")
        );
        assert!(!envs.contains_key("PATH"));
        assert!(!envs.contains_key("PSModulePath"));
    }

    #[test]
    fn windows_child_env_falls_back_windir_from_systemroot_when_missing() {
        let parent = BTreeMap::from([("SystemRoot", r"C:\Windows"), ("SystemDrive", "C:")]);

        let mut cmd = Command::new(OsStr::new("powershell.exe"));
        cmd.env_clear();
        apply_windows_env(&mut cmd, |k| parent.get(k).map(|v| (*v).to_owned()));

        let envs = collect_envs(&cmd);
        assert_eq!(
            envs.get("windir").and_then(Option::as_deref),
            Some(r"C:\Windows")
        );
        assert_eq!(
            envs.get("SystemRoot").and_then(Option::as_deref),
            Some(r"C:\Windows")
        );
        assert_eq!(
            envs.get("SystemDrive").and_then(Option::as_deref),
            Some("C:")
        );
    }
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
            started.elapsed() < Duration::from_secs(1),
            "hung child took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn kills_and_reaps_descendant_holding_pipe() {
        for script in ["sleep 5 & wait", "sleep 5 & exit 0"] {
            let started = Instant::now();
            let err = run(
                Path::new("/bin/sh"),
                &["-c", script],
                Duration::from_millis(150),
                MAX_STDOUT,
            )
            .unwrap_err();
            assert!(matches!(err, RunError::Timeout), "script {script}");
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "script {script} took {:?}",
                started.elapsed()
            );
        }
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
