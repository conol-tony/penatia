//! Automatic update coordinator for `penatia-agent`: identity, local mode
//! resolution, shared boot recovery, in-band `au1` polling/chunking,
//! non-blocking background verification, atomic commit, probation confirmation,
//! durable removal, and offline `--rollback` / `--update-status`.

pub mod download;
pub mod install;
pub mod state;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use penatia_plugin_host_monitor::agent::AgentInfo;
use penatia_wire::release::{
    Check, ControlRequest, ControlResponse, Mode, ReasonCode, ReleaseKeys, SignedRelease, Target,
    UpdateState, Version, verify_manifest,
};
use rustix::fs::{self as rfs, AtFlags};

use crate::protocol::{ControlOutcome, Reply, Session};

use download::{DownloadJob, StagingDir};
use install::{
    InstallIdentity, PreparedCandidate, ProbationGate, ProbationWinner, RealOps, SELF_TEST_TIMEOUT,
    check_disk_space, cleanup_backup_tmp, cleanup_stale_backup_tmps, commit_swap, exec_installed,
    inspect_install_readonly, probe_install_writable, remaining_probation, restore_verified_backup,
    unix_now_secs, verify_and_prepare_completed,
};
#[cfg(not(feature = "test-fixtures"))]
use state::DEFAULT_PROBATION_SECS;
use state::{
    BootOutcome, CommitOutcome, LastResult, LocalModeSetting, ModeSource, StateLoad,
    UpdateStateFile, check_install_path_policy, load_config, load_state, open_dir_nofollow_checked,
    run_boot_recovery, run_confirm_probation, save_state,
};

#[cfg(penatia_require_trusted_keys)]
const _: () = assert!(
    !penatia_wire::release::TRUSTED_KEYS.is_empty(),
    "PENATIA_REQUIRE_TRUSTED_KEYS=1 requires non-empty penatia_wire::release::TRUSTED_KEYS"
);

pub const VERSION_STR: &str = env!("PENATIA_AGENT_VERSION");
pub const BUILD_ID: &str = env!("PENATIA_AGENT_BUILD_ID");

const MAX_CHUNKS_PER_CYCLE: usize = 2048;
const CHUNK_CUTOFF: Duration = Duration::from_secs(4);
const REPORT_BUDGET: Duration = Duration::from_secs(6);
const METADATA_REFRESH_INTERVAL: Duration = Duration::from_secs(600);
const INITIAL_BACKOFF_SECS: u64 = 300;
const MAX_BACKOFF_SECS: u64 = 6 * 3600;

pub fn agent_version() -> Version {
    VERSION_STR
        .parse()
        .expect("compiled agent version validated in build.rs")
}

pub fn platform_string() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

pub fn default_trusted_keys() -> ReleaseKeys {
    #[cfg(feature = "test-fixtures")]
    {
        let raw = env!("PENATIA_FIXTURE_KEYS_EMBED");
        if !raw.is_empty() {
            return ReleaseKeys::from_hex(raw.split(','))
                .expect("fixture keys validated in build.rs");
        }
    }
    ReleaseKeys::default_trusted().expect("built-in trusted keys must be valid")
}

fn default_poll_interval() -> Duration {
    #[cfg(feature = "test-fixtures")]
    {
        let secs: u64 = env!("PENATIA_FIXTURE_POLL")
            .parse()
            .expect("poll secs validated");
        Duration::from_secs(secs.max(1))
    }
    #[cfg(not(feature = "test-fixtures"))]
    {
        Duration::from_secs(300)
    }
}

fn default_probation_secs() -> i64 {
    #[cfg(feature = "test-fixtures")]
    {
        let secs: i64 = env!("PENATIA_FIXTURE_PROBATION")
            .parse()
            .expect("probation secs validated");
        secs.max(1)
    }
    #[cfg(not(feature = "test-fixtures"))]
    {
        DEFAULT_PROBATION_SECS
    }
}

fn fixture_should_crash_probation() -> bool {
    #[cfg(feature = "test-fixtures")]
    {
        env!("PENATIA_FIXTURE_CRASH") == "1"
    }
    #[cfg(not(feature = "test-fixtures"))]
    {
        false
    }
}

fn jittered_interval(base: Duration) -> Duration {
    // ±10% jitter using OS-seeded rand.
    let base_ms = base.as_millis() as i64;
    let delta = (base_ms / 10).max(1);
    let offset = (rand::random::<u64>() % (2 * delta as u64 + 1)) as i64 - delta;
    Duration::from_millis((base_ms + offset).max(100) as u64)
}

/// Pure read-only `--update-status` snapshot (never writes, never creates
/// directories or probe files, never acquires lock).
pub fn print_update_status(home: &Path, exe_path: &Path, argv0: Option<&Path>) -> Result<()> {
    let version = agent_version();
    let platform = platform_string();
    let keys = default_trusted_keys();
    let key_ids: Vec<String> = keys.key_ids().into_iter().map(|k| k.to_string()).collect();

    let cfg_path = home.join(".config/penatia-agent");
    let env_mode = std::env::var("PENATIA_UPDATE").ok();
    let (eff_mode, reason, state_summary) = match open_dir_nofollow_checked(&cfg_path, false, true)
    {
        Ok(cfg_dir) => {
            let (mode, reason, st, _) = resolve_effective_mode(
                home,
                exe_path,
                argv0,
                &cfg_dir,
                env_mode.as_deref(),
                false, // read-only: NEVER write or create staging dir!
            );
            (mode, reason, st)
        }
        Err(_) => {
            let mode = match env_mode.as_deref().and_then(LocalModeSetting::parse) {
                Some(LocalModeSetting::Off) => (Mode::Off, None),
                Some(LocalModeSetting::Notify) => (Mode::Notify, None),
                Some(LocalModeSetting::Auto) | None => (Mode::Manual, Some(ReasonCode::Config)),
            };
            (mode.0, mode.1, None)
        }
    };

    println!("version        {version}");
    println!("platform       {platform}");
    println!("build          {BUILD_ID}");
    println!("executable     {}", exe_path.display());
    println!("mode           {eff_mode}");
    if let Some(r) = reason {
        println!("mode_reason    {r}");
    }
    println!(
        "trusted_keys   {}",
        if key_ids.is_empty() {
            "-".to_owned()
        } else {
            key_ids.join(",")
        }
    );
    if let Some(st) = state_summary {
        if let Some(p) = st.pending {
            println!(
                "pending        {:?} {} -> {} starts={} deadline={}",
                p.phase, p.from, p.to, p.starts, p.deadline
            );
        } else {
            println!("pending        none");
        }
        if let Some(b) = st.backup {
            println!("backup         {} ({} bytes)", b.version, b.size);
        } else {
            println!("backup         none");
        }
        let applied_ver = st
            .last
            .as_ref()
            .filter(|l| l.state == UpdateState::Applied.as_str())
            .and_then(|l| l.version.as_deref());
        if let Some(ref l) = st.last {
            println!(
                "last           {} version={} code={}",
                l.state,
                l.version.as_deref().unwrap_or("-"),
                l.code.as_deref().unwrap_or("-")
            );
        }
        let now = unix_now_secs();
        let active_bad: Vec<String> = st
            .bad
            .iter()
            .filter(|b| applied_ver != Some(b.version.as_str()))
            .map(|b| {
                let retry = if b.attempts >= state::MAX_INSTALL_ATTEMPTS {
                    "exhausted".to_owned()
                } else if now < b.until {
                    format!("cooldown({}s)", b.until - now)
                } else {
                    "eligible".to_owned()
                };
                format!("{}(attempts={},{retry})", b.version, b.attempts)
            })
            .collect();
        if active_bad.is_empty() {
            println!("suppressed     none");
        } else {
            println!("suppressed     {}", active_bad.join(", "));
        }
    } else {
        println!("pending        none");
        println!("backup         none");
    }
    Ok(())
}

/// Offline `--rollback` requiring the service stopped (acquires exclusive lock).
/// Verifies BOTH the backup image AND that the live executable matches the
/// recorded installed identity before swapping.
pub fn offline_rollback(home: &Path, exe_path: &Path) -> Result<()> {
    let cfg_path = home.join(".config/penatia-agent");
    let cfg_dir = open_dir_nofollow_checked(&cfg_path, false, true)
        .with_context(|| format!("opening {}", cfg_path.display()))?;
    let exe_str = exe_path.to_string_lossy().into_owned();
    let mut st = match load_state(&cfg_dir, &exe_str) {
        StateLoad::Loaded(st) => *st,
        StateLoad::Missing => bail!("no update state found; nothing to roll back"),
        StateLoad::Foreign(other) => {
            bail!("update state belongs to a different install path ({other})")
        }
        StateLoad::Corrupt => bail!("update state is unreadable; use manual rescue runbook"),
    };
    let Some(ref backup) = st.backup else {
        bail!("no verified backup metadata available for rollback");
    };
    let install_dir = exe_path.parent().context("missing executable directory")?;
    let exe_name = exe_path
        .file_name()
        .and_then(|s| s.to_str())
        .context("missing executable name")?;
    let current = agent_version();
    let backup_ver = backup.version.clone();
    let expected_live = st.live_sha256.clone();
    restore_verified_backup(
        install_dir,
        exe_name,
        &cfg_dir,
        &mut st,
        expected_live.as_deref(),
        current,
        ReasonCode::Config,
    )
    .map_err(|code| anyhow::anyhow!("verified rollback failed ({code})"))?;
    println!(
        "Rolled back from {current} to {backup_ver}. Set fleet policy to hold before restarting."
    );
    Ok(())
}

