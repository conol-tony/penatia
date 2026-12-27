//! Automatic update coordinator for `penatia-agent`: identity, local mode
//! resolution, boot recovery, in-band `au1` polling/chunking, non-blocking
//! background verification, atomic commit, probation confirmation, and
//! offline `--rollback` / `--update-status`.

pub mod download;
pub mod install;
pub mod state;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use penatia_plugin_host_monitor::agent::AgentInfo;
use penatia_wire::release::{
    Check, ControlRequest, ControlResponse, Mode, ReasonCode, ReleaseKeys, SignedRelease, Target,
    UpdateState, Version, verify_manifest,
};

use crate::protocol::{ControlOutcome, Reply, Session};

use download::{DownloadJob, StagingDir};
use install::{
    InstallIdentity, PreparedCandidate, ProbationGate, ProbationWinner, SELF_TEST_TIMEOUT,
    check_disk_space, cleanup_backup_tmp, commit_swap, exec_installed, inspect_install,
    reconcile_redundant_prev_link, remaining_probation, restore_verified_backup, unix_now_secs,
    verify_and_prepare_staged,
};
#[cfg(not(feature = "test-fixtures"))]
use state::DEFAULT_PROBATION_SECS;
use state::{
    LastResult, LocalModeSetting, MAX_PROBATION_STARTS, ModeSource, PendingPhase, StateLoad,
    UpdateStateFile, check_install_path_policy, load_config, load_state, open_dir_nofollow,
    save_state, sha256_file,
};

pub const VERSION_STR: &str = env!("PENATIA_AGENT_VERSION");
pub const BUILD_ID: &str = env!("PENATIA_AGENT_BUILD_ID");

const MAX_CHUNKS_PER_CYCLE: usize = 2048;
const CHUNK_CUTOFF: Duration = Duration::from_secs(4);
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