fn resolve_effective_mode(
    home: &Path,
    exe_path: &Path,
    argv0: Option<&Path>,
    cfg_dir: &File,
    env_override: Option<&str>,
    probe_write: bool,
) -> (
    Mode,
    Option<ReasonCode>,
    Option<UpdateStateFile>,
    Option<InstallIdentity>,
) {
    let exe_str = exe_path.to_string_lossy().into_owned();
    let loaded_state = match load_state(cfg_dir, &exe_str) {
        StateLoad::Missing => Ok(None),
        StateLoad::Loaded(st) => Ok(Some(*st)),
        StateLoad::Foreign(_) => Err(ReasonCode::Config),
        StateLoad::Corrupt => Err(ReasonCode::History),
    };
    let cfg = load_config(cfg_dir, env_override);

    match cfg {
        Err(code) => (Mode::Manual, Some(code), loaded_state.ok().flatten(), None),
        Ok((LocalModeSetting::Off, _)) => (Mode::Off, None, loaded_state.ok().flatten(), None),
        Ok((LocalModeSetting::Notify, _)) => {
            if Target::current().is_none() {
                (
                    Mode::Manual,
                    Some(ReasonCode::Unsupported),
                    loaded_state.ok().flatten(),
                    None,
                )
            } else {
                (Mode::Notify, None, loaded_state.ok().flatten(), None)
            }
        }
        Ok((LocalModeSetting::Auto, source)) => {
            let explicit_auto = !matches!(source, ModeSource::Default);
            if Target::current().is_none() {
                return (
                    Mode::Manual,
                    Some(ReasonCode::Unsupported),
                    loaded_state.ok().flatten(),
                    None,
                );
            }
            if let Err(code) = check_install_path_policy(home, exe_path, explicit_auto) {
                return (Mode::Manual, Some(code), loaded_state.ok().flatten(), None);
            }
            let ident = match inspect_install_readonly(exe_path, argv0) {
                Ok(id) => id,
                Err(code) => return (Mode::Manual, Some(code), loaded_state.ok().flatten(), None),
            };
            if probe_write && let Err(code) = probe_install_writable(&ident) {
                return (Mode::Manual, Some(code), loaded_state.ok().flatten(), None);
            }
            match loaded_state {
                Ok(st) => (Mode::Auto, None, st, Some(ident)),
                Err(code) => (Mode::Manual, Some(code), None, None),
            }
        }
    }
}

enum WorkerJob {
    Running {
        signed: SignedRelease,
        job_id: u64,
        cancel: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        rx: mpsc::Receiver<Result<PreparedCandidate, ReasonCode>>,
    },
    Ready(PreparedCandidate),
}

pub enum TickAction {
    Continue,
    Removed,
    ExecRestart {
        install_path: PathBuf,
        args: Vec<String>,
        fallback_state: Box<(PathBuf, String, Version, String)>,
    },
}

/// Long-lived update coordinator surviving reconnects.
pub struct Updater {
    version: Version,
    target: Option<Target>,
    keys: ReleaseKeys,
    exe_path: PathBuf,
    orig_args: Vec<String>,
    /// `None` when `~/.config/penatia-agent` failed symlink/privacy checks;
    /// monitoring continues in safe manual/off mode without touching disk.
    config_dir: Option<File>,
    ident: Option<InstallIdentity>,
    mode: Mode,
    mode_reason: Option<ReasonCode>,
    durable: Option<UpdateStateFile>,
    state: UpdateState,
    subject: Option<Version>,
    code: Option<ReasonCode>,
    poll_interval: Duration,
    probation_secs: i64,
    next_check_at: Instant,
    backoff_secs: u64,
    last_metadata_sent: Option<(AgentInfo, Instant)>,
    /// Last `(state, subject, code)` reported via `au1 check` so transitions
    /// (e.g. `downloading`, `failed`) are coalesced and reported promptly.
    last_check_reported: Option<(UpdateState, Option<Version>, Option<ReasonCode>, Instant)>,
    unsupported_session: bool,
    skip_pre_report_probation: bool,
    probation_gate: Option<ProbationGate>,
    /// Active in-memory transfer (cleared on gone/cancel/offer change).
    active_offer: Option<SignedRelease>,
    download: Option<DownloadJob>,
    /// Allows at most ONE immediate reconnect check to resume an active partial.
    resume_check_pending: bool,
    worker: Option<WorkerJob>,
    next_job_id: u64,
    /// Binds attempt-charging exemption to the EXACT prepared job `(ver, sha, job_id)`
    /// and is cleared on EVERY failure, busy, disconnect, cancel, or commit error.
    charged_job: Option<(Version, [u8; 32], u64)>,
}

impl Updater {
    /// Initialize updater AFTER acquiring the agent lock, and run boot recovery
    /// BEFORE any readers, enrollment, DNS, or reconnect sleeps.
    ///
    /// Never fatally exits `penatia-agent` on unsafe/symlinked config or
    /// install paths: falls back to `manual` (or `off`) so monitoring continues.
    pub fn boot(
        home: &Path,
        exe_path: &Path,
        argv0: Option<&Path>,
        orig_args: Vec<String>,
        keys: ReleaseKeys,
    ) -> Self {
        Self::boot_with_options(
            home,
            exe_path,
            argv0,
            orig_args,
            keys,
            std::env::var("PENATIA_UPDATE").ok(),
            default_poll_interval(),
            default_probation_secs(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn boot_with_options(
        home: &Path,
        exe_path: &Path,
        argv0: Option<&Path>,
        orig_args: Vec<String>,
        keys: ReleaseKeys,
        env_override: Option<String>,
        poll_interval: Duration,
        probation_secs: i64,
    ) -> Self {
        let cfg_path = home.join(".config/penatia-agent");
        let version = agent_version();
        let target = Target::current();
        let exe_str = exe_path.to_string_lossy().into_owned();
        let init_backoff = poll_interval.as_secs().clamp(1, INITIAL_BACKOFF_SECS);

        // Non-fatal config-dir check: if `~/.config` or `~/.config/penatia-agent`
        // is symlinked or unsafe, fall back to `manual` (or `off`) and keep monitoring!
        let config_dir = match open_dir_nofollow_checked(&cfg_path, true, true) {
            Ok(dir) => dir,
            Err(err) => {
                eprintln!(
                    "Agent updates disabled (unsafe or symlinked config path {}): {err}",
                    cfg_path.display()
                );
                let (mode, reason) = match env_override.as_deref().and_then(LocalModeSetting::parse)
                {
                    Some(LocalModeSetting::Off) => (Mode::Off, None),
                    _ => (Mode::Manual, Some(ReasonCode::Config)),
                };
                return Self {
                    version,
                    target,
                    keys,
                    exe_path: exe_path.to_path_buf(),
                    orig_args,
                    config_dir: None,
                    ident: None,
                    mode,
                    mode_reason: reason,
                    durable: None,
                    state: UpdateState::Idle,
                    subject: None,
                    code: reason,
                    poll_interval,
                    probation_secs,
                    next_check_at: Instant::now(),
                    backoff_secs: init_backoff,
                    last_metadata_sent: None,
                    last_check_reported: None,
                    unsupported_session: false,
                    skip_pre_report_probation: false,
                    probation_gate: None,
                    active_offer: None,
                    download: None,
                    resume_check_pending: false,
                    worker: None,
                    next_job_id: 1,
                    charged_job: None,
                };
            }
        };

        let (mut mode, mut mode_reason, loaded_state, ident) = resolve_effective_mode(
            home,
            exe_path,
            argv0,
            &config_dir,
            env_override.as_deref(),
            true,
        );

        let mut durable = loaded_state;
        let mut probation_gate = None;
        let mut state = UpdateState::Idle;
        let mut subject = None;
        let mut code = mode_reason;

        // Clean up any stray `penatia-agent.prev.tmp-*` files and stale partials (> 7 days).
        if let Some(install_dir) = exe_path.parent() {
            cleanup_stale_backup_tmps(install_dir);
            if let Ok(staging) = StagingDir::open_existing_in(install_dir) {
                staging.gc(None, SystemTime::now());
            }
        }

        // Recovery of an already-swapped binary remains enabled in ALL modes
        // whenever the state journal matches THIS install path!
        if let Some(ref mut st) = durable {
            let install_dir = exe_path.parent().unwrap_or_else(|| Path::new("/"));
            let exe_name = exe_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("penatia-agent");
            match RealOps::open(install_dir, exe_name, &config_dir, false) {
                Ok(mut ops) => match run_boot_recovery(&mut ops, version, st) {
                    BootOutcome::Ready {
                        state: s,
                        subject: sub,
                        code: c,
                    } => {
                        state = s;
                        subject = sub;
                        code = c.or(mode_reason);
                    }
                    BootOutcome::Probation {
                        version: tv,
                        starts,
                        started_at,
                        deadline,
                    } => {
                        if fixture_should_crash_probation() {
                            eprintln!("test-fixtures: simulated probation crash (start {starts})");
                            std::process::exit(1);
                        }
                        let rem = remaining_probation(
                            unix_now_secs(),
                            started_at,
                            deadline,
                            probation_secs,
                        );
                        let wd_install_dir = install_dir.to_path_buf();
                        let wd_exe_name = exe_name.to_owned();
                        let wd_exe_path = exe_path.to_path_buf();
                        let wd_args = orig_args.clone();
                        let wd_cfg_path = cfg_path.clone();
                        let wd_exe_str = exe_str.clone();
                        let wd_expected_live = st.pending.as_ref().map(|p| p.sha256.clone());
                        match ProbationGate::start(rem, move || {
                            eprintln!(
                                "Update probation deadline elapsed for {tv}; restoring previous version"
                            );
                            if let Ok(cfg_fd) = open_dir_nofollow_checked(&wd_cfg_path, false, true)
                                && let StateLoad::Loaded(mut s) = load_state(&cfg_fd, &wd_exe_str)
                                && restore_verified_backup(
                                    &wd_install_dir,
                                    &wd_exe_name,
                                    &cfg_fd,
                                    &mut s,
                                    wd_expected_live.as_deref(),
                                    tv,
                                    ReasonCode::Probation,
                                )
                                .is_ok()
                            {
                                let err = exec_installed(&wd_exe_path, &wd_args);
                                eprintln!("Watchdog rollback exec failed: {err}");
                            }
                            std::process::exit(1);
                        }) {
                            Ok(gate) => {
                                probation_gate = Some(gate);
                                state = UpdateState::Probation;
                                subject = Some(tv);
                                code = None;
                            }
                            Err(err) => {
                                eprintln!(
                                    "Could not start probation watchdog thread ({err}); restoring previous version"
                                );
                                let expected_live = st.pending.as_ref().map(|p| p.sha256.clone());
                                if restore_verified_backup(
                                    install_dir,
                                    exe_name,
                                    &config_dir,
                                    st,
                                    expected_live.as_deref(),
                                    tv,
                                    ReasonCode::Io,
                                )
                                .is_ok()
                                {
                                    let e = exec_installed(exe_path, &orig_args);
                                    eprintln!("Rollback exec failed: {e}");
                                    std::process::exit(1);
                                }
                                mode = Mode::Manual;
                                mode_reason = Some(ReasonCode::Io);
                                state = UpdateState::Failed;
                                subject = Some(tv);
                                code = Some(ReasonCode::Io);
                            }
                        }
                    }
                    BootOutcome::RestoredExec { abandoned, reason } => {
                        eprintln!(
                            "Restored previous version after {abandoned} ({reason}); restarting"
                        );
                        let err = exec_installed(exe_path, &orig_args);
                        eprintln!("Rollback exec failed: {err}");
                        std::process::exit(1);
                    }
                    BootOutcome::ManualRequired {
                        subject: sub,
                        code: c,
                    } => {
                        eprintln!("Agent update recovery entered manual mode ({c})");
                        mode = Mode::Manual;
                        mode_reason = Some(c);
                        state = UpdateState::Failed;
                        subject = sub;
                        code = Some(c);
                    }
                },
                Err(c) => {
                    mode = Mode::Manual;
                    mode_reason = Some(c);
                    state = UpdateState::Failed;
                    code = Some(c);
                }
            }
        } else if mode == Mode::Auto {
            let live_sha = ident.as_ref().map(|i| i.image.sha256.clone());
            durable = Some(UpdateStateFile::empty(exe_str, live_sha));
        }

        Self {
            version,
            target,
            keys,
            exe_path: exe_path.to_path_buf(),
            orig_args,
            config_dir: Some(config_dir),
            ident,
            mode,
            mode_reason,
            durable,
            state,
            subject,
            code,
            poll_interval,
            probation_secs,
            next_check_at: Instant::now(),
            backoff_secs: init_backoff,
            last_metadata_sent: None,
            last_check_reported: None,
            unsupported_session: false,
            skip_pre_report_probation: false,
            probation_gate,
            active_offer: None,
            download: None,
            resume_check_pending: false,
            worker: None,
            next_job_id: 1,
            charged_job: None,
        }
    }

    pub fn in_probation(&self) -> bool {
        self.state == UpdateState::Probation && self.probation_gate.is_some()
    }

    /// Called on every newly authenticated P1 session. Preserves backoff and
    /// `next_check_at` across reconnects (never resetting exponential backoff!),
    /// while allowing ONE immediate check if a partial download was interrupted
    /// mid-transfer so it can resume cleanly.
    pub fn on_new_session(&mut self) {
        self.unsupported_session = false;
        self.last_metadata_sent = None;
        let had_active_download = self.download.is_some();
        // Drop the in-memory chunk handle while preserving the partial file on
        // disk so the new session sends a fresh `au1 check` before resuming.
        self.download = None;
        if had_active_download {
            self.resume_check_pending = true;
        }
    }

    pub fn current_agent_info(&self) -> AgentInfo {
        let code = match self.state {
            UpdateState::Failed | UpdateState::RolledBack => self.code.map(ReasonCode::as_str),
            _ if self.mode == Mode::Manual => self.mode_reason.map(ReasonCode::as_str),
            _ => None,
        };
        AgentInfo {
            version: self.version.to_string(),
            platform: platform_string(),
            build: BUILD_ID.to_owned(),
            mode: self.mode.as_str(),
            state: self.state.as_str(),
            to: self.subject.map(|v| v.to_string()),
            code,
        }
    }

    fn build_check(&self) -> Option<Check> {
        let target = self.target?;
        let code = match self.state {
            UpdateState::Failed | UpdateState::RolledBack => self.code,
            _ if self.mode == Mode::Manual => self.mode_reason,
            _ => None,
        };
        let check = Check {
            version: self.version,
            target,
            key_ids: self.keys.key_ids(),
            mode: self.mode,
            state: self.state,
            subject: self.subject,
            code,
        };
        check.validate().ok()?;
        Some(check)
    }

    /// Optional pre-report status-only check while in probation so the gateway
    /// sees `probation` before confirmation. Never blocks host confirmation.
    pub fn pre_report_probation(&mut self, session: &mut Session<'_>) -> Result<Reply> {
        if !self.in_probation() || self.skip_pre_report_probation {
            return Ok(Reply::Accepted);
        }
        let info = self.current_agent_info();
        if let Some(encoded) = info.encode() {
            match session.send_record(&encoded) {
                Ok(Reply::Removed) => return Ok(Reply::Removed),
                Ok(Reply::Accepted) => {
                    self.last_metadata_sent = Some((info, Instant::now()));
                }
                Err(err) => {
                    self.skip_pre_report_probation = true;
                    return Err(err);
                }
            }
        }
        if let Some(check) = self.build_check() {
            match session.exchange_control(&ControlRequest::Check(check)) {
                Ok(ControlOutcome::Removed) => return Ok(Reply::Removed),
                Ok(ControlOutcome::Unsupported) => {
                    self.unsupported_session = true;
                }
                Ok(ControlOutcome::Response(_)) => {
                    self.note_check_reported();
                }
                Err(err) => {
                    self.skip_pre_report_probation = true;
                    return Err(err);
                }
            }
        }
        Ok(Reply::Accepted)
    }

    /// Confirm probation after authenticated ready + first accepted regular
    /// host report cycle. Persists confirmation durably BEFORE disarming the
    /// watchdog or claiming `applied`.
    pub fn confirm_probation_if_pending(&mut self) {
        let Some(gate) = self.probation_gate.as_ref() else {
            return;
        };
        if !gate.try_win(ProbationWinner::Confirmed) {
            return;
        }
        let persisted =
            if let (Some(cfg_fd), Some(st)) = (self.config_dir.as_ref(), self.durable.as_mut()) {
                let install_dir = self.exe_path.parent().unwrap_or_else(|| Path::new("/"));
                let exe_name = self
                    .exe_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("penatia-agent");
                match RealOps::open(install_dir, exe_name, cfg_fd, false) {
                    Ok(mut ops) => run_confirm_probation(&mut ops, st, self.version),
                    Err(c) => Err(c),
                }
            } else {
                Err(ReasonCode::Io)
            };
        if let Err(code) = persisted {
            eprintln!("Probation confirmation journal write failed ({code}); keeping gate armed");
            gate.rollback_claim_on_io_error();
            return;
        }
        self.probation_gate = None;
        self.state = UpdateState::Applied;
        self.subject = Some(self.version);
        self.code = None;
        self.backoff_secs = self.poll_interval.as_secs().clamp(1, INITIAL_BACKOFF_SECS);
        self.next_check_at = Instant::now();
        eprintln!("Update confirmed: running penatia-agent {}", self.version);
    }

    /// Honor authenticated removal (`removed` / `leave`) durably and atomically:
    /// 1. Win `probation_gate` FIRST so watchdog cannot race with removal.
    /// 2. Cancel AND join any active background worker (reaping `--self-test`).
    /// 3. Unlink `gateway.json` and sync the config directory (propagating errors!).
    /// 4. Clean up verified updater temporaries (`stage-<64-hex>.part`, `prev.tmp-*`).
    /// 5. If removed during probation, restore verified backup and exec ONLY on success.
    pub fn on_removed(&mut self, gateway_dir: &Path, gateway_name: &str) -> Result<()> {
        let won_probation_removal = self
            .probation_gate
            .take()
            .is_some_and(|g| g.try_win(ProbationWinner::Removed));

        // Cancel and reap any background worker BEFORE deleting files or re-enrolling!
        self.cancel_transfer_and_join(true);

        // Clean verified updater temporaries in install dir if known.
        if let Some(ref ident) = self.ident {
            cleanup_stale_backup_tmps(&ident.install_dir);
            if let Ok(staging) = StagingDir::open_existing_in(&ident.install_dir) {
                staging.discard_all_managed();
            }
        }

        // Durably remove `gateway.json` and sync its parent directory!
        if let Some(ref cfg_fd) = self.config_dir {
            match rfs::unlinkat(cfg_fd, gateway_name, AtFlags::empty()) {
                Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                Err(err) => {
                    return Err(anyhow::Error::from(err))
                        .context("unlinking revoked gateway credential");
                }
            }
            cfg_fd
                .sync_all()
                .context("syncing config directory after credential removal")?;
        } else {
            let gw_path = gateway_dir.join(gateway_name);
            match std::fs::remove_file(&gw_path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).context("removing revoked gateway credential"),
            }
            if let Ok(dir_fd) = File::open(gateway_dir) {
                dir_fd
                    .sync_all()
                    .context("syncing config directory after credential removal")?;
            }
        }

        if won_probation_removal
            && let (Some(cfg_fd), Some(st)) = (self.config_dir.as_ref(), self.durable.as_mut())
            && st.pending.is_some()
        {
            let install_dir = self.exe_path.parent().unwrap_or_else(|| Path::new("/"));
            let exe_name = self
                .exe_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("penatia-agent");
            let expected_live = st.pending.as_ref().map(|p| p.sha256.clone());
            match restore_verified_backup(
                install_dir,
                exe_name,
                cfg_fd,
                st,
                expected_live.as_deref(),
                self.version,
                ReasonCode::Probation,
            ) {
                Ok(()) => {
                    let err = exec_installed(&self.exe_path, &self.orig_args);
                    bail!("Removal rollback exec failed: {err}");
                }
                Err(code) => {
                    eprintln!(
                        "Removal during probation could not restore verified backup ({code}); staying in manual mode"
                    );
                    self.mode = Mode::Manual;
                    self.mode_reason = Some(code);
                    self.state = UpdateState::Failed;
                    self.code = Some(code);
                }
            }
        }
        Ok(())
    }

    fn note_check_reported(&mut self) {
        self.last_check_reported = Some((self.state, self.subject, self.code, Instant::now()));
    }

    fn needs_status_check(&self) -> bool {
        match self.last_check_reported {
            None => false,
            Some((prev_st, prev_sub, prev_code, at)) => {
                prev_st != self.state
                    || prev_sub != self.subject
                    || prev_code != self.code
                    || (self.download.is_some() && at.elapsed() >= self.poll_interval)
            }
        }
    }

    fn send_metadata_if_needed(
        &mut self,
        session: &mut Session<'_>,
        deadline: Instant,
    ) -> Result<Reply> {
        let info = self.current_agent_info();
        let should_send = match &self.last_metadata_sent {
            None => true,
            Some((prev, at)) => *prev != info || at.elapsed() >= METADATA_REFRESH_INTERVAL,
        };
        if !should_send {
            return Ok(Reply::Accepted);
        }
        if let Some(encoded) = info.encode() {
            match session.send_record_until(&encoded, deadline)? {
                Reply::Removed => return Ok(Reply::Removed),
                Reply::Accepted => {
                    self.last_metadata_sent = Some((info, Instant::now()));
                }
            }
        }
        Ok(Reply::Accepted)
    }

    /// Run one post-report update tick within the remaining report interval
    /// budget (`cycle_start + REPORT_BUDGET`).
    pub fn tick(&mut self, session: &mut Session<'_>, cycle_start: Instant) -> Result<TickAction> {
        let cycle_deadline = cycle_start + REPORT_BUDGET;

        // 1. Poll background verify/self-test worker non-blockingly.
        self.poll_worker();

        // 2. Send agent metadata if initial, changed, or > 10 min since last.
        if Instant::now() < cycle_deadline
            && matches!(
                self.send_metadata_if_needed(session, cycle_deadline)?,
                Reply::Removed
            )
        {
            return Ok(TickAction::Removed);
        }

        // If unsupported on this platform or gateway lacks au1, skip control.
        if self.target.is_none() || self.unsupported_session || Instant::now() >= cycle_deadline {
            return Ok(TickAction::Continue);
        }

        // 3. If a candidate is prepared (Ready), perform fresh staged check and commit!
        if matches!(self.worker, Some(WorkerJob::Ready(_))) {
            return self.try_staged_commit(session, cycle_deadline);
        }

        // 4. Periodic check, single reconnect-resume check, OR coalesced
        //    phase-transition status check (so fleet/audit see downloading/failed promptly!).
        let regular_due = self.worker.is_none()
            && self.download.is_none()
            && (Instant::now() >= self.next_check_at || self.resume_check_pending);
        let status_transition = self.worker.is_none() && self.needs_status_check();
        if regular_due || status_transition {
            self.resume_check_pending = false;
            let status_only = !regular_due;
            match self.perform_check(session, cycle_deadline, status_only)? {
                CheckStep::Removed => return Ok(TickAction::Removed),
                CheckStep::Continue => {}
            }
            if Instant::now() < cycle_deadline
                && matches!(
                    self.send_metadata_if_needed(session, cycle_deadline)?,
                    Reply::Removed
                )
            {
                return Ok(TickAction::Removed);
            }
        }

        // 5. If downloading, fetch chunks sequentially up to the 4 s cutoff / 2048 chunks.
        if self.download.is_some() {
            let chunk_deadline = (cycle_start + CHUNK_CUTOFF).min(cycle_deadline);
            let mut fetched = 0usize;
            while self.download.is_some()
                && fetched < MAX_CHUNKS_PER_CYCLE
                && Instant::now() < chunk_deadline
            {
                let (sha256, offset) = {
                    let dl = self.download.as_ref().unwrap();
                    (dl.manifest().sha256, dl.offset())
                };
                match session.exchange_control_until(
                    &ControlRequest::Get { sha256, offset },
                    cycle_deadline,
                )? {
                    ControlOutcome::Removed => return Ok(TickAction::Removed),
                    ControlOutcome::Unsupported => {
                        self.unsupported_session = true;
                        self.download = None;
                        self.schedule_next_poll();
                        break;
                    }
                    ControlOutcome::Response(ControlResponse::Gone) => {
                        let ver = self.active_offer.as_ref().map(|o| o.manifest.version);
                        self.cancel_transfer_and_join(true);
                        self.set_failed(ver, ReasonCode::Gone);
                        self.schedule_backoff();
                        break;
                    }
                    ControlOutcome::Response(ControlResponse::Busy) => {
                        // Preserve partial bytes for resume after backoff.
                        self.download = None;
                        self.schedule_backoff();
                        break;
                    }
                    ControlOutcome::Response(ControlResponse::Data {
                        offset: resp_off,
                        bytes,
                    }) => {
                        fetched += 1;
                        let dl = self.download.as_mut().unwrap();
                        match dl.append_chunk(resp_off, &bytes) {
                            Ok(true) => {
                                // Complete! Hand off to background worker for fsync + verify + self-test.
                                let dl = self.download.take().unwrap();
                                let signed = self.active_offer.clone().unwrap();
                                self.start_background_verify(dl, signed);
                                break;
                            }
                            Ok(false) => {}
                            Err(code) => {
                                let ver = self.active_offer.as_ref().map(|o| o.manifest.version);
                                self.cancel_transfer_and_join(true);
                                self.set_failed(ver, code);
                                self.schedule_backoff();
                                break;
                            }
                        }
                    }
                    ControlOutcome::Response(_) => {
                        self.download = None;
                        self.schedule_backoff();
                        break;
                    }
                }
            }
            if Instant::now() < cycle_deadline
                && matches!(
                    self.send_metadata_if_needed(session, cycle_deadline)?,
                    Reply::Removed
                )
            {
                return Ok(TickAction::Removed);
            }
        }

        Ok(TickAction::Continue)
    }

    fn perform_check(
        &mut self,
        session: &mut Session<'_>,
        deadline: Instant,
        status_only: bool,
    ) -> Result<CheckStep> {
        let Some(check) = self.build_check() else {
            self.schedule_next_poll();
            return Ok(CheckStep::Continue);
        };
        match session.exchange_control_until(&ControlRequest::Check(check), deadline)? {
            ControlOutcome::Removed => Ok(CheckStep::Removed),
            ControlOutcome::Unsupported => {
                if !self.unsupported_session {
                    eprintln!("Gateway does not support au1 agent updates yet");
                }
                self.unsupported_session = true;
                self.schedule_next_poll();
                Ok(CheckStep::Continue)
            }
            ControlOutcome::Response(ControlResponse::Busy) => {
                if !status_only {
                    self.schedule_backoff();
                } else {
                    self.note_check_reported();
                }
                Ok(CheckStep::Continue)
            }
            ControlOutcome::Response(ControlResponse::None) => {
                self.note_check_reported();
                // Real progress (clean "no update") resets exponential backoff.
                self.backoff_secs = self.poll_interval.as_secs().clamp(1, INITIAL_BACKOFF_SECS);
                if matches!(
                    self.state,
                    UpdateState::Available | UpdateState::Downloading | UpdateState::Staged
                ) {
                    self.cancel_transfer_and_join(false);
                    self.state = UpdateState::Idle;
                    self.subject = None;
                    self.code = self.mode_reason;
                }
                if !status_only {
                    self.schedule_next_poll();
                }
                Ok(CheckStep::Continue)
            }
            ControlOutcome::Response(ControlResponse::Offer(signed)) => {
                self.note_check_reported();
                if status_only {
                    // If we are actively downloading and the offer changed (e.g.,
                    // superseded or withdrawn->different), abort and let next
                    // regular check handle it; if identical, keep our active
                    // DownloadJob (fresh grant is now active on the gateway!).
                    if let Some(ref active) = self.active_offer
                        && *active != signed
                    {
                        self.cancel_transfer_and_join(false);
                        self.handle_offer(signed);
                    }
                    // Otherwise (e.g., reporting Failed during backoff), do NOT
                    // restart a failed offer before backoff expires!
                    return Ok(CheckStep::Continue);
                }
                // Do NOT reset `backoff_secs` on receiving an Offer! Only reset
                // backoff after real progress (clean None or verified candidate).
                self.handle_offer(signed);
                Ok(CheckStep::Continue)
            }
            ControlOutcome::Response(_) => {
                if !status_only {
                    self.schedule_backoff();
                }
                Ok(CheckStep::Continue)
            }
        }
    }

    fn handle_offer(&mut self, signed: SignedRelease) {
        let ver = signed.manifest.version;
        if verify_manifest(&self.keys, &signed).is_err() {
            self.set_failed(Some(ver), ReasonCode::Sig);
            self.schedule_backoff();
            return;
        }
        if Some(signed.manifest.target) != self.target {
            self.set_failed(Some(ver), ReasonCode::Target);
            self.schedule_backoff();
            return;
        }
        if ver <= self.version {
            self.set_failed(Some(ver), ReasonCode::Downgrade);
            self.schedule_backoff();
            return;
        }
        if self.mode == Mode::Off {
            self.schedule_next_poll();
            return;
        }
        if matches!(self.mode, Mode::Notify | Mode::Manual) {
            self.state = UpdateState::Available;
            self.subject = Some(ver);
            self.code = self.mode_reason;
            self.schedule_next_poll();
            return;
        }
        // Auto mode: check suppression and disk space.
        let now_unix = unix_now_secs();
        if let Some(ref st) = self.durable
            && st.is_suppressed(ver, now_unix)
        {
            self.schedule_next_poll();
            return;
        }
        let (Some(ident), Some(cfg_fd)) = (self.ident.as_ref(), self.config_dir.as_ref()) else {
            self.mode = Mode::Manual;
            self.mode_reason = Some(ReasonCode::Unsupported);
            self.state = UpdateState::Available;
            self.subject = Some(ver);
            self.code = Some(ReasonCode::Unsupported);
            self.schedule_next_poll();
            return;
        };
        let install_dir_fd = match open_dir_nofollow_checked(&ident.install_dir, false, false) {
            Ok(fd) => fd,
            Err(_) => {
                self.set_failed(Some(ver), ReasonCode::Io);
                self.schedule_backoff();
                return;
            }
        };
        if let Err(code) = check_disk_space(
            &install_dir_fd,
            cfg_fd,
            signed.manifest.size,
            ident.image.size,
        ) {
            self.set_failed(Some(ver), code);
            self.schedule_backoff();
            return;
        }
        let staging = match StagingDir::open_in(&ident.install_dir) {
            Ok(s) => s,
            Err(_) => {
                self.set_failed(Some(ver), ReasonCode::Io);
                self.schedule_backoff();
                return;
            }
        };
        staging.gc(Some(&signed.manifest.sha256), SystemTime::now());
        match DownloadJob::open_or_resume(&staging, signed.manifest.clone()) {
            Ok(job) => {
                self.active_offer = Some(signed.clone());
                self.state = UpdateState::Downloading;
                self.subject = Some(ver);
                self.code = None;
                if job.is_complete() {
                    self.start_background_verify(job, signed);
                } else {
                    self.download = Some(job);
                }
            }
            Err(code) => {
                self.set_failed(Some(ver), code);
                self.schedule_backoff();
            }
        }
    }

    fn start_background_verify(&mut self, dl: DownloadJob, signed: SignedRelease) {
        let ver = signed.manifest.version;
        let (Some(ident), Some(cfg_fd)) = (self.ident.as_ref(), self.config_dir.as_ref()) else {
            self.set_failed(Some(ver), ReasonCode::Unsupported);
            return;
        };
        let (partial_file, staged_name, _manifest) = match dl.into_completed_parts() {
            Ok(parts) => parts,
            Err(code) => {
                self.active_offer = None;
                self.set_failed(Some(ver), code);
                self.schedule_backoff();
                return;
            }
        };

        // Charge attempt + provisional 24 h cooldown durably BEFORE running self-test/swap!
        // Bound strictly to this unique job_id so repeated busy/errors can NEVER bypass suppression.
        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1);
        if let Some(ref mut st) = self.durable {
            if let Err(code) = st.charge_attempt(ver, self.version, unix_now_secs()) {
                if let Ok(staging) = StagingDir::open_existing_in(&ident.install_dir) {
                    staging.discard(&signed.manifest.sha256);
                }
                self.active_offer = None;
                self.set_failed(Some(ver), code);
                self.schedule_next_poll();
                return;
            }
            if save_state(cfg_fd, st).is_err() {
                if let Ok(staging) = StagingDir::open_existing_in(&ident.install_dir) {
                    staging.discard(&signed.manifest.sha256);
                }
                self.active_offer = None;
                self.set_failed(Some(ver), ReasonCode::Io);
                self.schedule_backoff();
                return;
            }
            self.charged_job = Some((ver, signed.manifest.sha256, job_id));
        }

        let ident_clone = ident.clone();
        let keys_clone = self.keys.clone();
        let signed_clone = signed.clone();
        let current_version = self.version;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new()
            .name("update-verify".into())
            .spawn(move || {
                let res = verify_and_prepare_completed(
                    &ident_clone,
                    &keys_clone,
                    signed_clone,
                    partial_file,
                    staged_name,
                    current_version,
                    SELF_TEST_TIMEOUT,
                    job_id,
                    &cancel_bg,
                );
                let _ = tx.send(res);
            }) {
            Ok(handle) => {
                self.worker = Some(WorkerJob::Running {
                    signed,
                    job_id,
                    cancel,
                    handle: Some(handle),
                    rx,
                });
            }
            Err(_) => {
                self.charged_job = None;
                self.active_offer = None;
                self.set_failed(Some(ver), ReasonCode::Io);
                self.schedule_backoff();
            }
        }
    }

    fn poll_worker(&mut self) {
        let done = match self.worker.as_ref() {
            Some(WorkerJob::Running { rx, .. }) => match rx.try_recv() {
                Ok(res) => Some(res),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(ReasonCode::Selftest)),
            },
            _ => None,
        };
        let Some(res) = done else {
            return;
        };
        let (ver, sha, job_id) = match self.worker.take() {
            Some(WorkerJob::Running {
                signed,
                job_id,
                mut handle,
                ..
            }) => {
                if let Some(h) = handle.take() {
                    let _ = h.join();
                }
                (signed.manifest.version, signed.manifest.sha256, job_id)
            }
            _ => return,
        };
        match res {
            Ok(prepared) => {
                // Candidate passed full SHA-256 + ELF/Mach-O + self-test: real progress!
                self.backoff_secs = self.poll_interval.as_secs().clamp(1, INITIAL_BACKOFF_SECS);
                self.state = UpdateState::Staged;
                self.subject = Some(ver);
                self.code = None;
                self.worker = Some(WorkerJob::Ready(prepared));
            }
            Err(code) => {
                self.active_offer = None;
                self.charged_job = None;
                if let Some(ref mut st) = self.durable {
                    st.record_failure_cooldown(ver, unix_now_secs());
                }
                let _ = (sha, job_id);
                self.set_failed(Some(ver), code);
                self.schedule_backoff();
            }
        }
    }