/// Read-only `--update-status` snapshot (never writes or acquires lock).
pub fn print_update_status(home: &Path, exe_path: &Path) -> Result<()> {
    let version = agent_version();
    let platform = platform_string();
    let keys = default_trusted_keys();
    let key_ids: Vec<String> = keys.key_ids().into_iter().map(|k| k.to_string()).collect();

    let cfg_path = home.join(".config/penatia-agent");
    let env_mode = std::env::var("PENATIA_UPDATE").ok();
    let (eff_mode, reason, state_summary) = match open_dir_nofollow(&cfg_path, false) {
        Ok(cfg_dir) => {
            let (mode, reason, st) =
                resolve_effective_mode(home, exe_path, &cfg_dir, env_mode.as_deref());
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
        if let Some(l) = st.last {
            println!(
                "last           {} version={} code={}",
                l.state,
                l.version.as_deref().unwrap_or("-"),
                l.code.as_deref().unwrap_or("-")
            );
        }
        let now = unix_now_secs();
        if st.bad.is_empty() {
            println!("suppressed     none");
        } else {
            let list: Vec<String> = st
                .bad
                .iter()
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
            println!("suppressed     {}", list.join(", "));
        }
    } else {
        println!("pending        none");
        println!("backup         none");
    }
    Ok(())
}

/// Offline `--rollback` requiring the service stopped (acquires exclusive lock).
pub fn offline_rollback(home: &Path, exe_path: &Path) -> Result<()> {
    let cfg_path = home.join(".config/penatia-agent");
    let cfg_dir = open_dir_nofollow(&cfg_path, false)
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
    restore_verified_backup(
        install_dir,
        exe_name,
        &cfg_dir,
        &mut st,
        current,
        ReasonCode::Probation,
        unix_now_secs(),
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
    cfg_dir: &File,
    env_override: Option<&str>,
) -> (Mode, Option<ReasonCode>, Option<UpdateStateFile>) {
    let exe_str = exe_path.to_string_lossy().into_owned();
    let loaded_state = match load_state(cfg_dir, &exe_str) {
        StateLoad::Missing => Ok(None),
        StateLoad::Loaded(st) => Ok(Some(*st)),
        StateLoad::Foreign(_) => Err(ReasonCode::Config),
        StateLoad::Corrupt => Err(ReasonCode::History),
    };
    let cfg = load_config(cfg_dir, env_override);

    match cfg {
        Err(code) => (Mode::Manual, Some(code), loaded_state.ok().flatten()),
        Ok((LocalModeSetting::Off, _)) => (Mode::Off, None, loaded_state.ok().flatten()),
        Ok((LocalModeSetting::Notify, _)) => {
            if Target::current().is_none() {
                (
                    Mode::Manual,
                    Some(ReasonCode::Unsupported),
                    loaded_state.ok().flatten(),
                )
            } else {
                (Mode::Notify, None, loaded_state.ok().flatten())
            }
        }
        Ok((LocalModeSetting::Auto, source)) => {
            let explicit_auto = !matches!(source, ModeSource::Default);
            if Target::current().is_none() {
                return (
                    Mode::Manual,
                    Some(ReasonCode::Unsupported),
                    loaded_state.ok().flatten(),
                );
            }
            if let Err(code) = check_install_path_policy(home, exe_path, explicit_auto) {
                return (Mode::Manual, Some(code), loaded_state.ok().flatten());
            }
            if let Err(code) = inspect_install(exe_path) {
                return (Mode::Manual, Some(code), loaded_state.ok().flatten());
            }
            match loaded_state {
                Ok(st) => (Mode::Auto, None, st),
                Err(code) => (Mode::Manual, Some(code), None),
            }
        }
    }
}

enum WorkerJob {
    Running {
        signed: SignedRelease,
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
        fallback_state: Box<(PathBuf, String, Version)>,
    },
}

/// Long-lived update coordinator surviving reconnects.
pub struct Updater {
    version: Version,
    target: Option<Target>,
    keys: ReleaseKeys,
    exe_path: PathBuf,
    orig_args: Vec<String>,
    config_dir: File,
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
    unsupported_session: bool,
    skip_pre_report_probation: bool,
    probation_gate: Option<ProbationGate>,
    /// Active in-memory transfer (cleared on gone/cancel/offer change).
    active_offer: Option<SignedRelease>,
    download: Option<DownloadJob>,
    worker: Option<WorkerJob>,
    /// Tracks version whose install attempt was already charged in this process
    /// so staged reauthorization does not suppress itself.
    charged_in_memory: Option<Version>,
}

impl Updater {
    /// Initialize updater AFTER acquiring the agent lock, and run boot recovery
    /// BEFORE any readers, enrollment, DNS, or reconnect sleeps.
    pub fn boot(
        home: &Path,
        exe_path: &Path,
        orig_args: Vec<String>,
        keys: ReleaseKeys,
    ) -> Result<Self> {
        Self::boot_with_options(
            home,
            exe_path,
            orig_args,
            keys,
            std::env::var("PENATIA_UPDATE").ok(),
            default_poll_interval(),
            default_probation_secs(),
        )
    }

    pub fn boot_with_options(
        home: &Path,
        exe_path: &Path,
        orig_args: Vec<String>,
        keys: ReleaseKeys,
        env_override: Option<String>,
        poll_interval: Duration,
        probation_secs: i64,
    ) -> Result<Self> {
        let cfg_path = home.join(".config/penatia-agent");
        let config_dir = open_dir_nofollow(&cfg_path, true)?;
        let version = agent_version();
        let target = Target::current();
        let exe_str = exe_path.to_string_lossy().into_owned();

        let (mut mode, mut mode_reason, loaded_state) =
            resolve_effective_mode(home, exe_path, &config_dir, env_override.as_deref());
        let ident = if mode == Mode::Auto {
            inspect_install(exe_path).ok()
        } else {
            None
        };

        // Recovery of an already-swapped binary remains enabled in ALL modes
        // whenever the state journal matches THIS install path!
        let mut durable = loaded_state;
        let mut probation_gate = None;
        let mut state = UpdateState::Idle;
        let mut subject = None;
        let mut code = mode_reason;

        if let Some(ref mut st) = durable {
            if let Some(pending) = st.pending.clone() {
                let now_unix = unix_now_secs();
                let install_dir = exe_path.parent().unwrap_or_else(|| Path::new("/"));
                let exe_name = exe_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("penatia-agent");
                let live_sha = sha256_file(exe_path).ok().map(|(h, _)| h);

                match pending.phase {
                    PendingPhase::Install => {
                        let from_ver = pending.from.parse::<Version>().ok();
                        let to_ver = pending.to.parse::<Version>().ok();
                        if from_ver == Some(version) {
                            // Interrupted before staged -> live rename completed.
                            st.pending = None;
                            if let Some(tv) = to_ver {
                                st.record_failure_cooldown(tv, now_unix);
                            }
                            st.last = Some(LastResult {
                                version: Some(pending.to.clone()),
                                state: UpdateState::Failed.as_str().to_owned(),
                                code: Some(ReasonCode::Swap.as_str().to_owned()),
                                at: now_unix,
                            });
                            let _ = save_state(&config_dir, st);
                            reconcile_redundant_prev_link(install_dir, exe_name);
                            state = UpdateState::Failed;
                            subject = to_ver;
                            code = Some(ReasonCode::Swap);
                        } else if to_ver == Some(version)
                            && live_sha.as_deref() == Some(pending.sha256.as_str())
                        {
                            let tv = to_ver.unwrap();
                            if now_unix >= pending.deadline
                                || pending.starts >= MAX_PROBATION_STARTS
                            {
                                eprintln!(
                                    "Update probation exhausted for {tv}; restoring previous version"
                                );
                                match restore_verified_backup(
                                    install_dir,
                                    exe_name,
                                    &config_dir,
                                    st,
                                    tv,
                                    ReasonCode::Probation,
                                    now_unix,
                                ) {
                                    Ok(()) => {
                                        let err = exec_installed(exe_path, &orig_args);
                                        eprintln!("Rollback exec failed: {err}");
                                        std::process::exit(1);
                                    }
                                    Err(c) => {
                                        eprintln!(
                                            "Automatic rollback failed ({c}); manual rescue required"
                                        );
                                        mode = Mode::Manual;
                                        mode_reason = Some(c);
                                        state = UpdateState::Failed;
                                        subject = Some(tv);
                                        code = Some(c);
                                    }
                                }
                            } else {
                                // Increment & fsync starts BEFORE any network/collector work.
                                let next_starts = pending.starts.saturating_add(1);
                                if let Some(ref mut p) = st.pending {
                                    p.starts = next_starts;
                                }
                                st.last = Some(LastResult {
                                    version: Some(pending.to.clone()),
                                    state: UpdateState::Probation.as_str().to_owned(),
                                    code: None,
                                    at: now_unix,
                                });
                                let _ = save_state(&config_dir, st);

                                // Fixture-only crash hook: fires ONLY in test-fixtures builds
                                // after durable boot counting and before confirmation.
                                if fixture_should_crash_probation() {
                                    eprintln!(
                                        "test-fixtures: simulated probation crash (start {next_starts})"
                                    );
                                    std::process::exit(1);
                                }

                                // Start probation deadline watchdog immediately.
                                let rem =
                                    remaining_probation(now_unix, pending.deadline, probation_secs);
                                let wd_install_dir = install_dir.to_path_buf();
                                let wd_exe_name = exe_name.to_owned();
                                let wd_exe_path = exe_path.to_path_buf();
                                let wd_args = orig_args.clone();
                                let wd_cfg_path = cfg_path.clone();
                                let wd_exe_str = exe_str.clone();
                                probation_gate = Some(ProbationGate::start(rem, move || {
                                    eprintln!(
                                        "Update probation deadline elapsed for {tv}; restoring previous version"
                                    );
                                    if let Ok(cfg_fd) = open_dir_nofollow(&wd_cfg_path, false)
                                        && let StateLoad::Loaded(mut s) =
                                            load_state(&cfg_fd, &wd_exe_str)
                                        && restore_verified_backup(
                                            &wd_install_dir,
                                            &wd_exe_name,
                                            &cfg_fd,
                                            &mut s,
                                            tv,
                                            ReasonCode::Probation,
                                            unix_now_secs(),
                                        )
                                        .is_ok()
                                    {
                                        let err = exec_installed(&wd_exe_path, &wd_args);
                                        eprintln!("Watchdog rollback exec failed: {err}");
                                    }
                                    std::process::exit(1);
                                }));

                                state = UpdateState::Probation;
                                subject = Some(tv);
                                code = None;
                            }
                        } else {
                            // Unexpected file/state mismatch: disable updates preserving evidence.
                            mode = Mode::Manual;
                            mode_reason = Some(ReasonCode::History);
                            state = UpdateState::Failed;
                            subject = to_ver;
                            code = Some(ReasonCode::History);
                        }
                    }
                    PendingPhase::Restore => {
                        let from_ver = pending.from.parse::<Version>().ok();
                        let to_ver = pending.to.parse::<Version>().ok();
                        let reason = pending
                            .reason
                            .as_deref()
                            .and_then(|s| s.parse::<ReasonCode>().ok())
                            .unwrap_or(ReasonCode::Probation);
                        if from_ver == Some(version) {
                            // Already running old image: finalize restore journal.
                            st.pending = None;
                            st.backup = None;
                            st.live_sha256 = live_sha;
                            if let Some(tv) = to_ver {
                                st.record_failure_cooldown(tv, now_unix);
                            }
                            st.last = Some(LastResult {
                                version: Some(pending.to.clone()),
                                state: UpdateState::RolledBack.as_str().to_owned(),
                                code: Some(reason.as_str().to_owned()),
                                at: now_unix,
                            });
                            let _ = save_state(&config_dir, st);
                            state = UpdateState::RolledBack;
                            subject = to_ver;
                            code = Some(reason);
                        } else if to_ver == Some(version) {
                            let tv = to_ver.unwrap();
                            match restore_verified_backup(
                                install_dir,
                                exe_name,
                                &config_dir,
                                st,
                                tv,
                                reason,
                                now_unix,
                            ) {
                                Ok(()) => {
                                    let err = exec_installed(exe_path, &orig_args);
                                    eprintln!("Restore finalize exec failed: {err}");
                                    std::process::exit(1);
                                }
                                Err(c) => {
                                    mode = Mode::Manual;
                                    mode_reason = Some(c);
                                    state = UpdateState::Failed;
                                    subject = Some(tv);
                                    code = Some(c);
                                }
                            }
                        } else {
                            mode = Mode::Manual;
                            mode_reason = Some(ReasonCode::History);
                            state = UpdateState::Failed;
                            subject = to_ver;
                            code = Some(ReasonCode::History);
                        }
                    }
                }
            } else if let Some(ref last) = st.last
                && let Ok(last_st) = last.state.parse::<UpdateState>()
                && matches!(
                    last_st,
                    UpdateState::Applied | UpdateState::Failed | UpdateState::RolledBack
                )
            {
                state = last_st;
                subject = last.version.as_deref().and_then(|s| s.parse().ok());
                code = last.code.as_deref().and_then(|s| s.parse().ok());
            }
        } else if mode == Mode::Auto {
            let live_sha = ident.as_ref().map(|i| i.sha256.clone());
            durable = Some(UpdateStateFile::empty(exe_str, live_sha));
        }

        // Collect stale partials (> 7 days) on boot if staging dir exists.
        if let Some(ref id) = ident
            && let Ok(staging) = StagingDir::open_in(&id.install_dir)
        {
            staging.gc(None, SystemTime::now());
        }

        Ok(Self {
            version,
            target,
            keys,
            exe_path: exe_path.to_path_buf(),
            orig_args,
            config_dir,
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
            backoff_secs: poll_interval.as_secs().clamp(1, INITIAL_BACKOFF_SECS),
            last_metadata_sent: None,
            unsupported_session: false,
            skip_pre_report_probation: false,
            probation_gate,
            active_offer: None,
            download: None,
            worker: None,
            charged_in_memory: None,
        })
    }

    pub fn in_probation(&self) -> bool {
        self.state == UpdateState::Probation && self.probation_gate.is_some()
    }

    pub fn on_new_session(&mut self) {
        self.unsupported_session = false;
        self.last_metadata_sent = None;
        self.next_check_at = Instant::now();
        // Drop the in-memory chunk handle while preserving the partial file on
        // disk so the new session sends a fresh `au1 check` before resuming.
        self.download = None;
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
                Ok(ControlOutcome::Response(_)) => {}
                Err(err) => {
                    self.skip_pre_report_probation = true;
                    return Err(err);
                }
            }
        }
        Ok(Reply::Accepted)
    }

    /// Confirm probation after authenticated ready + first accepted regular
    /// host report cycle. Runs independently of update service availability.
    pub fn confirm_probation_if_pending(&mut self) {
        let Some(gate) = self.probation_gate.as_ref() else {
            return;
        };
        if !gate.try_win(ProbationWinner::Confirmed) {
            // Watchdog already won and is restoring/exiting.
            return;
        }
        self.probation_gate = None;
        let now_unix = unix_now_secs();
        if let Some(ref mut st) = self.durable {
            st.pending = None;
            st.live_sha256 = sha256_file(&self.exe_path).ok().map(|(h, _)| h);
            st.last = Some(LastResult {
                version: Some(self.version.to_string()),
                state: UpdateState::Applied.as_str().to_owned(),
                code: None,
                at: now_unix,
            });
            let _ = save_state(&self.config_dir, st);
        }
        self.state = UpdateState::Applied;
        self.subject = Some(self.version);
        self.code = None;
        self.next_check_at = Instant::now();
        eprintln!("Update confirmed: running penatia-agent {}", self.version);
    }

    /// Honor authenticated removal (`removed` / `leave`) first, canceling any
    /// transfer and restoring the verified old image if removal happened while
    /// a new build was still in probation. Caller must remove `gateway.json`
    /// BEFORE calling this!
    pub fn on_removed(&mut self) {
        self.cancel_transfer(false);
        if let Some(gate) = self.probation_gate.take()
            && gate.try_win(ProbationWinner::Removed)
            && let Some(ref mut st) = self.durable
            && st.pending.is_some()
        {
            let install_dir = self.exe_path.parent().unwrap_or_else(|| Path::new("/"));
            let exe_name = self
                .exe_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("penatia-agent");
            if restore_verified_backup(
                install_dir,
                exe_name,
                &self.config_dir,
                st,
                self.version,
                ReasonCode::Probation,
                unix_now_secs(),
            )
            .is_ok()
            {
                let err = exec_installed(&self.exe_path, &self.orig_args);
                eprintln!("Removal rollback exec failed: {err}");
            }
        }
    }

    fn send_metadata_if_needed(&mut self, session: &mut Session<'_>) -> Result<Reply> {
        let info = self.current_agent_info();
        let should_send = match &self.last_metadata_sent {
            None => true,
            Some((prev, at)) => *prev != info || at.elapsed() >= METADATA_REFRESH_INTERVAL,
        };
        if !should_send {
            return Ok(Reply::Accepted);
        }
        if let Some(encoded) = info.encode() {
            match session.send_record(&encoded)? {
                Reply::Removed => return Ok(Reply::Removed),
                Reply::Accepted => {
                    self.last_metadata_sent = Some((info, Instant::now()));
                }
            }
        }
        Ok(Reply::Accepted)
    }

    /// Run one post-report update tick within the remaining report interval
    /// budget (`cycle_start + INTERVAL`).
    pub fn tick(&mut self, session: &mut Session<'_>, cycle_start: Instant) -> Result<TickAction> {
        // 1. Poll background verify/self-test worker non-blockingly.
        self.poll_worker();

        // 2. Send agent metadata if initial, changed, or > 10 min since last.
        if matches!(self.send_metadata_if_needed(session)?, Reply::Removed) {
            return Ok(TickAction::Removed);
        }

        // If unsupported on this platform or gateway lacks au1, skip control.
        if self.target.is_none() || self.unsupported_session {
            return Ok(TickAction::Continue);
        }

        // 3. If a candidate is prepared (Ready), perform fresh staged check and commit!
        if matches!(self.worker, Some(WorkerJob::Ready(_))) {
            return self.try_staged_commit(session);
        }

        // 4. Periodic or immediate check when due (and not busy in worker).
        if self.worker.is_none() && self.download.is_none() && Instant::now() >= self.next_check_at
        {
            match self.perform_check(session)? {
                CheckStep::Removed => return Ok(TickAction::Removed),
                CheckStep::Continue => {}
            }
            if matches!(self.send_metadata_if_needed(session)?, Reply::Removed) {
                return Ok(TickAction::Removed);
            }
        }

        // 5. If downloading, fetch chunks sequentially up to the 4 s cutoff / 2048 chunks.
        if self.download.is_some() {
            let chunk_deadline = cycle_start + CHUNK_CUTOFF;
            let mut fetched = 0usize;
            while self.download.is_some()
                && fetched < MAX_CHUNKS_PER_CYCLE
                && Instant::now() < chunk_deadline
            {
                let (sha256, offset) = {
                    let dl = self.download.as_ref().unwrap();
                    (dl.manifest().sha256, dl.offset())
                };
                match session.exchange_control(&ControlRequest::Get { sha256, offset })? {
                    ControlOutcome::Removed => return Ok(TickAction::Removed),
                    ControlOutcome::Unsupported => {
                        self.unsupported_session = true;
                        self.download = None;
                        self.schedule_next_poll();
                        break;
                    }
                    ControlOutcome::Response(ControlResponse::Gone) => {
                        let ver = self.active_offer.as_ref().map(|o| o.manifest.version);
                        self.cancel_transfer(true);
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
                                // Complete! Finalize on disk and spawn background verify + self-test.
                                let dl = self.download.take().unwrap();
                                let signed = self.active_offer.clone().unwrap();
                                self.start_background_verify(dl, signed);
                                break;
                            }
                            Ok(false) => {}
                            Err(code) => {
                                let ver = self.active_offer.as_ref().map(|o| o.manifest.version);
                                self.cancel_transfer(true);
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
            if matches!(self.send_metadata_if_needed(session)?, Reply::Removed) {
                return Ok(TickAction::Removed);
            }
        }

        Ok(TickAction::Continue)
    }

    fn perform_check(&mut self, session: &mut Session<'_>) -> Result<CheckStep> {
        let Some(check) = self.build_check() else {
            self.schedule_next_poll();
            return Ok(CheckStep::Continue);
        };
        match session.exchange_control(&ControlRequest::Check(check))? {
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
                self.schedule_backoff();
                Ok(CheckStep::Continue)
            }
            ControlOutcome::Response(ControlResponse::None) => {
                self.backoff_secs = self.poll_interval.as_secs().clamp(1, INITIAL_BACKOFF_SECS);
                // Cancel any outstanding candidate; retain terminal results.
                if matches!(
                    self.state,
                    UpdateState::Available | UpdateState::Downloading | UpdateState::Staged
                ) {
                    self.cancel_transfer(false);
                    self.state = UpdateState::Idle;
                    self.subject = None;
                    self.code = self.mode_reason;
                }
                self.schedule_next_poll();
                Ok(CheckStep::Continue)
            }
            ControlOutcome::Response(ControlResponse::Offer(signed)) => {
                self.backoff_secs = self.poll_interval.as_secs().clamp(1, INITIAL_BACKOFF_SECS);
                self.handle_offer(signed);
                Ok(CheckStep::Continue)
            }
            ControlOutcome::Response(_) => {
                self.schedule_backoff();
                Ok(CheckStep::Continue)
            }
        }
    }

    fn handle_offer(&mut self, signed: SignedRelease) {
        let ver = signed.manifest.version;
        // Validate signature, target, and strictly higher version BEFORE any download!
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
            && self.charged_in_memory != Some(ver)
            && st.is_suppressed(ver, now_unix)
        {
            self.schedule_next_poll();
            return;
        }
        let Some(ref ident) = self.ident else {
            self.mode = Mode::Manual;
            self.mode_reason = Some(ReasonCode::Unsupported);
            self.state = UpdateState::Available;
            self.subject = Some(ver);
            self.code = Some(ReasonCode::Unsupported);
            self.schedule_next_poll();
            return;
        };
        let install_dir_fd = match open_dir_nofollow(&ident.install_dir, false) {
            Ok(fd) => fd,
            Err(_) => {
                self.set_failed(Some(ver), ReasonCode::Io);
                self.schedule_backoff();
                return;
            }
        };
        if let Err(code) = check_disk_space(&install_dir_fd, &self.config_dir, signed.manifest.size)
        {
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
        // Clean up any partial from a different digest so only one candidate is retained.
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
        let Some(ref ident) = self.ident else {
            self.set_failed(Some(ver), ReasonCode::Unsupported);
            return;
        };
        let staging = match StagingDir::open_in(&ident.install_dir) {
            Ok(s) => s,
            Err(_) => {
                self.set_failed(Some(ver), ReasonCode::Io);
                return;
            }
        };
        let staged_name = match dl.finalize_and_verify(&staging) {
            Ok(name) => name,
            Err(code) => {
                self.active_offer = None;
                self.set_failed(Some(ver), code);
                self.schedule_backoff();
                return;
            }
        };

        // Charge attempt + provisional 24 h cooldown durably BEFORE running self-test/swap!
        if self.charged_in_memory != Some(ver)
            && let Some(ref mut st) = self.durable
        {
            if let Err(code) = st.charge_attempt(ver, self.version, unix_now_secs()) {
                staging.discard(&signed.manifest.sha256);
                self.active_offer = None;
                self.set_failed(Some(ver), code);
                self.schedule_next_poll();
                return;
            }
            if save_state(&self.config_dir, st).is_err() {
                staging.discard(&signed.manifest.sha256);
                self.active_offer = None;
                self.set_failed(Some(ver), ReasonCode::Io);
                self.schedule_backoff();
                return;
            }
            self.charged_in_memory = Some(ver);
        }

        let ident_clone = ident.clone();
        let keys_clone = self.keys.clone();
        let signed_clone = signed.clone();
        let current_version = self.version;
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("update-verify".into())
            .spawn(move || {
                let res = verify_and_prepare_staged(
                    &ident_clone,
                    &keys_clone,
                    signed_clone,
                    staged_name,
                    current_version,
                    SELF_TEST_TIMEOUT,
                );
                let _ = tx.send(res);
            });
        self.worker = Some(WorkerJob::Running { signed, rx });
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
        let ver = match self.worker.take() {
            Some(WorkerJob::Running { signed, .. }) => signed.manifest.version,
            _ => return,
        };
        match res {
            Ok(prepared) => {
                self.state = UpdateState::Staged;
                self.subject = Some(ver);
                self.code = None;
                self.worker = Some(WorkerJob::Ready(prepared));
            }
            Err(code) => {
                self.active_offer = None;
                self.charged_in_memory = None;
                self.set_failed(Some(ver), code);
                self.schedule_next_poll();
            }
        }
    }

    fn try_staged_commit(&mut self, session: &mut Session<'_>) -> Result<TickAction> {
        let Some(WorkerJob::Ready(prepared)) = self.worker.take() else {
            return Ok(TickAction::Continue);
        };
        let ver = prepared.signed.manifest.version;
        let Some(check) = self.build_check() else {
            self.discard_prepared(&prepared);
            return Ok(TickAction::Continue);
        };

        // Require a fresh staged check authorizing the IDENTICAL signed release.
        let outcome = match session.exchange_control(&ControlRequest::Check(check)) {
            Ok(o) => o,
            Err(err) => {
                self.discard_prepared(&prepared);
                return Err(err);
            }
        };
        match outcome {
            ControlOutcome::Removed => {
                self.discard_prepared(&prepared);
                Ok(TickAction::Removed)
            }
            ControlOutcome::Response(ControlResponse::Offer(fresh)) if fresh == prepared.signed => {
                let Some(ref ident) = self.ident else {
                    self.discard_prepared(&prepared);
                    return Ok(TickAction::Continue);
                };
                let Some(ref mut st) = self.durable else {
                    self.discard_prepared(&prepared);
                    return Ok(TickAction::Continue);
                };
                match commit_swap(
                    ident,
                    &self.config_dir,
                    st,
                    &prepared,
                    self.version,
                    unix_now_secs(),
                    self.probation_secs,
                ) {
                    Ok(()) => {
                        eprintln!("Swapped binary to {ver}; restarting into probation");
                        Ok(TickAction::ExecRestart {
                            install_path: self.exe_path.clone(),
                            args: self.orig_args.clone(),
                            fallback_state: Box::new((
                                ident.install_dir.clone(),
                                ident.exe_name.clone(),
                                ver,
                            )),
                        })
                    }
                    Err(code) => {
                        self.discard_prepared(&prepared);
                        self.set_failed(Some(ver), code);
                        self.schedule_next_poll();
                        Ok(TickAction::Continue)
                    }
                }
            }
            ControlOutcome::Response(ControlResponse::None)
            | ControlOutcome::Response(ControlResponse::Offer(_)) => {
                // Withdrawn, held, or superseded during self-test -> abort swap safely.
                self.discard_prepared(&prepared);
                self.active_offer = None;
                self.charged_in_memory = None;
                self.state = UpdateState::Idle;
                self.subject = None;
                self.code = self.mode_reason;
                self.schedule_next_poll();
                Ok(TickAction::Continue)
            }
            ControlOutcome::Response(ControlResponse::Busy)
            | ControlOutcome::Unsupported
            | ControlOutcome::Response(_) => {
                self.discard_prepared(&prepared);
                self.schedule_backoff();
                Ok(TickAction::Continue)
            }
        }
    }

    /// Invoked only if `CommandExt::exec` returns an error right after swap.
    pub fn handle_exec_failure(&mut self, install_dir: &Path, exe_name: &str, to_ver: Version) {
        if let Some(ref mut st) = self.durable {
            let _ = restore_verified_backup(
                install_dir,
                exe_name,
                &self.config_dir,
                st,
                to_ver,
                ReasonCode::Exec,
                unix_now_secs(),
            );
        }
        self.set_failed(Some(to_ver), ReasonCode::Exec);
        self.schedule_next_poll();
    }

    fn discard_prepared(&self, prepared: &PreparedCandidate) {
        if let Some(ref ident) = self.ident {
            if let Ok(dir_fd) = open_dir_nofollow(&ident.install_dir, false) {
                cleanup_backup_tmp(&dir_fd, &prepared.backup_tmp_name);
            }
            if let Ok(staging) = StagingDir::open_in(&ident.install_dir) {
                staging.discard(&prepared.signed.manifest.sha256);
            }
        }
    }

    fn cancel_transfer(&mut self, discard_partial: bool) {
        self.download = None;
        if let Some(WorkerJob::Ready(prepared)) = self.worker.take() {
            self.discard_prepared(&prepared);
        } else {
            self.worker = None;
        }
        if discard_partial
            && let Some(ref offer) = self.active_offer
            && let Some(ref ident) = self.ident
            && let Ok(staging) = StagingDir::open_in(&ident.install_dir)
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
        if let Some(ref mut st) = self.durable {
            st.last = Some(LastResult {
                version: subject.map(|v| v.to_string()),
                state: UpdateState::Failed.as_str().to_owned(),
                code: Some(code.as_str().to_owned()),
                at: unix_now_secs(),
            });
            let _ = save_state(&self.config_dir, st);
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
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use ed25519_dalek::SigningKey;
    use penatia_wire as wire;
    use penatia_wire::release::{CHUNK_SIZE, Manifest};
    use sha2::{Digest, Sha256};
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

    fn setup_home() -> (TempDir, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().to_path_buf();
        let bin_dir = home.join(".local/bin");
        let cfg_dir = home.join(".config/penatia-agent");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&cfg_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let exe = bin_dir.join("penatia-agent");
        fs::write(&exe, make_valid_elf(128)).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        (tmp, home, exe)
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
    fn manual_paths_and_local_modes_never_install() {
        let (_tmp, home, exe) = setup_home();
        let cfg_dir = open_dir_nofollow(&home.join(".config/penatia-agent"), false).unwrap();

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

        // Symlink launcher falls back to manual.
        let link = home.join(".local/bin/sym-agent");
        symlink(&exe, &link).unwrap();
        assert!(inspect_install(&link).is_err());

        // Group-writable binary falls back to manual.
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(inspect_install(&exe).is_err());
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();

        // PENATIA_UPDATE=off stays off even when install path is unwritable.
        let (mode, _, _) = resolve_effective_mode(&home, &link, &cfg_dir, Some("off"));
        assert_eq!(mode, Mode::Off);

        // Invalid PENATIA_UPDATE -> manual with config code.
        let (mode, reason, _) = resolve_effective_mode(&home, &exe, &cfg_dir, Some("bogus"));
        assert_eq!(mode, Mode::Manual);
        assert_eq!(reason, Some(ReasonCode::Config));

        // Read-only --update-status writes nothing.
        assert!(print_update_status(&home, &exe).is_ok());
        assert!(
            !home
                .join(".config/penatia-agent/update-state.json")
                .exists()
        );
    }

    #[test]
    fn lock_precedes_state_recovery() {
        let (_tmp, home, _exe) = setup_home();
        let lock_path = home.join(".config/penatia-agent/lock");
        let lock1 = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&lock_path)
            .unwrap();
        lock1.try_lock().unwrap();
        let lock2 = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&lock_path)
            .unwrap();
        assert!(
            lock2.try_lock().is_err(),
            "second updater must be blocked by lock"
        );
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
                "reject_same_or_lower_version",
                {
                    let m = Manifest::new(agent_version(), target, payload.len() as u32, digest)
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
                // seq 1: initial agent metadata -> "."
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
                // seq 2: au1 check -> reply_str
                let req = read_line(r);
                assert!(req.contains("au1 check"), "{name}: {req}");
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, &reply_str)).unwrap();
                // seq 3: updated failed metadata -> "."
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 3, ".")).unwrap();
            });
            let mut updater = Updater::boot_with_options(
                &home,
                &exe,
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            )
            .unwrap();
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
            let _ = read_line(r); // au1 check -> legacy gateway replies "."
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, ".")).unwrap();
            let _ = read_line(r); // host report still works!
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 3, ".")).unwrap();
        });
        let mut updater = Updater::boot_with_options(
            &home,
            &exe,
            vec![],
            keys,
            None,
            Duration::from_secs(300),
            600,
        )
        .unwrap();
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

        // 1. reject_flipped_binary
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
                let _ = read_line(r); // failed metadata
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            });
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            )
            .unwrap();
            let mut s = gw.connect().unwrap();
            s.hello().unwrap();
            u.tick(&mut s, Instant::now()).unwrap();
            server.join().unwrap();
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
                let _ = read_line(r); // get offset 0 -> send wrong offset 10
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
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            )
            .unwrap();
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
                let _ = read_line(r); // get -> gone
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 4, "au1 gone")).unwrap();
                let _ = read_line(r);
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 5, ".")).unwrap();
            });
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            )
            .unwrap();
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
                let _ = read_line(r); // get -> leave
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 4, "leave")).unwrap();
            });
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            )
            .unwrap();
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
                // Drop socket before second chunk!
            });
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                vec![],
                keys.clone(),
                None,
                Duration::from_secs(300),
                600,
            )
            .unwrap();
            let mut s1 = gw1.connect().unwrap();
            s1.hello().unwrap();
            assert!(u.tick(&mut s1, Instant::now()).is_err());
            srv1.join().unwrap();

            // Reconnect: updater sends check, receives same offer, resumes at offset 690!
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
            let mut s2 = gw2.connect().unwrap();
            s2.hello().unwrap();
            u.tick(&mut s2, Instant::now()).unwrap();
            srv2.join().unwrap();
            assert!(resumed_at_690.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn self_test_mismatch_or_hang_never_swaps() {
        let tmp = TempDir::new().unwrap();
        let bad = tmp.path().join("bad-bin");
        fs::write(&bad, "#!/bin/sh\necho wrong-version\n").unwrap();
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            install::run_self_test(
                &bad,
                Version(9, 0, 0),
                Target::LinuxX86_64,
                Duration::from_secs(2)
            ),
            Err(ReasonCode::Selftest)
        );

        let hang = tmp.path().join("hang-bin");
        fs::write(&hang, "#!/bin/sh\nsleep 30\n").unwrap();
        fs::set_permissions(&hang, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            install::run_self_test(
                &hang,
                Version(9, 0, 0),
                Target::LinuxX86_64,
                Duration::from_millis(150)
            ),
            Err(ReasonCode::Timeout)
        );
    }

    #[test]
    fn hold_during_self_test_cancels_swap() {
        let (_tmp, home, exe) = setup_home();
        let before = sha256_file(&exe).unwrap().0;
        let signing = SigningKey::from_bytes(&[6u8; 32]);
        let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
        let target = Target::current().unwrap();
        let payload = make_valid_elf(128);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let m = Manifest::new(Version(9, 0, 2), target, payload.len() as u32, digest).unwrap();
        let signed = SignedRelease::sign(&signing, m);

        // Pretend worker finished and returned PreparedCandidate, then gateway replies `au1 none` (held!).
        let staging = StagingDir::open_in(exe.parent().unwrap()).unwrap();
        let staged_name = StagingDir::partial_name(&digest);
        fs::write(staging.path().join(&staged_name), &payload).unwrap();
        let dir_fd = open_dir_nofollow(exe.parent().unwrap(), false).unwrap();
        let (tmp_name, backup_meta) =
            install::prepare_backup_tmp(&dir_fd, "penatia-agent", agent_version(), true).unwrap();

        let (gw, server) = scripted_session(move |r, k, nonces| {
            let _ = read_line(r); // initial metadata
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
            let req = read_line(r); // staged check -> au1 none (held!)
            assert!(req.contains("au1 check"), "{req}");
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, "au1 none")).unwrap();
        });

        let mut u = Updater::boot_with_options(
            &home,
            &exe,
            vec![],
            keys,
            None,
            Duration::from_secs(300),
            600,
        )
        .unwrap();
        u.state = UpdateState::Staged;
        u.subject = Some(Version(9, 0, 2));
        u.worker = Some(WorkerJob::Ready(PreparedCandidate {
            signed,
            staged_name,
            backup_tmp_name: tmp_name.clone(),
            backup_meta,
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
        assert_eq!(u.state, UpdateState::Idle);
    }

    #[test]
    fn suppress_failed_version_after_restart() {
        let (_tmp, home, exe) = setup_home();
        let cfg_dir = open_dir_nofollow(&home.join(".config/penatia-agent"), false).unwrap();
        let mut st = UpdateStateFile::empty(exe.to_string_lossy().into_owned(), None);
        st.charge_attempt(Version(9, 0, 3), agent_version(), unix_now_secs())
            .unwrap();
        save_state(&cfg_dir, &st).unwrap();

        // Reload across simulated restart -> 9.0.3 remains suppressed!
        let u = Updater::boot_with_options(
            &home,
            &exe,
            vec![],
            ReleaseKeys::empty(),
            None,
            Duration::from_secs(300),
            600,
        )
        .unwrap();
        assert!(
            u.durable
                .as_ref()
                .unwrap()
                .is_suppressed(Version(9, 0, 3), unix_now_secs())
        );
        // A higher version is NOT suppressed.
        assert!(
            !u.durable
                .as_ref()
                .unwrap()
                .is_suppressed(Version(9, 0, 4), unix_now_secs())
        );
    }

    #[test]
    fn slow_download_keeps_host_and_conol_alive() {
        let (_tmp, home, exe) = setup_home();
        let signing = SigningKey::from_bytes(&[11u8; 32]);
        let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
        let target = Target::current().unwrap();
        // 5 chunks, each delayed 150 ms; give tick a cycle_start already 3.8 s ago
        // so chunk loop stops at the 4 s cutoff and lets the next host + Conol report run!
        let payload = make_valid_elf(CHUNK_SIZE * 5);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let m = Manifest::new(Version(9, 0, 5), target, payload.len() as u32, digest).unwrap();
        let signed = SignedRelease::sign(&signing, m);
        let offer_s = ControlResponse::Offer(signed).encode().unwrap();
        let p_clone = payload.clone();

        let (gw, server) = scripted_session(move |r, k, nonces| {
            let mut seq = 1u32;
            let _ = read_line(r); // initial metadata
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            seq += 1;
            let _ = read_line(r); // au1 check -> offer
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, &offer_s)).unwrap();
            seq += 1;
            let _ = read_line(r); // downloading metadata
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            seq += 1;
            // Serve chunks with a small delay until host report arrives!
            let mut saw_host_during_download = false;
            let mut saw_conol_during_download = false;
            let mut off = 0usize;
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
            assert!(saw_host_during_download && saw_conol_during_download);
        });

        let mut u = Updater::boot_with_options(
            &home,
            &exe,
            vec![],
            keys,
            None,
            Duration::from_secs(300),
            600,
        )
        .unwrap();
        let mut s = gw.connect().unwrap();
        s.hello().unwrap();
        // Cycle already 3.75 s elapsed -> cutoff stops chunking after ~2 chunks so report runs!
        let fake_start = Instant::now() - Duration::from_millis(3750);
        u.tick(&mut s, fake_start).unwrap();
        assert!(
            u.download.is_some(),
            "download should pause mid-transfer at 4s cutoff"
        );
        // Next host + Conol report succeeds while download is in progress!
        let conol = r#"{"conol":{"v":1,"e":[["prod","offline"],null,null]}}"#;
        assert_eq!(
            s.report(r#"{"cpu":1}"#, Some(conol)).unwrap(),
            Reply::Accepted
        );
        server.join().unwrap();
    }
}