    fn try_staged_commit(
        &mut self,
        session: &mut Session<'_>,
        deadline: Instant,
    ) -> Result<TickAction> {
        let Some(WorkerJob::Ready(prepared)) = self.worker.take() else {
            return Ok(TickAction::Continue);
        };
        let ver = prepared.signed.manifest.version;
        let job_matches =
            self.charged_job == Some((ver, prepared.signed.manifest.sha256, prepared.job_id));
        if !job_matches {
            self.discard_prepared(&prepared);
            self.charged_job = None;
            return Ok(TickAction::Continue);
        }
        let Some(check) = self.build_check() else {
            self.discard_prepared(&prepared);
            self.charged_job = None;
            return Ok(TickAction::Continue);
        };

        // Require a fresh staged check authorizing the IDENTICAL signed release.
        let outcome = match session.exchange_control_until(&ControlRequest::Check(check), deadline)
        {
            Ok(o) => o,
            Err(err) => {
                self.discard_prepared(&prepared);
                self.charged_job = None;
                self.active_offer = None;
                return Err(err);
            }
        };
        self.note_check_reported();
        match outcome {
            ControlOutcome::Removed => {
                self.discard_prepared(&prepared);
                self.charged_job = None;
                self.active_offer = None;
                Ok(TickAction::Removed)
            }
            ControlOutcome::Response(ControlResponse::Offer(fresh)) if fresh == prepared.signed => {
                let (Some(ident), Some(cfg_fd), Some(st)) = (
                    self.ident.as_ref(),
                    self.config_dir.as_ref(),
                    self.durable.as_mut(),
                ) else {
                    self.discard_prepared(&prepared);
                    self.charged_job = None;
                    return Ok(TickAction::Continue);
                };
                match commit_swap(
                    ident,
                    cfg_fd,
                    st,
                    &prepared,
                    self.version,
                    self.probation_secs,
                ) {
                    CommitOutcome::SwappedExec => {
                        eprintln!("Swapped binary to {ver}; restarting into probation");
                        Ok(TickAction::ExecRestart {
                            install_path: self.exe_path.clone(),
                            args: self.orig_args.clone(),
                            fallback_state: Box::new((
                                ident.install_dir.clone(),
                                ident.exe_name.clone(),
                                ver,
                                hex::encode(prepared.signed.manifest.sha256),
                            )),
                        })
                    }
                    CommitOutcome::PreRenameFailed(code) => {
                        self.discard_prepared(&prepared);
                        self.charged_job = None;
                        self.active_offer = None;
                        if let Some(ref mut st) = self.durable {
                            st.record_failure_cooldown(ver, unix_now_secs());
                        }
                        self.set_failed(Some(ver), code);
                        self.schedule_backoff();
                        Ok(TickAction::Continue)
                    }
                    CommitOutcome::AmbiguousPostRename(code) => {
                        // Staged->live rename already happened but post-rename dir sync
                        // failed: freeze further installs and enter manual reconciliation!
                        eprintln!(
                            "Post-rename directory sync failed ({code}) for {ver}; freezing automatic installs"
                        );
                        self.charged_job = None;
                        self.active_offer = None;
                        self.mode = Mode::Manual;
                        self.mode_reason = Some(code);
                        self.set_failed(Some(ver), code);
                        self.schedule_backoff();
                        Ok(TickAction::Continue)
                    }
                }
            }
            ControlOutcome::Response(ControlResponse::None)
            | ControlOutcome::Response(ControlResponse::Offer(_)) => {
                // Withdrawn, held, or superseded during self-test -> abort swap safely.
                self.discard_prepared(&prepared);
                self.active_offer = None;
                self.charged_job = None;
                self.state = UpdateState::Idle;
                self.subject = None;
                self.code = self.mode_reason;
                self.schedule_next_poll();
                Ok(TickAction::Continue)
            }
            ControlOutcome::Response(ControlResponse::Busy)
            | ControlOutcome::Unsupported
            | ControlOutcome::Response(_) => {
                // Clear `charged_job` so repeated Busy responses CANNOT bypass suppression!
                self.discard_prepared(&prepared);
                self.active_offer = None;
                self.charged_job = None;
                if let Some(ref mut st) = self.durable {
                    st.record_failure_cooldown(ver, unix_now_secs());
                    if let Some(ref cfg_fd) = self.config_dir {
                        let _ = save_state(cfg_fd, st);
                    }
                }
                self.schedule_backoff();
                Ok(TickAction::Continue)
            }
        }
    }

    /// Invoked ONLY if `CommandExt::exec` returns an error right after swap
    /// (while the close-on-exec agent lock is STILL held). Returns `Ok(())`
    /// iff verified backup restoration and durable journal persistence succeeded.
    pub fn handle_exec_failure(
        &mut self,
        install_dir: &Path,
        exe_name: &str,
        to_ver: Version,
        expected_new_sha: &str,
    ) -> Result<(), ReasonCode> {
        self.charged_job = None;
        let (Some(cfg_fd), Some(st)) = (self.config_dir.as_ref(), self.durable.as_mut()) else {
            return Err(ReasonCode::Io);
        };
        restore_verified_backup(
            install_dir,
            exe_name,
            cfg_fd,
            st,
            Some(expected_new_sha),
            to_ver,
            ReasonCode::Exec,
        )?;
        self.state = UpdateState::RolledBack;
        self.subject = Some(to_ver);
        self.code = Some(ReasonCode::Exec);
        self.schedule_next_poll();
        Ok(())
    }

    fn discard_prepared(&self, prepared: &PreparedCandidate) {
        if let Some(ref ident) = self.ident {
            if let Ok(dir_fd) = open_dir_nofollow_checked(&ident.install_dir, false, false) {
                cleanup_backup_tmp(&dir_fd, &prepared.backup_tmp_name);
            }
            if let Ok(staging) = StagingDir::open_existing_in(&ident.install_dir) {
                staging.discard(&prepared.signed.manifest.sha256);
            }
        }
    }

    fn cancel_transfer_and_join(&mut self, discard_partial: bool) {
        self.download = None;
        self.charged_job = None;
        self.resume_check_pending = false;
        match self.worker.take() {
            Some(WorkerJob::Ready(prepared)) => {
                self.discard_prepared(&prepared);
            }
            Some(WorkerJob::Running {
                cancel,
                mut handle,
                rx,
                ..
            }) => {
                cancel.store(true, Ordering::Release);
                if let Some(h) = handle.take() {
                    let _ = h.join();
                }
                if let Ok(Ok(prepared)) = rx.try_recv() {
                    self.discard_prepared(&prepared);
                }
            }
            None => {}
        }
        if discard_partial
            && let Some(ref offer) = self.active_offer
            && let Some(ref ident) = self.ident
            && let Ok(staging) = StagingDir::open_existing_in(&ident.install_dir)
        {
            staging.discard(&offer.manifest.sha256);
        }
        self.active_offer = None;
    }

    fn set_failed(&mut self, subject: Option<Version>, code: ReasonCode) {
        eprintln!(
            "Agent update failed: subject={} code={code}",
            subject.map_or_else(|| "-".to_owned(), |v| v.to_string())
        );
        self.state = UpdateState::Failed;
        self.subject = subject;
        self.code = Some(code);
        if let (Some(cfg_fd), Some(st)) = (self.config_dir.as_ref(), self.durable.as_mut()) {
            st.last = Some(LastResult {
                version: subject.map(|v| v.to_string()),
                state: UpdateState::Failed.as_str().to_owned(),
                code: Some(code.as_str().to_owned()),
                at: unix_now_secs(),
            });
            let _ = save_state(cfg_fd, st);
        }
    }

    fn schedule_next_poll(&mut self) {
        self.next_check_at = Instant::now() + jittered_interval(self.poll_interval);
    }

    fn schedule_backoff(&mut self) {
        let wait = Duration::from_secs(self.backoff_secs);
        self.backoff_secs = (self.backoff_secs * 2).min(MAX_BACKOFF_SECS);
        self.next_check_at = Instant::now() + jittered_interval(wait);
    }
}

enum CheckStep {
    Continue,
    Removed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::thread;

    use ed25519_dalek::SigningKey;
    use penatia_wire as wire;
    use penatia_wire::release::{CHUNK_SIZE, Manifest};
    use sha2::{Digest, Sha256};
    use state::{open_lock_nofollow, sha256_file};
    use tempfile::TempDir;

    use crate::protocol::Gateway;

    fn make_valid_elf(size: usize) -> Vec<u8> {
        let mut buf = vec![0u8; size.max(64)];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 2;
        buf[5] = 1;
        buf[6] = 1;
        buf[16..18].copy_from_slice(&3u16.to_le_bytes());
        buf[18..20].copy_from_slice(&62u16.to_le_bytes());
        buf
    }

    fn canonical_temp() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        (tmp, root)
    }

    fn setup_home() -> (TempDir, PathBuf, PathBuf) {
        let (tmp, home) = canonical_temp();
        let local = home.join(".local");
        let bin_dir = local.join("bin");
        let cfg_root = home.join(".config");
        let cfg_dir = cfg_root.join("penatia-agent");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::set_permissions(&local, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&cfg_root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&cfg_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let exe = bin_dir.join("penatia-agent");
        fs::write(&exe, make_valid_elf(128)).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        (tmp, home, exe)
    }

    fn list_tree(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            if let Ok(entries) = fs::read_dir(dir) {
                for e in entries.flatten() {
                    let p = e.path();
                    out.push(p.clone());
                    if p.is_dir() {
                        walk(&p, out);
                    }
                }
            }
        }
        walk(root, &mut out);
        out.sort();
        out
    }

    fn read_line(r: &mut BufReader<std::net::TcpStream>) -> String {
        let mut s = String::new();
        r.read_line(&mut s).unwrap();
        s.trim_end().to_owned()
    }

    fn sign_p1(key: &str, nonces: &str, dir: char, seq: u32, body: &str) -> String {
        let tag = wire::tag(key, &format!("P1{dir}{nonces}{seq:08x}{body}"));
        format!("{tag} {body}")
    }

    fn scripted_session<F>(handler: F) -> (Gateway, thread::JoinHandle<()>)
    where
        F: FnOnce(&mut BufReader<std::net::TcpStream>, &str, &str) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let key = "a".repeat(64);
        let id = "b".repeat(32);
        let gw: Gateway = serde_json::from_value(serde_json::json!({
            "id": id,
            "host": "127.0.0.1",
            "port": port,
            "key": key,
        }))
        .unwrap();
        let handle = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut r = BufReader::new(sock);
            let challenge = "1".repeat(32);
            writeln!(r.get_mut(), "{challenge}").unwrap();
            let nonces = challenge + &read_line(&mut r);
            let k = "a".repeat(64);
            let i = "b".repeat(32);
            assert_eq!(
                read_line(&mut r),
                sign_p1(&k, &nonces, 'D', 0, &format!("hello {i}"))
            );
            writeln!(r.get_mut(), "{}", sign_p1(&k, &nonces, 'G', 0, "ready")).unwrap();
            handler(&mut r, &k, &nonces);
        });
        (gw, handle)
    }

    #[test]
    fn symlinked_config_path_boots_non_fatally_and_keeps_reporting() {
        let (_tmp, root) = canonical_temp();
        let home = root.join("home");
        let real_cfg = root.join("real-config");
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        fs::create_dir_all(real_cfg.join("penatia-agent")).unwrap();
        fs::set_permissions(home.join(".local"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(home.join(".local/bin"), fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&real_cfg, home.join(".config")).unwrap();
        let exe = home.join(".local/bin/penatia-agent");
        fs::write(&exe, make_valid_elf(128)).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();

        // Default mode falls back safely to Manual(config) without failing startup.
        let u = Updater::boot_with_options(
            &home,
            &exe,
            None,
            vec![],
            ReleaseKeys::empty(),
            None,
            Duration::from_secs(300),
            600,
        );
        assert_eq!(u.mode, Mode::Manual);
        assert_eq!(u.mode_reason, Some(ReasonCode::Config));
        assert!(u.config_dir.is_none());

        // PENATIA_UPDATE=off also boots cleanly without error!
        let u_off = Updater::boot_with_options(
            &home,
            &exe,
            None,
            vec![],
            ReleaseKeys::empty(),
            Some("off".into()),
            Duration::from_secs(300),
            600,
        );
        assert_eq!(u_off.mode, Mode::Off);
        assert!(u_off.config_dir.is_none());
    }

    #[test]
    fn manual_paths_readonly_status_argv0_symlink_and_local_modes() {
        let (_tmp, home, exe) = setup_home();
        let cfg_dir =
            open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true).unwrap();

        // Read-only --update-status MUST NOT create `.penatia-agent-update` or any file!
        let before_tree = list_tree(&home);
        assert!(print_update_status(&home, &exe, Some(&exe)).is_ok());
        assert_eq!(
            list_tree(&home),
            before_tree,
            "--update-status must not mutate filesystem"
        );

        // Cargo target/ path is rejected.
        let cargo_bin = home.join("repo/target/release/penatia-agent");
        assert!(check_install_path_policy(&home, &cargo_bin, true).is_err());
        // System path is rejected.
        assert!(
            check_install_path_policy(&home, Path::new("/usr/local/bin/penatia-agent"), true)
                .is_err()
        );
        // Custom user path requires explicit auto.
        let custom = home.join("bin/penatia-agent");
        assert!(check_install_path_policy(&home, &custom, false).is_err());
        assert!(check_install_path_policy(&home, &custom, true).is_ok());

        // Symlink launcher detected BOTH directly AND via argv[0] even when exe_path is resolved!
        let link = home.join(".local/bin/sym-agent");
        symlink(&exe, &link).unwrap();
        assert!(inspect_install_readonly(&link, None).is_err());
        assert!(inspect_install_readonly(&exe, Some(&link)).is_err());

        // Group-writable binary falls back to manual.
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(inspect_install_readonly(&exe, Some(&exe)).is_err());
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();

        // Unsafe group-writable ancestor directory falls back to manual.
        fs::set_permissions(home.join(".local"), fs::Permissions::from_mode(0o770)).unwrap();
        assert!(inspect_install_readonly(&exe, Some(&exe)).is_err());
        fs::set_permissions(home.join(".local"), fs::Permissions::from_mode(0o700)).unwrap();

        // PENATIA_UPDATE=off stays off even when install path is unwritable.
        let (mode, _, _, _) =
            resolve_effective_mode(&home, &link, Some(&link), &cfg_dir, Some("off"), false);
        assert_eq!(mode, Mode::Off);

        // Invalid PENATIA_UPDATE -> manual with config code.
        let (mode, reason, _, _) =
            resolve_effective_mode(&home, &exe, Some(&exe), &cfg_dir, Some("bogus"), false);
        assert_eq!(mode, Mode::Manual);
        assert_eq!(reason, Some(ReasonCode::Config));
    }

    #[test]
    fn backoff_grows_exponentially_to_6h_cap_and_survives_reconnect() {
        let (_tmp, home, exe) = setup_home();
        let signing = SigningKey::from_bytes(&[1u8; 32]);
        let stranger = SigningKey::from_bytes(&[9u8; 32]);
        let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
        let payload = make_valid_elf(128);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let target = Target::current().unwrap();
        let bad_offer = SignedRelease::sign(
            &stranger,
            Manifest::new(Version(9, 0, 0), target, payload.len() as u32, digest).unwrap(),
        );

        let mut u = Updater::boot_with_options(
            &home,
            &exe,
            Some(&exe),
            vec![],
            keys,
            None,
            Duration::from_secs(300),
            600,
        );
        assert_eq!(u.backoff_secs, 300);

        let expected = [
            600u64,
            1200,
            2400,
            4800,
            9600,
            19200,
            MAX_BACKOFF_SECS,
            MAX_BACKOFF_SECS,
        ];
        for exp in expected {
            u.handle_offer(bad_offer.clone());
            assert_eq!(u.backoff_secs, exp, "backoff must double until 6h cap");
            let due = u.next_check_at;
            // Reconnect with NO active partial MUST preserve backoff and next_check_at!
            u.on_new_session();
            assert_eq!(u.backoff_secs, exp);
            assert_eq!(u.next_check_at, due);
            assert!(!u.resume_check_pending);
        }
    }

    #[test]
    fn lock_precedes_recovery_and_exec_failure_keeps_lock_and_refuses_corrupt_backup() {
        let (_tmp, home, exe) = setup_home();
        let cfg_dir =
            open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true).unwrap();
        let lock1 = open_lock_nofollow(&cfg_dir).unwrap();
        lock1.try_lock().unwrap();

        // Second process contender cannot acquire lock while first holds it through exec failure.
        let lock2 = open_lock_nofollow(&cfg_dir).unwrap();
        assert!(lock2.try_lock().is_err());

        // Damaged backup causes handle_exec_failure to return Err (refusing fallback re-exec!).
        let mut u = Updater::boot_with_options(
            &home,
            &exe,
            Some(&exe),
            vec![],
            ReleaseKeys::empty(),
            None,
            Duration::from_secs(300),
            600,
        );
        let new_sha = sha256_file(&exe).unwrap().0;
        let prev_path = exe.parent().unwrap().join(install::PREV_FILE_NAME);
        fs::write(&prev_path, b"corrupt-backup").unwrap();
        fs::set_permissions(&prev_path, fs::Permissions::from_mode(0o700)).unwrap();
        if let Some(ref mut st) = u.durable {
            st.backup = Some(state::BackupMeta {
                version: "0.1.9".into(),
                sha256: "a".repeat(64),
                size: 128,
            });
        }
        assert_eq!(
            u.handle_exec_failure(
                exe.parent().unwrap(),
                "penatia-agent",
                Version(9, 0, 0),
                &new_sha
            ),
            Err(ReasonCode::History)
        );
        // Lock is STILL held by lock1.
        assert!(lock2.try_lock().is_err());
    }

    #[test]
    fn removal_cancels_worker_and_durably_deletes_gateway_credential() {
        let (_tmp, home, exe) = setup_home();
        let cfg_path = home.join(".config/penatia-agent");
        let gw_path = cfg_path.join("gateway.json");
        fs::write(&gw_path, b"{\"id\":\"test\"}").unwrap();
        fs::set_permissions(&gw_path, fs::Permissions::from_mode(0o600)).unwrap();

        let mut u = Updater::boot_with_options(
            &home,
            &exe,
            Some(&exe),
            vec![],
            ReleaseKeys::empty(),
            None,
            Duration::from_secs(300),
            600,
        );

        // Spawn a slow cancellable worker thread and confirm `on_removed` cancels & joins it!
        let cancel = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let c_bg = Arc::clone(&cancel);
        let f_bg = Arc::clone(&finished);
        let (_tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            while !c_bg.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
            }
            f_bg.store(true, Ordering::Release);
        });
        let signing = SigningKey::from_bytes(&[2u8; 32]);
        let m =
            Manifest::new(Version(9, 0, 1), Target::current().unwrap(), 128, [1u8; 32]).unwrap();
        u.worker = Some(WorkerJob::Running {
            signed: SignedRelease::sign(&signing, m),
            job_id: 1,
            cancel,
            handle: Some(handle),
            rx,
        });

        u.on_removed(&cfg_path, "gateway.json").unwrap();
        assert!(
            finished.load(Ordering::Acquire),
            "worker must be cancelled and joined"
        );
        assert!(!gw_path.exists(), "gateway.json must be durably deleted");
    }

    #[test]
    fn reject_bad_signature_untrusted_target_downgrade_and_legacy_dot() {
        let signing = SigningKey::from_bytes(&[1u8; 32]);
        let stranger = SigningKey::from_bytes(&[9u8; 32]);
        let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
        let payload = make_valid_elf(128);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let target = Target::current().unwrap();
        let wrong_target = match target {
            Target::LinuxX86_64 => Target::LinuxAarch64,
            _ => Target::LinuxX86_64,
        };

        let cases: Vec<(&str, ControlResponse, Option<ReasonCode>)> = vec![
            (
                "reject_bad_signature",
                {
                    let m = Manifest::new(Version(9, 0, 0), target, payload.len() as u32, digest)
                        .unwrap();
                    let mut s = SignedRelease::sign(&signing, m);
                    s.signature[0] ^= 0xff;
                    ControlResponse::Offer(s)
                },
                Some(ReasonCode::Sig),
            ),
            (
                "reject_untrusted_key",
                {
                    let m = Manifest::new(Version(9, 0, 0), target, payload.len() as u32, digest)
                        .unwrap();
                    ControlResponse::Offer(SignedRelease::sign(&stranger, m))
                },
                Some(ReasonCode::Sig),
            ),
            (
                "reject_wrong_target",
                {
                    let m =
                        Manifest::new(Version(9, 0, 0), wrong_target, payload.len() as u32, digest)
                            .unwrap();
                    ControlResponse::Offer(SignedRelease::sign(&signing, m))
                },
                Some(ReasonCode::Target),
            ),
            (
                "reject_same_version",
                {
                    let m = Manifest::new(agent_version(), target, payload.len() as u32, digest)
                        .unwrap();
                    ControlResponse::Offer(SignedRelease::sign(&signing, m))
                },
                Some(ReasonCode::Downgrade),
            ),
            (
                "reject_strict_downgrade",
                {
                    let m = Manifest::new(Version(0, 0, 1), target, payload.len() as u32, digest)
                        .unwrap();
                    ControlResponse::Offer(SignedRelease::sign(&signing, m))
                },
                Some(ReasonCode::Downgrade),
            ),
        ];

        for (name, reply, expected_code) in cases {
            let (_tmp, home, exe) = setup_home();
            let before_sha = sha256_file(&exe).unwrap().0;
            let reply_str = reply.encode().unwrap();
            let (gw, server) = scripted_session(move |r, k, nonces| {
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
                let req = read_line(r);
                assert!(req.contains("au1 check"), "{name}: {req}");
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, &reply_str)).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 3, ".")).unwrap();
            });
            let mut updater = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            );
            let mut session = gw.connect().unwrap();
            assert_eq!(session.hello().unwrap(), Reply::Accepted);
            updater.tick(&mut session, Instant::now()).unwrap();
            server.join().unwrap();
            assert_eq!(updater.code, expected_code, "{name}");
            assert_eq!(sha256_file(&exe).unwrap().0, before_sha, "{name}");
        }

        // legacy_dot_keeps_reporting
        let (_tmp, home, exe) = setup_home();
        let (gw, server) = scripted_session(move |r, k, nonces| {
            let _ = read_line(r);
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
            let _ = read_line(r);
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, ".")).unwrap();
            let _ = read_line(r);
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 3, ".")).unwrap();
        });
        let mut updater = Updater::boot_with_options(
            &home,
            &exe,
            Some(&exe),
            vec![],
            keys,
            None,
            Duration::from_secs(300),
            600,
        );
        let mut session = gw.connect().unwrap();
        assert_eq!(session.hello().unwrap(), Reply::Accepted);
        updater.tick(&mut session, Instant::now()).unwrap();
        assert!(updater.unsupported_session);
        assert_eq!(session.report("{}", None).unwrap(), Reply::Accepted);
        server.join().unwrap();
    }

    #[test]
    fn reject_flipped_binary_offset_gone_leave_and_resume() {
        let signing = SigningKey::from_bytes(&[4u8; 32]);
        let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
        let target = Target::current().unwrap();
        let payload = make_valid_elf(CHUNK_SIZE * 2 + 100);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let manifest =
            Manifest::new(Version(9, 0, 1), target, payload.len() as u32, digest).unwrap();
        let signed = SignedRelease::sign(&signing, manifest);
        let offer_str = ControlResponse::Offer(signed.clone()).encode().unwrap();

        // 1. reject_flipped_binary (worker catches digest mismatch off-thread!)
        {
            let (_tmp, home, exe) = setup_home();
            let before = sha256_file(&exe).unwrap().0;
            let mut bad = payload.clone();
            bad[100] ^= 0x55;
            let offer_s = offer_str.clone();
            let (gw, server) = scripted_session(move |r, k, nonces| {
                let mut seq = 1u32;
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
                seq += 1;
                let _ = read_line(r); // check
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, &offer_s)).unwrap();
                seq += 1;
                let _ = read_line(r); // downloading metadata
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
                seq += 1;
                let mut off = 0usize;
                while off < bad.len() {
                    let _ = read_line(r);
                    let end = (off + CHUNK_SIZE).min(bad.len());
                    let data = ControlResponse::Data {
                        offset: off as u32,
                        bytes: bad[off..end].to_vec(),
                    }
                    .encode()
                    .unwrap();
                    writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, &data)).unwrap();
                    seq += 1;
                    off = end;
                }
            });
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            );
            let mut s = gw.connect().unwrap();
            s.hello().unwrap();
            u.tick(&mut s, Instant::now()).unwrap();
            server.join().unwrap();
            // Wait for off-thread background worker to complete digest check.
            for _ in 0..50 {
                u.poll_worker();
                if u.worker.is_none() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(u.code, Some(ReasonCode::Digest));
            assert_eq!(sha256_file(&exe).unwrap().0, before);
        }

        // 2. reject_offset_overlap_or_oversize
        {
            let (_tmp, home, exe) = setup_home();
            let offer_s = offer_str.clone();
            let (gw, server) = scripted_session(move |r, k, nonces| {
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, &offer_s)).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 3, ".")).unwrap();
                let _ = read_line(r);
                let bad_off = ControlResponse::Data {
                    offset: 10,
                    bytes: vec![1, 2, 3],
                }
                .encode()
                .unwrap();
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 4, &bad_off)).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 5, ".")).unwrap();
            });
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            );
            let mut s = gw.connect().unwrap();
            s.hello().unwrap();
            u.tick(&mut s, Instant::now()).unwrap();
            server.join().unwrap();
            assert_eq!(u.code, Some(ReasonCode::Offset));
        }

        // 3. gone_mid_download
        {
            let (_tmp, home, exe) = setup_home();
            let offer_s = offer_str.clone();
            let (gw, server) = scripted_session(move |r, k, nonces| {
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, &offer_s)).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 3, ".")).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 4, "au1 gone")).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 5, ".")).unwrap();
            });
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            );
            let mut s = gw.connect().unwrap();
            s.hello().unwrap();
            u.tick(&mut s, Instant::now()).unwrap();
            server.join().unwrap();
            assert_eq!(u.code, Some(ReasonCode::Gone));
        }

        // 4. leave_during_get_removes_only_pairing
        {
            let (_tmp, home, exe) = setup_home();
            let offer_s = offer_str.clone();
            let (gw, server) = scripted_session(move |r, k, nonces| {
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, &offer_s)).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 3, ".")).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 4, "leave")).unwrap();
            });
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            );
            let mut s = gw.connect().unwrap();
            s.hello().unwrap();
            assert!(matches!(
                u.tick(&mut s, Instant::now()).unwrap(),
                TickAction::Removed
            ));
            server.join().unwrap();
        }

        // 5. disconnect_mid_chunk_resumes (partial preserved on disconnect, second session resumes at offset 690)
        {
            let (_tmp, home, exe) = setup_home();
            let p1 = payload.clone();
            let offer1 = offer_str.clone();
            let (gw1, srv1) = scripted_session(move |r, k, nonces| {
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, &offer1)).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 3, ".")).unwrap();
                let get0 = read_line(r);
                assert!(get0.ends_with(" 0"), "{get0}");
                let d0 = ControlResponse::Data {
                    offset: 0,
                    bytes: p1[..CHUNK_SIZE].to_vec(),
                }
                .encode()
                .unwrap();
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 4, &d0)).unwrap();
            });
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            );
            let mut s1 = gw1.connect().unwrap();
            s1.hello().unwrap();
            assert!(u.tick(&mut s1, Instant::now()).is_err());
            srv1.join().unwrap();

            // Reconnect: updater allows ONE immediate resume check and resumes at offset 690!
            let resumed_at_690 = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&resumed_at_690);
            let offer2 = offer_str;
            let (gw2, srv2) = scripted_session(move |r, k, nonces| {
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, &offer2)).unwrap();
                let get1 = read_line(r);
                if get1.ends_with(&format!(" {CHUNK_SIZE}")) {
                    flag.store(true, Ordering::SeqCst);
                }
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 3, "au1 busy")).unwrap();
            });
            u.on_new_session();
            assert!(u.resume_check_pending);
            let mut s2 = gw2.connect().unwrap();
            s2.hello().unwrap();
            u.tick(&mut s2, Instant::now()).unwrap();
            srv2.join().unwrap();
            assert!(resumed_at_690.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn self_test_mismatch_hang_and_cancel_never_swap() {
        let (_tmp, root) = canonical_temp();
        let cancel = AtomicBool::new(false);
        let bad = root.join("bad-bin");
        fs::write(&bad, "#!/bin/sh\necho wrong-version\n").unwrap();
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            install::run_self_test(
                &bad,
                Version(9, 0, 0),
                Target::LinuxX86_64,
                Duration::from_secs(2),
                &cancel,
            ),
            Err(ReasonCode::Selftest)
        );

        let hang = root.join("hang-bin");
        fs::write(&hang, "#!/bin/sh\nsleep 30\n").unwrap();
        fs::set_permissions(&hang, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            install::run_self_test(
                &hang,
                Version(9, 0, 0),
                Target::LinuxX86_64,
                Duration::from_millis(150),
                &cancel,
            ),
            Err(ReasonCode::Timeout)
        );

        // Cooperative cancel kills running self-test promptly.
        cancel.store(true, Ordering::Release);
        assert_eq!(
            install::run_self_test(
                &hang,
                Version(9, 0, 0),
                Target::LinuxX86_64,
                Duration::from_secs(5),
                &cancel,
            ),
            Err(ReasonCode::Gone)
        );
    }

    #[test]
    fn hold_and_busy_during_staged_check_cancel_swap_and_clear_charged_job() {
        let (_tmp, home, exe) = setup_home();
        let before = sha256_file(&exe).unwrap().0;
        let signing = SigningKey::from_bytes(&[6u8; 32]);
        let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
        let target = Target::current().unwrap();
        let payload = make_valid_elf(128);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let m = Manifest::new(Version(9, 0, 2), target, payload.len() as u32, digest).unwrap();
        let signed = SignedRelease::sign(&signing, m);

        for reply in ["au1 none", "au1 busy"] {
            let staging = StagingDir::open_in(exe.parent().unwrap()).unwrap();
            let staged_name = StagingDir::partial_name(&digest);
            let staged_path = staging.path().join(&staged_name);
            fs::write(&staged_path, &payload).unwrap();
            fs::set_permissions(&staged_path, fs::Permissions::from_mode(0o700)).unwrap();
            let st_meta = fs::metadata(&staged_path).unwrap();
            let ident = inspect_install_readonly(&exe, Some(&exe)).unwrap();
            let dir_fd = open_dir_nofollow_checked(exe.parent().unwrap(), false, false).unwrap();
            let (tmp_name, backup_meta) = install::prepare_backup_tmp(
                &dir_fd,
                "penatia-agent",
                &ident.image,
                agent_version(),
                true,
            )
            .unwrap();

            let reply_owned = reply.to_owned();
            let (gw, server) = scripted_session(move |r, k, nonces| {
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
                let req = read_line(r);
                assert!(req.contains("au1 check"), "{req}");
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, &reply_owned)).unwrap();
            });

            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            );
            if let Some(ref mut st) = u.durable {
                let _ = st.charge_attempt(Version(9, 0, 2), agent_version(), unix_now_secs());
            }
            u.charged_job = Some((Version(9, 0, 2), digest, 42));
            u.state = UpdateState::Staged;
            u.subject = Some(Version(9, 0, 2));
            u.worker = Some(WorkerJob::Ready(PreparedCandidate {
                signed: signed.clone(),
                staged_name,
                staged_dev: st_meta.dev(),
                staged_ino: st_meta.ino(),
                backup_tmp_name: tmp_name.clone(),
                backup_meta,
                job_id: 42,
            }));
            let mut s = gw.connect().unwrap();
            s.hello().unwrap();
            assert!(matches!(
                u.tick(&mut s, Instant::now()).unwrap(),
                TickAction::Continue
            ));
            server.join().unwrap();
            assert_eq!(sha256_file(&exe).unwrap().0, before);
            assert!(!exe.parent().unwrap().join(&tmp_name).exists());
            // Critical (Astra B7): `charged_job` MUST be cleared on BOTH hold and busy!
            assert!(u.charged_job.is_none());
        }
    }

    #[test]
    fn suppress_failed_version_after_restart() {
        let (_tmp, home, exe) = setup_home();
        let cfg_dir =
            open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true).unwrap();
        let live_sha = sha256_file(&exe).unwrap().0;
        let mut st = UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some(live_sha));
        st.charge_attempt(Version(9, 0, 3), agent_version(), unix_now_secs())
            .unwrap();
        save_state(&cfg_dir, &st).unwrap();

        let u = Updater::boot_with_options(
            &home,
            &exe,
            Some(&exe),
            vec![],
            ReleaseKeys::empty(),
            None,
            Duration::from_secs(300),
            600,
        );
        assert!(
            u.durable
                .as_ref()
                .unwrap()
                .is_suppressed(Version(9, 0, 3), unix_now_secs())
        );
        assert!(
            !u.durable
                .as_ref()
                .unwrap()
                .is_suppressed(Version(9, 0, 4), unix_now_secs())
        );
    }

    #[test]
    fn slow_download_makes_positive_progress_and_keeps_host_and_conol_alive() {
        let (_tmp, home, exe) = setup_home();
        let signing = SigningKey::from_bytes(&[11u8; 32]);
        let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
        let target = Target::current().unwrap();
        let payload = make_valid_elf(CHUNK_SIZE * 5);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let m = Manifest::new(Version(9, 0, 5), target, payload.len() as u32, digest).unwrap();
        let signed = SignedRelease::sign(&signing, m);
        let offer_s = ControlResponse::Offer(signed).encode().unwrap();
        let p_clone = payload.clone();

        let (gw, server) = scripted_session(move |r, k, nonces| {
            let mut seq = 1u32;
            let _ = read_line(r);
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            seq += 1;
            let _ = read_line(r);
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, &offer_s)).unwrap();
            seq += 1;
            let _ = read_line(r);
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            seq += 1;
            let mut saw_host_during_download = false;
            let mut saw_conol_during_download = false;
            let mut off = 0usize;
            let mut chunks_served = 0usize;
            while !saw_conol_during_download {
                let line = read_line(r);
                if line.contains("au1 get") {
                    thread::sleep(Duration::from_millis(120));
                    let end = (off + CHUNK_SIZE).min(p_clone.len());
                    let data = ControlResponse::Data {
                        offset: off as u32,
                        bytes: p_clone[off..end].to_vec(),
                    }
                    .encode()
                    .unwrap();
                    writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, &data)).unwrap();
                    off = end;
                    chunks_served += 1;
                } else if line.contains(r#""cpu""#) {
                    saw_host_during_download = true;
                    writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
                } else if line.contains(r#""conol""#) {
                    saw_conol_during_download = true;
                    writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
                } else {
                    writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
                }
                seq += 1;
            }
            assert!(chunks_served >= 1, "must make positive chunk progress");
            assert!(saw_host_during_download && saw_conol_during_download);
        });

        let mut u = Updater::boot_with_options(
            &home,
            &exe,
            Some(&exe),
            vec![],
            keys,
            None,
            Duration::from_secs(300),
            600,
        );
        let mut s = gw.connect().unwrap();
        s.hello().unwrap();
        let fake_start = Instant::now() - Duration::from_millis(3750);
        u.tick(&mut s, fake_start).unwrap();
        let dl = u
            .download
            .as_ref()
            .expect("download should pause at 4s cutoff");
        assert!(dl.offset() >= CHUNK_SIZE as u32, "must advance offset");
        let conol = r#"{"conol":{"v":1,"e":[["prod","offline"],null,null]}}"#;
        assert_eq!(
            s.report(r#"{"cpu":1}"#, Some(conol)).unwrap(),
            Reply::Accepted
        );
        server.join().unwrap();
    }
}
