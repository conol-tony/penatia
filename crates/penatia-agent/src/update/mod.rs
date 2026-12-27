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
    InstallIdentity, PreparedCandidate, ProbationGate, RealOps, ReconcileTmpOutcome, RemovalClaim,
    SELF_TEST_TIMEOUT, VerifiedStaged, WatchdogHandoff, check_disk_space,
    cleanup_backup_tmp_fast_o1, cleanup_recorded_backup_tmp, cleanup_verified_backup_tmp,
    commit_swap, exec_installed, generate_backup_tmp_name, inspect_install_readonly,
    inspect_recorded_backup_tmp, prepare_verified_staged, probe_install_writable,
    reconcile_interrupted_backup_before_eligibility, remaining_probation, restore_verified_backup,
    unix_now_secs, verify_completed_staged,
};
#[cfg(not(feature = "test-fixtures"))]
use state::DEFAULT_PROBATION_SECS;
use state::{
    BackupTempRecord, BootOutcome, CommitOutcome, ImageIdentity, LastResult, LocalModeSetting,
    ModeSource, PendingPhase, StateLoad, UpdateStateFile, check_install_path_policy, load_config,
    load_state, open_dir_nofollow_checked, run_boot_recovery, run_confirm_probation, save_state,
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
        let current_ver_str = version.to_string();
        let active_bad: Vec<String> = st
            .bad
            .iter()
            .filter(|b| {
                applied_ver != Some(b.version.as_str())
                    && !(b.version == current_ver_str && b.until == 0)
            })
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
    let backup_sha = backup.sha256.clone();
    let backup_size = u64::from(backup.size);

    let abandoned_ver = match st.pending.as_ref() {
        Some(p) if p.phase == PendingPhase::Install => {
            let expected_live = p.sha256.clone();
            let abandoned = p.to.parse::<Version>().unwrap_or(current);
            restore_verified_backup(
                install_dir,
                exe_name,
                &cfg_dir,
                &mut st,
                &expected_live,
                abandoned,
                ReasonCode::Config,
            )
            .map_err(|code| anyhow::anyhow!("verified rollback failed ({code})"))?;
            abandoned
        }
        Some(p) if p.phase == PendingPhase::Restore => {
            // Check whether the interrupted restore already swapped the backup
            // into live (needs journal finalization via shared finalizer, NEVER
            // unlinking an unrelated `.prev`, R3-2) or still has the abandoned
            // binary live (needs verified swap + finalization).
            let mut ops = RealOps::open(install_dir, exe_name, &cfg_dir, false)
                .map_err(|code| anyhow::anyhow!("verified rollback failed ({code})"))?;
            let live = state::UpdateOps::read_live_image(&ops)
                .map_err(|code| anyhow::anyhow!("verified rollback failed ({code})"))?;
            let abandoned =
                p.to.parse::<Version>()
                    .context("restore journal has invalid abandoned version")?;
            if live.sha256 == backup_sha && live.size == backup_size {
                let reason = p
                    .reason
                    .as_deref()
                    .and_then(|s| s.parse::<ReasonCode>().ok())
                    .unwrap_or(ReasonCode::Config);
                state::run_finalize_completed_restore(
                    &mut ops, &mut st, backup_sha, abandoned, reason,
                )
                .map_err(|code| anyhow::anyhow!("verified rollback failed ({code})"))?;
            } else {
                let expected_live = p.abandoned_sha256.clone().context(
                    "restore journal is missing abandoned image digest; use manual rescue runbook",
                )?;
                restore_verified_backup(
                    install_dir,
                    exe_name,
                    &cfg_dir,
                    &mut st,
                    &expected_live,
                    abandoned,
                    ReasonCode::Config,
                )
                .map_err(|code| anyhow::anyhow!("verified rollback failed ({code})"))?;
            }
            abandoned
        }
        None => {
            let expected_live = st
                .live_sha256
                .clone()
                .context("update state is missing live image digest; use manual rescue runbook")?;
            restore_verified_backup(
                install_dir,
                exe_name,
                &cfg_dir,
                &mut st,
                &expected_live,
                current,
                ReasonCode::Config,
            )
            .map_err(|code| anyhow::anyhow!("verified rollback failed ({code})"))?;
            current
        }
        _ => bail!("invalid pending state; use manual rescue runbook"),
    };
    println!(
        "Rolled back from {abandoned_ver} to {backup_ver}. Set fleet policy to hold before restarting."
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
    /// Phase 0 (only when `st.backup_tmp` remained unresolved from an earlier
    /// failed cleanup): inspect and verify the leftover off-thread BEFORE
    /// starting any download or preparation so the report thread NEVER hashes
    /// the live binary or temporary file (R6-1, Fable R6 follow-up A).
    ReconcilingBackupTmp {
        signed: SignedRelease,
        record: BackupTempRecord,
        cancel: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        rx: mpsc::Receiver<ReconcileTmpOutcome>,
    },
    /// Phase 1: signature + SHA-256 + binary format verification (BEFORE
    /// charging any lifetime install attempt, R2-3).
    Verifying {
        signed: SignedRelease,
        cancel: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        rx: mpsc::Receiver<Result<VerifiedStaged, ReasonCode>>,
    },
    /// Phase 2: chmod + `--self-test` + verified temp backup (AFTER charging
    /// attempt durably, carrying the original verified fd, R2-4).
    Preparing {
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

/// Production probation watchdog timeout callback (R3-1, R4-1).
/// Routes EVERY terminal outcome — BOTH successful verified restore (`do_exec`)
/// AND failed recovery (`do_exit(1)`) — through `WatchdogHandoff::finalize_before_terminal`
/// so an in-flight authenticated removal holding `handoff_lock` always finishes
/// deleting and syncing `gateway.json` before the process exits or execs.
#[allow(clippy::too_many_arguments)]
fn run_watchdog_timeout<E, X>(
    handoff: WatchdogHandoff,
    wd_cfg_path: &Path,
    wd_install_dir: &Path,
    wd_exe_name: &str,
    wd_exe_str: &str,
    wd_expected_live: &str,
    tv: Version,
    do_exec: E,
    do_exit: X,
) where
    E: FnOnce(),
    X: FnOnce(i32),
{
    eprintln!("Update probation deadline elapsed for {tv}; restoring previous version");
    let cfg_fd = open_dir_nofollow_checked(wd_cfg_path, false, true);
    let restored = match &cfg_fd {
        Ok(fd) => match load_state(fd, wd_exe_str) {
            StateLoad::Loaded(mut s) => restore_verified_backup(
                wd_install_dir,
                wd_exe_name,
                fd,
                &mut s,
                wd_expected_live,
                tv,
                ReasonCode::Probation,
            )
            .is_ok(),
            _ => false,
        },
        Err(_) => false,
    };
    let _ = handoff.finalize_before_terminal(
        || {
            if let Ok(ref fd) = cfg_fd {
                match rfs::unlinkat(fd, "gateway.json", AtFlags::empty()) {
                    Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                    Err(err) => return Err(std::io::Error::from(err)),
                }
                fd.sync_all()
            } else {
                let gw_path = wd_cfg_path.join("gateway.json");
                match std::fs::remove_file(&gw_path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                File::open(wd_cfg_path)?.sync_all()
            }
        },
        |cred_res| match cred_res {
            Ok(()) => {
                if restored {
                    do_exec();
                }
                do_exit(1);
            }
            Err(err) => {
                eprintln!("Watchdog refused exec after credential removal/sync failure: {err}");
                do_exit(1);
            }
        },
    );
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
    probation_live_image: Option<ImageIdentity>,
    /// Active in-memory transfer (cleared on gone/cancel/offer change).
    active_offer: Option<SignedRelease>,
    download: Option<DownloadJob>,
    /// Allows at most ONE immediate reconnect check to resume an active partial
    /// at a given byte offset (prevents infinite reconnect loops on broken links).
    resume_check_pending: bool,
    last_resume_offset: Option<u32>,
    /// Suppresses status-transition checks while backing off after a control
    /// exchange error (Fable R2-1).
    check_error_until: Option<Instant>,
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
    /// install paths (falls back to `manual` or `off` so monitoring continues).
    /// Returns `Err` ONLY when an uncounted probation candidate fails both
    /// boot-count persistence AND verified rollback (R2-1).
    pub fn boot(
        home: &Path,
        exe_path: &Path,
        argv0: Option<&Path>,
        orig_args: Vec<String>,
        keys: ReleaseKeys,
        lock_trusted: bool,
    ) -> Result<Self> {
        Self::boot_with_options(
            home,
            exe_path,
            argv0,
            orig_args,
            keys,
            std::env::var("PENATIA_UPDATE").ok(),
            default_poll_interval(),
            default_probation_secs(),
            lock_trusted,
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
        lock_trusted: bool,
    ) -> Result<Self> {
        let cfg_path = home.join(".config/penatia-agent");
        let version = agent_version();
        let target = Target::current();
        let exe_str = exe_path.to_string_lossy().into_owned();
        let init_backoff = poll_interval.as_secs().clamp(1, INITIAL_BACKOFF_SECS);

        let fallback_manual = |reason_msg: Option<String>| {
            if let Some(msg) = reason_msg {
                eprintln!("{msg}");
            }
            let (mode, reason) = match env_override.as_deref().and_then(LocalModeSetting::parse) {
                Some(LocalModeSetting::Off) => (Mode::Off, None),
                _ => (Mode::Manual, Some(ReasonCode::Config)),
            };
            Ok(Self {
                version,
                target,
                keys: keys.clone(),
                exe_path: exe_path.to_path_buf(),
                orig_args: orig_args.clone(),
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
                probation_live_image: None,
                active_offer: None,
                download: None,
                resume_check_pending: false,
                last_resume_offset: None,
                check_error_until: None,
                worker: None,
                next_job_id: 1,
                charged_job: None,
            })
        };

        // Never run recovery, cleanup, or auto-installs under an untrusted fallback lock (R2-5).
        if !lock_trusted {
            return fallback_manual(Some(format!(
                "Agent updates disabled (untrusted fallback lock for {})",
                cfg_path.display()
            )));
        }

        // Non-fatal config-dir check: if `~/.config` or `~/.config/penatia-agent`
        // is symlinked or unsafe, fall back to `manual` (or `off`) and keep monitoring!
        let config_dir = match open_dir_nofollow_checked(&cfg_path, true, true) {
            Ok(dir) => dir,
            Err(err) => {
                return fallback_manual(Some(format!(
                    "Agent updates disabled (unsafe or symlinked config path {}): {err}",
                    cfg_path.display()
                )));
            }
        };

        // Reconcile any explicitly recorded `backup_tmp` or provably redundant
        // `.prev` left by an interrupted commit BEFORE single-link eligibility
        // (R2-6, R3-2, R4-2), ONLY when THIS path passes install-path policy
        // AND a loaded journal matches THIS install path! Never scans for
        // untracked filenames and never removes unrelated files.
        if let (Some(install_dir), Some(exe_name)) = (
            exe_path.parent(),
            exe_path.file_name().and_then(|s| s.to_str()),
        ) && check_install_path_policy(home, exe_path, true).is_ok()
            && let StateLoad::Loaded(mut st) = load_state(&config_dir, &exe_str)
        {
            let _ = reconcile_interrupted_backup_before_eligibility(
                install_dir,
                exe_name,
                &config_dir,
                &mut st,
                version,
            );
        }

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
        let mut probation_live_image = None;
        let mut state = UpdateState::Idle;
        let mut subject = None;
        let mut code = mode_reason;

        if mode == Mode::Manual
            && mode_reason == Some(ReasonCode::Unsupported)
            && let Some(ref st) = durable
            && let Some(ref bt) = st.backup_tmp
            && let Some(install_dir) = exe_path.parent()
        {
            eprintln!(
                "Agent updates in manual mode (unsupported): unresolved temporary backup {}",
                install_dir.join(&bt.name).display()
            );
        }

        // Clean up stale staged partials (> 7 days) inside `.penatia-agent-update`
        // ONLY for an eligible managed install (R2-5, R4-2). Never scans the
        // executable directory for arbitrary `.prev.tmp-*` names!
        if let Some(ref id) = ident
            && let Ok(staging) = StagingDir::open_existing_in(&id.install_dir)
        {
            staging.gc(None, SystemTime::now());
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
                        live_image,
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
                        let wd_expected_live = st
                            .pending
                            .as_ref()
                            .map(|p| p.sha256.clone())
                            .unwrap_or_else(|| live_image.sha256.clone());
                        match ProbationGate::start(rem, move |handoff| {
                            run_watchdog_timeout(
                                handoff,
                                &wd_cfg_path,
                                &wd_install_dir,
                                &wd_exe_name,
                                &wd_exe_str,
                                &wd_expected_live,
                                tv,
                                || {
                                    let err = exec_installed(&wd_exe_path, &wd_args);
                                    eprintln!("Watchdog rollback exec failed: {err}");
                                },
                                |exit_code| std::process::exit(exit_code),
                            );
                        }) {
                            Ok(gate) => {
                                probation_gate = Some(gate);
                                probation_live_image = Some(live_image);
                                state = UpdateState::Probation;
                                subject = Some(tv);
                                code = None;
                            }
                            Err(err) => {
                                eprintln!(
                                    "Could not start probation watchdog thread ({err}); restoring previous version"
                                );
                                let expected_live = st
                                    .pending
                                    .as_ref()
                                    .map(|p| p.sha256.clone())
                                    .unwrap_or_else(|| live_image.sha256.clone());
                                if restore_verified_backup(
                                    install_dir,
                                    exe_name,
                                    &config_dir,
                                    st,
                                    &expected_live,
                                    tv,
                                    ReasonCode::Io,
                                )
                                .is_ok()
                                {
                                    let e = exec_installed(exe_path, &orig_args);
                                    bail!("Rollback exec failed: {e}");
                                }
                                bail!(
                                    "Could not start probation watchdog and verified rollback failed; refusing unguarded probation boot"
                                );
                            }
                        }
                    }
                    BootOutcome::UncountedProbationFailed {
                        version: tv,
                        live_sha256,
                        code: c,
                    } => {
                        eprintln!(
                            "Could not persist probation boot count for {tv} ({c}); attempting verified rollback"
                        );
                        if restore_verified_backup(
                            install_dir,
                            exe_name,
                            &config_dir,
                            st,
                            &live_sha256,
                            tv,
                            c,
                        )
                        .is_ok()
                        {
                            let err = exec_installed(exe_path, &orig_args);
                            bail!("Uncounted probation rollback exec failed: {err}");
                        }
                        bail!(
                            "Could not persist probation boot count ({c}) and verified rollback failed; refusing uncounted probation boot"
                        );
                    }
                    BootOutcome::RestoredExec { abandoned, reason } => {
                        eprintln!(
                            "Restored previous version after {abandoned} ({reason}); restarting"
                        );
                        let err = exec_installed(exe_path, &orig_args);
                        bail!("Rollback exec failed: {err}");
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

        Ok(Self {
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
            probation_live_image,
            active_offer: None,
            download: None,
            resume_check_pending: false,
            last_resume_offset: None,
            check_error_until: None,
            worker: None,
            next_job_id: 1,
            charged_job: None,
        })
    }

    pub fn in_probation(&self) -> bool {
        self.state == UpdateState::Probation && self.probation_gate.is_some()
    }

    /// Called on every newly authenticated P1 session. Preserves backoff and
    /// `next_check_at` across reconnects (never resetting exponential backoff!),
    /// while allowing at most ONE immediate check per byte offset if a partial
    /// download was interrupted mid-transfer so it can resume cleanly.
    pub fn on_new_session(&mut self) {
        self.unsupported_session = false;
        self.last_metadata_sent = None;
        if let Some(dl) = self.download.take() {
            let off = dl.offset();
            if self.last_resume_offset != Some(off) {
                self.last_resume_offset = Some(off);
                self.resume_check_pending = true;
            }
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
                    self.check_error_until = None;
                    self.note_check_reported();
                }
                Err(err) => {
                    self.skip_pre_report_probation = true;
                    self.schedule_error_backoff();
                    return Err(err);
                }
            }
        }
        Ok(Reply::Accepted)
    }

    /// Confirm probation after authenticated ready + first accepted regular
    /// host report cycle. Uses provisional `begin_confirm()` so the watchdog
    /// stays ALIVE if journal persistence fails (R2-1), and O(1) live identity
    /// checking so confirmation never rehashes on the report thread (R2-8).
    pub fn confirm_probation_if_pending(&mut self) {
        let Some(gate) = self.probation_gate.as_ref() else {
            return;
        };
        if !gate.begin_confirm() {
            return;
        }
        let persisted = if let (Some(cfg_fd), Some(st), Some(live_image)) = (
            self.config_dir.as_ref(),
            self.durable.as_mut(),
            self.probation_live_image.as_ref(),
        ) {
            let install_dir = self.exe_path.parent().unwrap_or_else(|| Path::new("/"));
            let exe_name = self
                .exe_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("penatia-agent");
            match RealOps::open(install_dir, exe_name, cfg_fd, false) {
                Ok(mut ops) => run_confirm_probation(&mut ops, st, live_image, self.version),
                Err(c) => Err(c),
            }
        } else {
            Err(ReasonCode::Io)
        };
        if let Err(code) = persisted {
            eprintln!("Probation confirmation journal write failed ({code}); watchdog stays armed");
            gate.abort_confirm();
            return;
        }
        gate.finish_confirm();
        self.probation_gate = None;
        self.probation_live_image = None;
        self.state = UpdateState::Applied;
        self.subject = Some(self.version);
        self.code = None;
        self.backoff_secs = self.poll_interval.as_secs().clamp(1, INITIAL_BACKOFF_SECS);
        self.next_check_at = Instant::now();
        eprintln!("Update confirmed: running penatia-agent {}", self.version);
    }

    /// Honor authenticated removal (`removed` / `leave`) durably and atomically:
    /// 1. Serialize with `probation_gate` FIRST so watchdog cannot race removal (R2-11).
    /// 2. Cancel AND join any active background worker (reaping `--self-test`).
    /// 3. Unlink `gateway.json` and sync the config directory (propagating ALL errors!).
    /// 4. Clean up verified updater temporaries (`stage-<64-hex>.part`, `prev.tmp-*`).
    /// 5. If removed during probation, restore verified backup and exec ONLY on success;
    ///    never return `Ok(())` to re-enroll on an unresolved probation binary!
    pub fn on_removed(&mut self, gateway_dir: &Path, gateway_name: &str) -> Result<()> {
        let claim = self
            .probation_gate
            .as_ref()
            .map(ProbationGate::request_removal);

        // Cancel and reap any background worker BEFORE deleting files or re-enrolling!
        self.cancel_transfer_and_join(true);

        // Hold `handoff_lock` for BOTH `Won` and `WatchdogWon` so credential
        // deletion + directory sync is strictly serialized BEFORE the watchdog's
        // `finalize_before_terminal` can replace or exit the process (R3-1, R4-1).
        let handoff_guard = match claim {
            Some(RemovalClaim::Won(ref lock)) | Some(RemovalClaim::WatchdogWon(ref lock)) => {
                Some(lock.lock().unwrap())
            }
            _ => None,
        };

        // Clean ONLY recorded/managed updater temporaries in install dir if known (R4-2).
        if let Some(ref ident) = self.ident {
            if let (Some(cfg_fd), Some(st)) = (self.config_dir.as_ref(), self.durable.as_mut()) {
                let _ = cleanup_recorded_backup_tmp(
                    &ident.install_dir,
                    &ident.exe_name,
                    cfg_fd,
                    st,
                    self.version,
                );
            }
            if let Ok(staging) = StagingDir::open_existing_in(&ident.install_dir) {
                staging.discard_all_managed();
            }
        }

        // Durably remove `gateway.json` and sync its parent directory (NEVER ignore dir open/sync errors!).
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
            let dir_fd = File::open(gateway_dir)
                .context("opening config directory to sync credential removal")?;
            dir_fd
                .sync_all()
                .context("syncing config directory after credential removal")?;
        }

        match claim {
            Some(RemovalClaim::Won(_)) => {
                if let (Some(cfg_fd), Some(st)) = (self.config_dir.as_ref(), self.durable.as_mut())
                    && st.pending.is_some()
                {
                    let install_dir = self.exe_path.parent().unwrap_or_else(|| Path::new("/"));
                    let exe_name = self
                        .exe_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("penatia-agent");
                    let expected_live = st
                        .pending
                        .as_ref()
                        .map(|p| {
                            if p.phase == PendingPhase::Restore {
                                p.abandoned_sha256.clone().unwrap_or_else(|| p.sha256.clone())
                            } else {
                                p.sha256.clone()
                            }
                        })
                        .or_else(|| self.probation_live_image.as_ref().map(|i| i.sha256.clone()))
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Removal during probation missing expected live digest; refusing re-enrollment"
                            )
                        })?;
                    match restore_verified_backup(
                        install_dir,
                        exe_name,
                        cfg_fd,
                        st,
                        &expected_live,
                        self.version,
                        ReasonCode::Probation,
                    ) {
                        Ok(()) => {
                            if let Some(ref gate) = self.probation_gate {
                                gate.finish_removal();
                            }
                            let err = exec_installed(&self.exe_path, &self.orig_args);
                            bail!("Removal rollback exec failed: {err}");
                        }
                        Err(code) => {
                            if let Some(ref gate) = self.probation_gate {
                                gate.finish_removal();
                            }
                            self.mode = Mode::Manual;
                            self.mode_reason = Some(code);
                            self.state = UpdateState::Failed;
                            self.code = Some(code);
                            bail!(
                                "Removal during probation could not restore verified backup ({code}); refusing re-enrollment"
                            );
                        }
                    }
                }
                if let Some(gate) = self.probation_gate.take() {
                    gate.finish_removal();
                }
            }
            Some(RemovalClaim::WatchdogWon(_)) => {
                // Release `handoff_lock` now that `gateway.json` is durably deleted
                // and synced, so watchdog can finish `finalize_before_terminal`, then
                // join watchdog (never returning Ok to re-enroll on unresolved probation!).
                drop(handoff_guard);
                if let Some(gate) = self.probation_gate.take() {
                    gate.join_watchdog();
                }
                bail!(
                    "Probation watchdog triggered during authenticated removal; refusing re-enrollment"
                );
            }
            Some(RemovalClaim::AlreadyConfirmed) | None => {
                self.probation_gate = None;
            }
        }
        Ok(())
    }

    fn note_check_reported(&mut self) {
        self.last_check_reported = Some((self.state, self.subject, self.code, Instant::now()));
    }

    fn needs_status_check(&self) -> bool {
        if self.check_error_until.is_some_and(|t| Instant::now() < t) {
            return false;
        }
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
        //    Each admitted `au1 get` gets its full 5 s per-exchange read timeout (not
        //    clamped to `cycle_deadline`) so a slow gateway reply does not tear down
        //    the session (R2-8).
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
                let outcome =
                    match session.exchange_control(&ControlRequest::Get { sha256, offset }) {
                        Ok(o) => {
                            self.check_error_until = None;
                            o
                        }
                        Err(err) => {
                            // Schedule backoff before returning error (Fable R2-1). Keep
                            // `self.download` ONLY if we haven't already tried a reconnect
                            // resume at this exact offset; otherwise wait for backoff.
                            self.schedule_error_backoff();
                            if self.last_resume_offset == Some(offset) {
                                self.download = None;
                            }
                            return Err(err);
                        }
                    };
                match outcome {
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
                        self.last_resume_offset = None;
                        let dl = self.download.as_mut().unwrap();
                        match dl.append_chunk(resp_off, &bytes) {
                            Ok(true) => {
                                // Complete! Hand off to Phase 1 background worker (verify BEFORE charging attempt, R2-3).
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
        let outcome = match session.exchange_control_until(&ControlRequest::Check(check), deadline)
        {
            Ok(o) => {
                self.check_error_until = None;
                o
            }
            Err(err) => {
                // Schedule backoff BEFORE returning error so reconnect does NOT
                // enter an endless immediate-check loop (Fable R2-1)!
                self.download = None;
                self.schedule_error_backoff();
                return Err(err);
            }
        };
        match outcome {
            ControlOutcome::Removed => Ok(CheckStep::Removed),
            ControlOutcome::Unsupported => {
                if !self.unsupported_session {
                    eprintln!("Gateway does not support au1 agent updates yet");
                }
                self.unsupported_session = true;
                self.download = None;
                self.schedule_next_poll();
                Ok(CheckStep::Continue)
            }
            ControlOutcome::Response(ControlResponse::Busy) => {
                // ALWAYS pause active transfer on Busy (preserving partial bytes on
                // disk!) and back off until a fresh check authorizes resume (R2-7).
                self.download = None;
                self.note_check_reported();
                self.schedule_backoff();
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
                self.download = None;
                self.note_check_reported();
                self.schedule_backoff();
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
        // R6-1 + Fable R6 follow-up A: If a previous `backup_tmp` remained
        // unresolved, reconcile it off-thread BEFORE downloading a single chunk
        // so the report thread NEVER hashes the live binary and an unresolvable
        // leftover never triggers repeated full downloads!
        if let Some(ref st) = self.durable
            && let Some(rec) = st.backup_tmp.clone()
        {
            self.start_background_reconcile_tmp(signed, rec);
            return;
        }
        self.begin_download_or_verify(signed);
    }

    fn start_background_reconcile_tmp(&mut self, signed: SignedRelease, record: BackupTempRecord) {
        let ver = signed.manifest.version;
        let Some(ident) = self.ident.as_ref() else {
            self.set_failed(Some(ver), ReasonCode::Unsupported);
            return;
        };
        let install_dir = ident.install_dir.clone();
        let exe_name = ident.exe_name.clone();
        let expected_live_sha = self.durable.as_ref().and_then(|s| s.live_sha256.clone());
        let current_version = self.version;
        let rec_bg = record.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new()
            .name("update-reconcile".into())
            .spawn(move || {
                #[cfg(test)]
                tests::maybe_pause_reconcile_worker(&rec_bg.name);
                let res = inspect_recorded_backup_tmp(
                    &install_dir,
                    &exe_name,
                    expected_live_sha.as_deref(),
                    &rec_bg,
                    current_version,
                    &cancel_bg,
                );
                let _ = tx.send(res);
            }) {
            Ok(handle) => {
                self.active_offer = Some(signed.clone());
                self.worker = Some(WorkerJob::ReconcilingBackupTmp {
                    signed,
                    record,
                    cancel,
                    handle: Some(handle),
                    rx,
                });
            }
            Err(_) => {
                self.active_offer = None;
                self.set_failed(Some(ver), ReasonCode::Io);
                self.schedule_backoff();
            }
        }
    }

    fn begin_download_or_verify(&mut self, signed: SignedRelease) {
        let ver = signed.manifest.version;
        let Some(ident) = self.ident.as_ref() else {
            self.set_failed(Some(ver), ReasonCode::Unsupported);
            return;
        };
        let staging = match StagingDir::open_in(&ident.install_dir) {
            Ok(s) => s,
            Err(_) => {
                self.active_offer = None;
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
                self.active_offer = None;
                self.set_failed(Some(ver), code);
                self.schedule_backoff();
            }
        }
    }

    /// Phase 1: verify signature, SHA-256, and ELF/Mach-O header off-thread
    /// BEFORE charging any lifetime install attempt (R2-3).
    fn start_background_verify(&mut self, dl: DownloadJob, signed: SignedRelease) {
        let ver = signed.manifest.version;
        let Some(ident) = self.ident.as_ref() else {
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

        let ident_clone = ident.clone();
        let keys_clone = self.keys.clone();
        let signed_clone = signed.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new()
            .name("update-verify".into())
            .spawn(move || {
                let res = verify_completed_staged(
                    &ident_clone,
                    &keys_clone,
                    signed_clone,
                    partial_file,
                    staged_name,
                    &cancel_bg,
                );
                let _ = tx.send(res);
            }) {
            Ok(handle) => {
                self.worker = Some(WorkerJob::Verifying {
                    signed,
                    cancel,
                    handle: Some(handle),
                    rx,
                });
            }
            Err(_) => {
                self.active_offer = None;
                self.set_failed(Some(ver), ReasonCode::Io);
                self.schedule_backoff();
            }
        }
    }

    /// Phase 2: charge attempt durably AFTER verification succeeds, then spawn
    /// self-test + backup preparation carrying the original verified fd (R2-3, R2-4).
    fn start_background_prepare(&mut self, verified: VerifiedStaged) {
        let ver = verified.signed.manifest.version;
        let sha = verified.signed.manifest.sha256;
        let signed = verified.signed.clone();
        let (Some(ident), Some(cfg_fd)) = (self.ident.as_ref(), self.config_dir.as_ref()) else {
            self.active_offer = None;
            self.set_failed(Some(ver), ReasonCode::Unsupported);
            return;
        };

        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1);
        let backup_tmp_name = generate_backup_tmp_name();
        let Ok(live_size_u32) = u32::try_from(ident.image.size) else {
            self.active_offer = None;
            self.set_failed(Some(ver), ReasonCode::Size);
            return;
        };
        // R5-1 + R6-1: NEVER overwrite an unresolved `backup_tmp` record and NEVER
        // hash the live binary on the report thread here! Any leftover must already
        // have been reconciled off-thread in `WorkerJob::ReconcilingBackupTmp`.
        if let Some(ref st) = self.durable
            && let Some(ref bt) = st.backup_tmp
        {
            eprintln!(
                "Refusing to overwrite unresolved temporary backup {} before preparation",
                ident.install_dir.join(&bt.name).display()
            );
            if let Ok(staging) = StagingDir::open_existing_in(&ident.install_dir) {
                staging.discard(&sha);
            }
            self.active_offer = None;
            self.set_failed(Some(ver), ReasonCode::Io);
            self.schedule_backoff();
            return;
        }
        if let Some(ref mut st) = self.durable {
            if let Err(code) = st.charge_attempt(ver, self.version, unix_now_secs()) {
                if let Ok(staging) = StagingDir::open_existing_in(&ident.install_dir) {
                    staging.discard(&sha);
                }
                self.active_offer = None;
                self.set_failed(Some(ver), code);
                self.schedule_next_poll();
                return;
            }
            // Durably record temporary backup ownership BEFORE creating the temp
            // file so recovery NEVER relies on filename-pattern scanning (R4-2).
            st.backup_tmp = Some(BackupTempRecord {
                name: backup_tmp_name.clone(),
                version: self.version.to_string(),
                sha256: ident.image.sha256.clone(),
                size: live_size_u32,
                dev: None,
                ino: None,
            });
            if save_state(cfg_fd, st).is_err() {
                st.backup_tmp = None;
                if let Ok(staging) = StagingDir::open_existing_in(&ident.install_dir) {
                    staging.discard(&sha);
                }
                self.active_offer = None;
                self.set_failed(Some(ver), ReasonCode::Io);
                self.schedule_backoff();
                return;
            }
            self.charged_job = Some((ver, sha, job_id));
        }

        let ident_clone = ident.clone();
        let current_version = self.version;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new()
            .name("update-prepare".into())
            .spawn(move || {
                let res = prepare_verified_staged(
                    &ident_clone,
                    verified,
                    &backup_tmp_name,
                    current_version,
                    SELF_TEST_TIMEOUT,
                    job_id,
                    &cancel_bg,
                );
                let _ = tx.send(res);
            }) {
            Ok(handle) => {
                self.worker = Some(WorkerJob::Preparing {
                    signed,
                    job_id,
                    cancel,
                    handle: Some(handle),
                    rx,
                });
            }
            Err(_) => {
                if let (Some(cfg_fd), Some(st)) = (self.config_dir.as_ref(), self.durable.as_mut())
                {
                    st.backup_tmp = None;
                    let _ = save_state(cfg_fd, st);
                }
                self.charged_job = None;
                self.active_offer = None;
                self.set_failed(Some(ver), ReasonCode::Io);
                self.schedule_backoff();
            }
        }
    }

    fn poll_worker(&mut self) {
        enum Done {
            Reconciled(ReconcileTmpOutcome),
            Verified(Result<VerifiedStaged, ReasonCode>),
            Prepared(Result<PreparedCandidate, ReasonCode>),
        }
        let done = match self.worker.as_ref() {
            Some(WorkerJob::ReconcilingBackupTmp { rx, .. }) => match rx.try_recv() {
                Ok(res) => Some(Done::Reconciled(res)),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Done::Reconciled(
                    ReconcileTmpOutcome::IoError(ReasonCode::Io),
                )),
            },
            Some(WorkerJob::Verifying { rx, .. }) => match rx.try_recv() {
                Ok(res) => Some(Done::Verified(res)),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Done::Verified(Err(ReasonCode::Io))),
            },
            Some(WorkerJob::Preparing { rx, .. }) => match rx.try_recv() {
                Ok(res) => Some(Done::Prepared(res)),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Done::Prepared(Err(ReasonCode::Selftest)))
                }
            },
            _ => None,
        };
        let Some(done) = done else {
            return;
        };
        match done {
            Done::Reconciled(outcome) => {
                let (signed, rec) = match self.worker.take() {
                    Some(WorkerJob::ReconcilingBackupTmp {
                        signed,
                        record,
                        mut handle,
                        ..
                    }) => {
                        if let Some(h) = handle.take() {
                            let _ = h.join();
                        }
                        (signed, record)
                    }
                    _ => return,
                };
                let ver = signed.manifest.version;
                let (Some(ident), Some(cfg_fd), Some(st)) = (
                    self.ident.as_ref(),
                    self.config_dir.as_ref(),
                    self.durable.as_mut(),
                ) else {
                    self.active_offer = None;
                    self.set_failed(Some(ver), ReasonCode::Unsupported);
                    return;
                };
                let rec_matches = st
                    .backup_tmp
                    .as_ref()
                    .is_some_and(|cur| cur.name == rec.name);
                if !rec_matches {
                    self.active_offer = None;
                    self.set_failed(Some(ver), ReasonCode::Io);
                    self.schedule_backoff();
                    return;
                }
                let rec_path = ident.install_dir.join(&rec.name);
                // O(1) finalization ONLY on the report thread (ZERO hashing!):
                let resolved: Result<(), ReasonCode> = match outcome {
                    ReconcileTmpOutcome::AlreadyAbsent => {
                        match open_dir_nofollow_checked(&ident.install_dir, false, false) {
                            Ok(dir_fd) if dir_fd.sync_all().is_ok() => {
                                st.backup_tmp = None;
                                save_state(cfg_fd, st).map_err(|_| ReasonCode::Io)
                            }
                            _ => Err(ReasonCode::Io),
                        }
                    }
                    ReconcileTmpOutcome::Owned { dev, ino } => {
                        match open_dir_nofollow_checked(&ident.install_dir, false, false) {
                            Ok(dir_fd) => {
                                match cleanup_verified_backup_tmp(&dir_fd, &rec.name, dev, ino) {
                                    Ok(true) => {
                                        st.backup_tmp = None;
                                        save_state(cfg_fd, st).map_err(|_| ReasonCode::Io)
                                    }
                                    _ => Err(ReasonCode::Io),
                                }
                            }
                            Err(_) => Err(ReasonCode::Io),
                        }
                    }
                    ReconcileTmpOutcome::Foreign => {
                        eprintln!(
                            "Preserving unverified file {} and clearing stale backup_tmp record",
                            rec_path.display()
                        );
                        st.backup_tmp = None;
                        save_state(cfg_fd, st).map_err(|_| ReasonCode::Io)
                    }
                    ReconcileTmpOutcome::IoError(code) => Err(code),
                };
                match resolved {
                    Ok(()) => {
                        self.begin_download_or_verify(signed);
                    }
                    Err(code) => {
                        eprintln!(
                            "Unresolved temporary backup {} ({code}); deferring update to {ver}",
                            rec_path.display()
                        );
                        self.active_offer = None;
                        self.set_failed(Some(ver), code);
                        self.schedule_backoff();
                    }
                }
            }
            Done::Verified(res) => {
                let ver = match self.worker.take() {
                    Some(WorkerJob::Verifying {
                        signed, mut handle, ..
                    }) => {
                        if let Some(h) = handle.take() {
                            let _ = h.join();
                        }
                        signed.manifest.version
                    }
                    _ => return,
                };
                match res {
                    Ok(verified) => {
                        // Phase 1 passed (signature + SHA-256 + binary format):
                        // NOW charge attempt durably and start Phase 2 (`--self-test` + backup).
                        self.start_background_prepare(verified);
                    }
                    Err(code) => {
                        // Corrupt download / bad signature / bad format: DO NOT charge
                        // a lifetime install attempt (R2-3), just back off exponentially!
                        self.active_offer = None;
                        self.set_failed(Some(ver), code);
                        self.schedule_backoff();
                    }
                }
            }
            Done::Prepared(res) => {
                let (ver, sha, job_id) = match self.worker.take() {
                    Some(WorkerJob::Preparing {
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
                        // Record exact `(dev, ino)` of the verified temporary backup in
                        // the journal before exposing `Ready` (R4-2).
                        if let (Some(cfg_fd), Some(st)) =
                            (self.config_dir.as_ref(), self.durable.as_mut())
                            && let Some(ref mut bt) = st.backup_tmp
                            && bt.name == prepared.backup_tmp_name
                        {
                            bt.dev = Some(prepared.backup_tmp_dev);
                            bt.ino = Some(prepared.backup_tmp_ino);
                            let _ = save_state(cfg_fd, st);
                        }
                        // Candidate passed full SHA-256 + ELF/Mach-O + self-test: real progress!
                        self.backoff_secs =
                            self.poll_interval.as_secs().clamp(1, INITIAL_BACKOFF_SECS);
                        self.state = UpdateState::Staged;
                        self.subject = Some(ver);
                        self.code = None;
                        self.worker = Some(WorkerJob::Ready(prepared));
                    }
                    Err(code) => {
                        self.active_offer = None;
                        self.charged_job = None;
                        // O(1) non-hashing cleanup on the report thread (R5-1, R6-1):
                        // clears `st.backup_tmp` ONLY if confirmed durably absent
                        // (e.g. ENOENT + dir sync or O(1) verified unlink + sync).
                        // Retains `st.backup_tmp` if unlink/sync fails or content
                        // hashing is needed (handled off-thread on retry or boot).
                        if let (Some(ident), Some(st)) =
                            (self.ident.as_ref(), self.durable.as_mut())
                            && let Some(ref rec) = st.backup_tmp
                            && let Ok(dir_fd) =
                                open_dir_nofollow_checked(&ident.install_dir, false, false)
                            && cleanup_backup_tmp_fast_o1(&dir_fd, &ident.image, rec)
                                .unwrap_or(false)
                        {
                            st.backup_tmp = None;
                        }
                        if let Some(ref mut st) = self.durable {
                            st.record_failure_cooldown(ver, unix_now_secs());
                            if let Some(ref cfg_fd) = self.config_dir {
                                let _ = save_state(cfg_fd, st);
                            }
                        }
                        let _ = (sha, job_id);
                        self.set_failed(Some(ver), code);
                        self.schedule_backoff();
                    }
                }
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
            self.active_offer = None;
            self.state = UpdateState::Idle;
            self.subject = None;
            self.code = self.mode_reason;
            return Ok(TickAction::Continue);
        }
        let Some(check) = self.build_check() else {
            self.discard_prepared(&prepared);
            self.charged_job = None;
            self.active_offer = None;
            self.state = UpdateState::Idle;
            self.subject = None;
            self.code = self.mode_reason;
            return Ok(TickAction::Continue);
        };

        // Require a fresh staged check authorizing the IDENTICAL signed release.
        let outcome = match session.exchange_control_until(&ControlRequest::Check(check), deadline)
        {
            Ok(o) => {
                self.check_error_until = None;
                o
            }
            Err(err) => {
                self.discard_prepared(&prepared);
                self.charged_job = None;
                self.active_offer = None;
                self.set_failed(Some(ver), ReasonCode::Io);
                self.schedule_error_backoff();
                return Err(err);
            }
        };
        self.note_check_reported();
        match outcome {
            ControlOutcome::Removed => {
                self.discard_prepared(&prepared);
                self.charged_job = None;
                self.active_offer = None;
                self.state = UpdateState::Idle;
                self.subject = None;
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
                    self.active_offer = None;
                    self.state = UpdateState::Idle;
                    self.subject = None;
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
                // Clear `charged_job` and reset `state` from Staged -> Idle so
                // UI never stays stuck on `Staged` after Busy (R2-7)!
                self.discard_prepared(&prepared);
                self.active_offer = None;
                self.charged_job = None;
                self.state = UpdateState::Idle;
                self.subject = None;
                self.code = self.mode_reason;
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
            expected_new_sha,
            to_ver,
            ReasonCode::Exec,
        )?;
        self.state = UpdateState::RolledBack;
        self.subject = Some(to_ver);
        self.code = Some(ReasonCode::Exec);
        self.schedule_next_poll();
        Ok(())
    }

    fn discard_prepared(&mut self, prepared: &PreparedCandidate) {
        let mut durably_absent = false;
        if let Some(ref ident) = self.ident {
            if let Ok(dir_fd) = open_dir_nofollow_checked(&ident.install_dir, false, false) {
                durably_absent = cleanup_verified_backup_tmp(
                    &dir_fd,
                    &prepared.backup_tmp_name,
                    prepared.backup_tmp_dev,
                    prepared.backup_tmp_ino,
                )
                .unwrap_or(false);
            }
            if let Ok(staging) = StagingDir::open_existing_in(&ident.install_dir) {
                staging.discard(&prepared.signed.manifest.sha256);
            }
        }
        // R5-1: Clear `st.backup_tmp` ONLY when the temporary backup file is
        // durably confirmed absent (unlinked + install dir synced, or ENOENT +
        // synced). Retain the record on any transient I/O error so the next
        // boot or preparation attempt can reconcile it cleanly!
        if durably_absent
            && let (Some(cfg_fd), Some(st)) = (self.config_dir.as_ref(), self.durable.as_mut())
            && st
                .backup_tmp
                .as_ref()
                .is_some_and(|bt| bt.name == prepared.backup_tmp_name)
        {
            st.backup_tmp = None;
            let _ = save_state(cfg_fd, st);
        }
    }

    fn cancel_transfer_and_join(&mut self, discard_partial: bool) {
        self.download = None;
        self.charged_job = None;
        self.resume_check_pending = false;
        self.last_resume_offset = None;
        match self.worker.take() {
            Some(WorkerJob::Ready(prepared)) => {
                self.discard_prepared(&prepared);
            }
            Some(WorkerJob::ReconcilingBackupTmp {
                cancel, mut handle, ..
            }) => {
                cancel.store(true, Ordering::Release);
                if let Some(h) = handle.take() {
                    let _ = h.join();
                }
            }
            Some(WorkerJob::Verifying {
                cancel, mut handle, ..
            }) => {
                cancel.store(true, Ordering::Release);
                if let Some(h) = handle.take() {
                    let _ = h.join();
                }
            }
            Some(WorkerJob::Preparing {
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
                } else if let (Some(ident), Some(cfg_fd), Some(st)) = (
                    self.ident.as_ref(),
                    self.config_dir.as_ref(),
                    self.durable.as_mut(),
                ) && let Some(ref rec) = st.backup_tmp
                    && let Ok(dir_fd) = open_dir_nofollow_checked(&ident.install_dir, false, false)
                    && cleanup_backup_tmp_fast_o1(&dir_fd, &ident.image, rec).unwrap_or(false)
                {
                    st.backup_tmp = None;
                    let _ = save_state(cfg_fd, st);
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

    fn schedule_error_backoff(&mut self) {
        self.schedule_backoff();
        self.check_error_until = Some(self.next_check_at);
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

    struct ReconcilePauseGate {
        entered: (std::sync::Mutex<bool>, std::sync::Condvar),
        released: (std::sync::Mutex<bool>, std::sync::Condvar),
        tid: std::sync::Mutex<Option<std::thread::ThreadId>>,
    }

    impl ReconcilePauseGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entered: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
                released: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
                tid: std::sync::Mutex::new(None),
            })
        }
        fn wait_entered(&self, timeout: Duration) -> bool {
            let (lock, cvar) = &self.entered;
            let guard = lock.lock().unwrap();
            let (g, _) = cvar.wait_timeout_while(guard, timeout, |v| !*v).unwrap();
            *g
        }
        fn release(&self) {
            let (lock, cvar) = &self.released;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
    }

    /// RAII guard so a test panic or early failure always releases a paused
    /// reconciliation worker instead of hanging until job timeout (Astra R7 note).
    struct ReconcileGateGuard(Arc<ReconcilePauseGate>);
    impl Drop for ReconcileGateGuard {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    static RECONCILE_PAUSE_HOOKS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, Arc<ReconcilePauseGate>>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

    pub(super) fn maybe_pause_reconcile_worker(rec_name: &str) {
        let gate = RECONCILE_PAUSE_HOOKS.lock().unwrap().remove(rec_name);
        if let Some(g) = gate {
            *g.tid.lock().unwrap() = Some(std::thread::current().id());
            {
                let (lock, cvar) = &g.entered;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            let (lock, cvar) = &g.released;
            let guard = lock.lock().unwrap();
            let _ = cvar
                .wait_timeout_while(guard, Duration::from_secs(10), |v| !*v)
                .unwrap();
        }
    }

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
            true,
        )
        .unwrap();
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
            true,
        )
        .unwrap();
        assert_eq!(u_off.mode, Mode::Off);
        assert!(u_off.config_dir.is_none());

        // Untrusted fallback lock (`lock_trusted = false`) disables updates & recovery (R2-5).
        let (_tmp2, home2, exe2) = setup_home();
        let u_untrusted = Updater::boot_with_options(
            &home2,
            &exe2,
            Some(&exe2),
            vec![],
            ReleaseKeys::empty(),
            None,
            Duration::from_secs(300),
            600,
            false,
        )
        .unwrap();
        assert_eq!(u_untrusted.mode, Mode::Manual);
        assert_eq!(u_untrusted.mode_reason, Some(ReasonCode::Config));
        assert!(u_untrusted.config_dir.is_none());
        assert!(u_untrusted.durable.is_none());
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
            true,
        )
        .unwrap();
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
            true,
        )
        .unwrap();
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
            true,
        )
        .unwrap();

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
        u.worker = Some(WorkerJob::Preparing {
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
                true,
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
            true,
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
                true,
            )
            .unwrap();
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
            // Corrupt download must NOT consume any lifetime install attempt (R2-3)!
            assert!(
                u.durable.as_ref().unwrap().bad.is_empty(),
                "corrupt download must not charge an install attempt"
            );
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
                true,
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
                true,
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
                true,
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
                true,
            )
            .unwrap();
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
            let st_file = File::open(&staged_path).unwrap();
            let st_meta = st_file.metadata().unwrap();
            let ident = inspect_install_readonly(&exe, Some(&exe)).unwrap();
            let dir_fd = open_dir_nofollow_checked(exe.parent().unwrap(), false, false).unwrap();
            let tmp_name_gen = install::generate_backup_tmp_name();
            let backup = install::prepare_backup_tmp(
                &dir_fd,
                "penatia-agent",
                &tmp_name_gen,
                &ident.image,
                agent_version(),
                true,
            )
            .unwrap();
            let tmp_name = backup.tmp_name.clone();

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
                true,
            )
            .unwrap();
            if let Some(ref mut st) = u.durable {
                let _ = st.charge_attempt(Version(9, 0, 2), agent_version(), unix_now_secs());
            }
            u.charged_job = Some((Version(9, 0, 2), digest, 42));
            u.state = UpdateState::Staged;
            u.subject = Some(Version(9, 0, 2));
            u.worker = Some(WorkerJob::Ready(PreparedCandidate {
                signed: signed.clone(),
                staged_name,
                _staged_file: st_file,
                staged_dev: st_meta.dev(),
                staged_ino: st_meta.ino(),
                backup_tmp_name: backup.tmp_name,
                _backup_tmp_file: backup.file,
                backup_tmp_dev: backup.dev,
                backup_tmp_ino: backup.ino,
                backup_meta: backup.meta,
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
            // Critical (Astra B7 + R2-7): `charged_job` cleared and `state` reset out of `Staged`!
            assert!(u.charged_job.is_none());
            assert_eq!(u.state, UpdateState::Idle);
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
            true,
        )
        .unwrap();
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
            true,
        )
        .unwrap();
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

    #[test]
    fn failed_check_invalid_reply_and_timeout_schedule_backoff_across_reconnect() {
        // Fable R2-1: failed au1 check (both invalid reply AND timeout) must
        // schedule backoff before returning Err so the next session reports
        // without immediately checking again!
        for case in ["invalid_reply", "timeout"] {
            let (_tmp, home, exe) = setup_home();
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                ReleaseKeys::empty(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();

            let case_owned = case.to_owned();
            let (gw1, srv1) = scripted_session(move |r, k, nonces| {
                let _ = read_line(r); // metadata
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
                let req = read_line(r);
                assert!(req.contains("au1 check"), "{case_owned}: {req}");
                if case_owned == "invalid_reply" {
                    writeln!(
                        r.get_mut(),
                        "{}",
                        sign_p1(k, nonces, 'G', 2, "au1 totally-bogus")
                    )
                    .unwrap();
                } else {
                    // Hold socket open past deadline so client times out.
                    thread::sleep(Duration::from_millis(250));
                }
            });
            let mut s1 = gw1.connect().unwrap();
            s1.hello().unwrap();
            let start = if case == "timeout" {
                Instant::now() - Duration::from_millis(5880)
            } else {
                Instant::now()
            };
            assert!(
                u.tick(&mut s1, start).is_err(),
                "{case}: check exchange should error"
            );
            srv1.join().unwrap();
            assert!(
                u.next_check_at > Instant::now() + Duration::from_secs(60),
                "{case}: next_check_at must be backed off into the future"
            );
            assert!(u.backoff_secs >= 600, "{case}: backoff must have doubled");

            // Reconnect: sends metadata + normal report, MUST NOT send au1 check!
            u.on_new_session();
            let saw_check = Arc::new(AtomicBool::new(false));
            let saw_flag = Arc::clone(&saw_check);
            let (gw2, srv2) = scripted_session(move |r, k, nonces| {
                let mut seq = 1u32;
                let line1 = read_line(r);
                if line1.contains("au1 check") {
                    saw_flag.store(true, Ordering::SeqCst);
                }
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
                seq += 1;
                let line2 = read_line(r);
                if line2.contains("au1 check") {
                    saw_flag.store(true, Ordering::SeqCst);
                }
                writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            });
            let mut s2 = gw2.connect().unwrap();
            s2.hello().unwrap();
            u.tick(&mut s2, Instant::now()).unwrap();
            assert_eq!(s2.report(r#"{"cpu":1}"#, None).unwrap(), Reply::Accepted);
            srv2.join().unwrap();
            assert!(
                !saw_check.load(Ordering::SeqCst),
                "{case}: reconnect must NOT send au1 check before backoff expires"
            );
        }
    }

    #[test]
    fn offline_rollback_handles_pending_install_pending_restore_and_missing_live_hash() {
        // Fable R2-2 + Astra R2-2:
        let old_bytes = make_valid_elf(128);
        let mut new_bytes = make_valid_elf(160);
        new_bytes[80] = 0x42;
        let old_sha = hex::encode(Sha256::digest(&old_bytes));
        let new_sha = hex::encode(Sha256::digest(&new_bytes));

        // 1. Pending Install (probation): live has new_bytes, live_sha256 still holds old_sha!
        {
            let (_tmp, home, exe) = setup_home();
            let prev = exe.parent().unwrap().join(install::PREV_FILE_NAME);
            fs::write(&exe, &new_bytes).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(&prev, &old_bytes).unwrap();
            fs::set_permissions(&prev, fs::Permissions::from_mode(0o700)).unwrap();

            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let mut st =
                UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some(old_sha.clone()));
            st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
                .unwrap();
            st.backup = Some(state::BackupMeta {
                version: agent_version().to_string(),
                sha256: old_sha.clone(),
                size: old_bytes.len() as u32,
            });
            st.pending = Some(state::PendingMeta {
                phase: PendingPhase::Install,
                from: agent_version().to_string(),
                to: "9.1.0".into(),
                sha256: new_sha.clone(),
                abandoned_sha256: None,
                started_at: unix_now_secs(),
                deadline: unix_now_secs() + 600,
                starts: 1,
                reason: None,
            });
            save_state(&cfg_dir, &st).unwrap();

            offline_rollback(&home, &exe).unwrap();
            assert_eq!(sha256_file(&exe).unwrap().0, old_sha);
            assert!(!prev.exists());
        }

        // 2. Pending Restore with abandoned binary STILL live -> swaps verified backup in!
        {
            let (_tmp, home, exe) = setup_home();
            let prev = exe.parent().unwrap().join(install::PREV_FILE_NAME);
            fs::write(&exe, &new_bytes).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(&prev, &old_bytes).unwrap();
            fs::set_permissions(&prev, fs::Permissions::from_mode(0o700)).unwrap();

            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let mut st =
                UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some(old_sha.clone()));
            st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
                .unwrap();
            st.backup = Some(state::BackupMeta {
                version: agent_version().to_string(),
                sha256: old_sha.clone(),
                size: old_bytes.len() as u32,
            });
            st.pending = Some(state::PendingMeta {
                phase: PendingPhase::Restore,
                from: agent_version().to_string(),
                to: "9.1.0".into(),
                sha256: old_sha.clone(),
                abandoned_sha256: Some(new_sha.clone()),
                started_at: unix_now_secs(),
                deadline: unix_now_secs() + 600,
                starts: 1,
                reason: Some("probation".into()),
            });
            save_state(&cfg_dir, &st).unwrap();

            offline_rollback(&home, &exe).unwrap();
            assert_eq!(sha256_file(&exe).unwrap().0, old_sha);
            assert!(!prev.exists());
        }

        // 3. Pending Restore with backup ALREADY swapped live -> finalizes cleanly!
        {
            let (_tmp, home, exe) = setup_home();
            let prev = exe.parent().unwrap().join(install::PREV_FILE_NAME);
            fs::write(&exe, &old_bytes).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();

            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let mut st =
                UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some(old_sha.clone()));
            st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
                .unwrap();
            st.backup = Some(state::BackupMeta {
                version: agent_version().to_string(),
                sha256: old_sha.clone(),
                size: old_bytes.len() as u32,
            });
            st.pending = Some(state::PendingMeta {
                phase: PendingPhase::Restore,
                from: agent_version().to_string(),
                to: "9.1.0".into(),
                sha256: old_sha.clone(),
                abandoned_sha256: Some(new_sha.clone()),
                started_at: unix_now_secs(),
                deadline: unix_now_secs() + 600,
                starts: 1,
                reason: Some("probation".into()),
            });
            save_state(&cfg_dir, &st).unwrap();

            offline_rollback(&home, &exe).unwrap();
            assert_eq!(sha256_file(&exe).unwrap().0, old_sha);
            assert!(!prev.exists());
            let StateLoad::Loaded(after) = load_state(&cfg_dir, &exe.to_string_lossy()) else {
                panic!("expected state loaded");
            };
            assert!(after.pending.is_none());
            assert!(after.backup.is_none());
        }

        // 4. pending == None with missing live_sha256 MUST be rejected (R2-2)!
        {
            let (_tmp, home, exe) = setup_home();
            let prev = exe.parent().unwrap().join(install::PREV_FILE_NAME);
            fs::write(&exe, &new_bytes).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(&prev, &old_bytes).unwrap();
            fs::set_permissions(&prev, fs::Permissions::from_mode(0o700)).unwrap();

            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            // Write a raw state JSON omitting `live_sha256` with `backup` present.
            let raw = serde_json::json!({
                "v": 1,
                "install_path": exe.to_string_lossy(),
                "backup": { "version": "0.1.0", "sha256": old_sha, "size": old_bytes.len() },
                "bad": []
            });
            fs::write(
                home.join(".config/penatia-agent")
                    .join(state::STATE_FILE_NAME),
                serde_json::to_vec(&raw).unwrap(),
            )
            .unwrap();
            assert!(offline_rollback(&home, &exe).is_err());
            assert_eq!(sha256_file(&exe).unwrap().0, new_sha);
            assert!(prev.exists());
            let _ = cfg_dir;
        }
    }

    #[test]
    fn interrupted_hardlink_backup_reconciles_to_auto_across_boots() {
        // R2-6 + R3-2: live and .prev are hard-linked (nlink == 2) WITH a real
        // matching journal + charged attempt (just like a crash between step 2
        // backup promotion and step 3 install intent).
        let (_tmp, home, exe) = setup_home();
        let cfg_dir =
            open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true).unwrap();
        let live_sha = sha256_file(&exe).unwrap().0;
        let mut st = UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some(live_sha));
        st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
            .unwrap();
        save_state(&cfg_dir, &st).unwrap();

        let prev = exe.parent().unwrap().join(install::PREV_FILE_NAME);
        fs::hard_link(&exe, &prev).unwrap();
        assert_eq!(fs::metadata(&exe).unwrap().nlink(), 2);

        for boot_idx in 0..2 {
            let u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                ReleaseKeys::empty(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            assert_eq!(
                u.mode,
                Mode::Auto,
                "boot {boot_idx}: must reconcile redundant hard-linked .prev into Mode::Auto"
            );
            assert!(!prev.exists());
            assert_eq!(fs::metadata(&exe).unwrap().nlink(), 1);
        }
    }

    #[test]
    fn missing_journal_ineligible_paths_and_completed_restore_preserve_unrelated_prev() {
        // R3-2 Case 1: Ineligible binary `alt/agent` with NO journal and a
        // hard-linked `penatia-agent.prev` MUST NOT lose `.prev` on boot!
        {
            let (_tmp, home, _exe) = setup_home();
            let alt_dir = home.join("alt");
            fs::create_dir_all(&alt_dir).unwrap();
            fs::set_permissions(&alt_dir, fs::Permissions::from_mode(0o700)).unwrap();
            let alt_exe = alt_dir.join("agent");
            fs::write(&alt_exe, make_valid_elf(128)).unwrap();
            fs::set_permissions(&alt_exe, fs::Permissions::from_mode(0o700)).unwrap();
            let prev = alt_dir.join(install::PREV_FILE_NAME);
            fs::hard_link(&alt_exe, &prev).unwrap();

            let u = Updater::boot_with_options(
                &home,
                &alt_exe,
                Some(&alt_exe),
                vec![],
                ReleaseKeys::empty(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            assert_eq!(u.mode, Mode::Manual);
            assert!(
                prev.exists(),
                "missing journal / ineligible path MUST NOT remove penatia-agent.prev"
            );
            assert_eq!(fs::metadata(&alt_exe).unwrap().nlink(), 2);
        }

        // R3-2 Case 2: Standard `~/.local/bin/penatia-agent` with NO journal
        // and a hard-linked `.prev` MUST NOT remove `.prev` either!
        {
            let (_tmp, home, exe) = setup_home();
            let prev = exe.parent().unwrap().join(install::PREV_FILE_NAME);
            fs::hard_link(&exe, &prev).unwrap();

            let u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                ReleaseKeys::empty(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            assert_eq!(u.mode, Mode::Manual);
            assert!(
                prev.exists(),
                "missing journal supplies no ownership evidence; must preserve .prev"
            );
        }

        // R3-2 Case 3: Completed restore where an UNRELATED file now occupies `.prev`:
        // offline `--rollback` finalization MUST succeed AND preserve that unrelated file!
        {
            let (_tmp, home, exe) = setup_home();
            let old_bytes = make_valid_elf(128);
            let mut new_bytes = make_valid_elf(160);
            new_bytes[80] = 0x55;
            let old_sha = hex::encode(Sha256::digest(&old_bytes));
            let new_sha = hex::encode(Sha256::digest(&new_bytes));
            fs::write(&exe, &old_bytes).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
            let prev = exe.parent().unwrap().join(install::PREV_FILE_NAME);
            let unrelated_content = b"user-placed-unrelated-file-do-not-delete";
            fs::write(&prev, unrelated_content).unwrap();

            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let mut st =
                UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some(old_sha.clone()));
            st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
                .unwrap();
            st.backup = Some(state::BackupMeta {
                version: agent_version().to_string(),
                sha256: old_sha.clone(),
                size: old_bytes.len() as u32,
            });
            st.pending = Some(state::PendingMeta {
                phase: PendingPhase::Restore,
                from: agent_version().to_string(),
                to: "9.1.0".into(),
                sha256: old_sha.clone(),
                abandoned_sha256: Some(new_sha),
                started_at: unix_now_secs(),
                deadline: unix_now_secs() + 600,
                starts: 1,
                reason: Some("probation".into()),
            });
            save_state(&cfg_dir, &st).unwrap();

            offline_rollback(&home, &exe).unwrap();
            assert_eq!(
                fs::read(&prev).unwrap(),
                unrelated_content,
                "completed-restore finalization MUST NOT unlink unrelated file at .prev"
            );
            let StateLoad::Loaded(after) = load_state(&cfg_dir, &exe.to_string_lossy()) else {
                panic!("expected loaded state");
            };
            assert!(after.pending.is_none());
            assert!(after.backup.is_none());
        }

        // R4-2 + Fable note 1 Case 4: Unrelated `penatia-agent.prev.tmp-<16-hex>`
        // marker files MUST be preserved across ALL unauthorized cases:
        //  (a) standard install with no journal
        //  (b) ineligible path WITH a loaded matching journal, non-empty `bad`,
        //      hard-linked `.prev`, AND recorded `backup_tmp` (catches removing
        //      `check_install_path_policy` in `Updater::boot_with_options`!)
        //  (c) eligible path WITH a loaded matching journal and EMPTY `bad`
        //      (catches removing `!st.bad.is_empty()` in `reconcile_interrupted_backup_before_eligibility`!)
        //  (d) eligible path WITH a loaded matching journal, non-empty `bad`, and
        //      a recorded `backup_tmp` for a DIFFERENT name (and replaced content
        //      at the recorded name) -> only genuinely owned recorded temp is removed!
        {
            // (a) Standard install with NO journal + marker temp file.
            let (_tmp, home, exe) = setup_home();
            let marker = exe
                .parent()
                .unwrap()
                .join("penatia-agent.prev.tmp-0123456789abcdef");
            fs::write(&marker, b"unrelated-marker-no-journal").unwrap();
            let u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                ReleaseKeys::empty(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            assert_eq!(u.mode, Mode::Auto);
            assert_eq!(
                fs::read(&marker).unwrap(),
                b"unrelated-marker-no-journal",
                "standard install with no journal MUST preserve unrelated prev.tmp-* file"
            );
        }
        {
            // (b) Ineligible path `alt/agent` WITH loaded matching journal,
            // non-empty `bad`, hard-linked `.prev`, recorded `backup_tmp`, AND
            // an unrelated marker file! Removing `check_install_path_policy`
            // from boot reconciliation MUST fail this test!
            let (_tmp, home, _exe) = setup_home();
            let alt_dir = home.join("alt");
            fs::create_dir_all(&alt_dir).unwrap();
            fs::set_permissions(&alt_dir, fs::Permissions::from_mode(0o700)).unwrap();
            let alt_exe = alt_dir.join("agent");
            let alt_bytes = make_valid_elf(128);
            let alt_sha = hex::encode(Sha256::digest(&alt_bytes));
            fs::write(&alt_exe, &alt_bytes).unwrap();
            fs::set_permissions(&alt_exe, fs::Permissions::from_mode(0o700)).unwrap();
            let alt_prev = alt_dir.join(install::PREV_FILE_NAME);
            fs::hard_link(&alt_exe, &alt_prev).unwrap();
            let rec_tmp_name = "penatia-agent.prev.tmp-1111222233334444";
            let rec_tmp = alt_dir.join(rec_tmp_name);
            fs::hard_link(&alt_exe, &rec_tmp).unwrap();
            let marker = alt_dir.join("penatia-agent.prev.tmp-0123456789abcdef");
            fs::write(&marker, b"unrelated-marker-ineligible").unwrap();

            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let mut st = UpdateStateFile::empty(
                alt_exe.to_string_lossy().into_owned(),
                Some(alt_sha.clone()),
            );
            st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
                .unwrap();
            let tmeta = fs::metadata(&rec_tmp).unwrap();
            st.backup_tmp = Some(BackupTempRecord {
                name: rec_tmp_name.into(),
                version: agent_version().to_string(),
                sha256: alt_sha,
                size: alt_bytes.len() as u32,
                dev: Some(tmeta.dev()),
                ino: Some(tmeta.ino()),
            });
            save_state(&cfg_dir, &st).unwrap();

            let u = Updater::boot_with_options(
                &home,
                &alt_exe,
                Some(&alt_exe),
                vec![],
                ReleaseKeys::empty(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            assert_eq!(u.mode, Mode::Manual);
            assert!(
                alt_prev.exists(),
                "ineligible path WITH matching journal MUST NOT reconcile .prev"
            );
            assert!(
                rec_tmp.exists(),
                "ineligible path WITH matching journal MUST NOT reconcile backup_tmp"
            );
            assert_eq!(
                fs::read(&marker).unwrap(),
                b"unrelated-marker-ineligible",
                "ineligible path WITH matching journal MUST preserve unrelated prev.tmp-*"
            );
        }
        {
            // (c) Eligible `~/.local/bin/penatia-agent` WITH loaded matching
            // journal (`live_sha256` matching) and EMPTY `bad: []`, plus a
            // hard-linked `.prev` and marker temp file! Removing `!st.bad.is_empty()`
            // from `reconcile_interrupted_backup_before_eligibility` MUST fail this test!
            let (_tmp, home, exe) = setup_home();
            let live_bytes = fs::read(&exe).unwrap();
            let live_sha = hex::encode(Sha256::digest(&live_bytes));
            let prev = exe.parent().unwrap().join(install::PREV_FILE_NAME);
            fs::hard_link(&exe, &prev).unwrap();
            let marker = exe
                .parent()
                .unwrap()
                .join("penatia-agent.prev.tmp-0123456789abcdef");
            fs::write(&marker, b"unrelated-marker-empty-bad").unwrap();

            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let st = UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some(live_sha));
            assert!(st.bad.is_empty());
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
                true,
            )
            .unwrap();
            assert_eq!(u.mode, Mode::Manual);
            assert!(
                prev.exists(),
                "eligible path with empty attempt history (`bad: []`) MUST NOT unlink .prev"
            );
            assert_eq!(fs::metadata(&exe).unwrap().nlink(), 2);
            assert_eq!(
                fs::read(&marker).unwrap(),
                b"unrelated-marker-empty-bad",
                "eligible path with empty attempt history MUST preserve unrelated prev.tmp-*"
            );
        }
        {
            // (d) Eligible path WITH matching journal, non-empty `bad`, AND a
            // recorded `backup_tmp` pointing to an interrupted hard-link temp,
            // sitting beside an unrelated `penatia-agent.prev.tmp-0123456789abcdef`:
            // ONLY the recorded temp is cleaned (restoring `auto` + `nlink == 1`),
            // while the unrelated marker is preserved! And if an unrelated file
            // occupies the recorded name with different content/inode, it too is preserved!
            let (_tmp, home, exe) = setup_home();
            let live_bytes = fs::read(&exe).unwrap();
            let live_sha = hex::encode(Sha256::digest(&live_bytes));
            let rec_name = "penatia-agent.prev.tmp-aaaabbbbccccdddd";
            let rec_path = exe.parent().unwrap().join(rec_name);
            fs::hard_link(&exe, &rec_path).unwrap();
            let marker = exe
                .parent()
                .unwrap()
                .join("penatia-agent.prev.tmp-0123456789abcdef");
            fs::write(&marker, b"unrelated-marker-sibling").unwrap();

            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let mut st =
                UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some(live_sha.clone()));
            st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
                .unwrap();
            st.backup_tmp = Some(BackupTempRecord {
                name: rec_name.into(),
                version: agent_version().to_string(),
                sha256: live_sha.clone(),
                size: live_bytes.len() as u32,
                dev: None,
                ino: None,
            });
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
                true,
            )
            .unwrap();
            assert_eq!(
                u.mode,
                Mode::Auto,
                "cleaning interrupted hard-link backup_tmp must restore auto eligibility"
            );
            assert!(!rec_path.exists());
            assert_eq!(fs::metadata(&exe).unwrap().nlink(), 1);
            assert_eq!(
                fs::read(&marker).unwrap(),
                b"unrelated-marker-sibling",
                "sibling unrelated prev.tmp-* must survive recorded cleanup"
            );

            // Now verify an unrelated file placed at the recorded name (mismatched bytes/inode)
            // is NEVER unlinked!
            let hijacked = exe.parent().unwrap().join(rec_name);
            fs::write(&hijacked, b"user-file-at-same-name").unwrap();
            let mut st2 =
                UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some(live_sha.clone()));
            st2.charge_attempt(Version(9, 2, 0), agent_version(), unix_now_secs())
                .unwrap();
            st2.backup_tmp = Some(BackupTempRecord {
                name: rec_name.into(),
                version: agent_version().to_string(),
                sha256: live_sha,
                size: live_bytes.len() as u32,
                dev: None,
                ino: None,
            });
            save_state(&cfg_dir, &st2).unwrap();
            let _u2 = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                ReleaseKeys::empty(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            assert_eq!(
                fs::read(&hijacked).unwrap(),
                b"user-file-at-same-name",
                "file with non-matching content at recorded backup_tmp name MUST NOT be deleted"
            );
        }
    }

    #[test]
    fn failed_watchdog_restore_serializes_exit_with_in_flight_removal() {
        // R4-1 regression test: exercise the EXACT production `run_watchdog_timeout`
        // when backup is MISSING (restore fails!) while authenticated removal holds
        // `handoff_lock` with a simulated delay before deleting + syncing `gateway.json`.
        // The watchdog MUST NOT exit until removal finishes deleting `gateway.json`,
        // MUST NOT call exec, and MUST preserve the failed probation journal!
        let (_tmp, home, exe) = setup_home();
        let cfg_path = home.join(".config/penatia-agent");
        let cred_path = cfg_path.join("gateway.json");
        fs::write(&cred_path, b"{\"id\":\"revoked-cred\"}").unwrap();
        let cfg_dir = open_dir_nofollow_checked(&cfg_path, false, true).unwrap();

        let new_bytes = fs::read(&exe).unwrap();
        let new_sha = hex::encode(Sha256::digest(&new_bytes));
        let mut st =
            UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some("0".repeat(64)));
        st.charge_attempt(Version(9, 1, 0), Version(9, 0, 0), unix_now_secs())
            .unwrap();
        st.backup = Some(state::BackupMeta {
            version: "9.0.0".into(),
            sha256: "a".repeat(64),
            size: 128,
        });
        st.pending = Some(state::PendingMeta {
            phase: PendingPhase::Install,
            from: "9.0.0".into(),
            to: "9.1.0".into(),
            sha256: new_sha.clone(),
            abandoned_sha256: None,
            started_at: unix_now_secs(),
            deadline: unix_now_secs() + 600,
            starts: 1,
            reason: None,
        });
        save_state(&cfg_dir, &st).unwrap();
        // Deliberately DO NOT create `.prev` so `restore_verified_backup` FAILS!

        // Ordering A: `on_removed` holds `handoff_lock` across a delay while
        // watchdog's failed restore tries to exit.
        let exec_called = Arc::new(AtomicBool::new(false));
        let exit_called = Arc::new(AtomicBool::new(false));
        let cred_absent_at_exit = Arc::new(AtomicBool::new(false));
        let exec_bg = Arc::clone(&exec_called);
        let exit_bg = Arc::clone(&exit_called);
        let absent_bg = Arc::clone(&cred_absent_at_exit);
        let wd_cfg = cfg_path.clone();
        let wd_dir = exe.parent().unwrap().to_path_buf();
        let wd_exe_str = exe.to_string_lossy().into_owned();
        let wd_live_sha = new_sha.clone();
        let cred_check = cred_path.clone();
        let started_barrier = Arc::new(std::sync::Barrier::new(2));
        let sb_bg = Arc::clone(&started_barrier);
        let locked_barrier = Arc::new(std::sync::Barrier::new(2));
        let lb_bg = Arc::clone(&locked_barrier);

        let gate = ProbationGate::start(Duration::from_millis(15), move |handoff| {
            // Pause right after winning timeout so main thread deterministically
            // claims removal AND acquires `handoff_lock` before failed restore
            // attempts to exit!
            sb_bg.wait();
            lb_bg.wait();
            run_watchdog_timeout(
                handoff,
                &wd_cfg,
                &wd_dir,
                "penatia-agent",
                &wd_exe_str,
                &wd_live_sha,
                Version(9, 1, 0),
                move || {
                    exec_bg.store(true, Ordering::SeqCst);
                },
                move |code| {
                    assert_eq!(code, 1);
                    absent_bg.store(!cred_check.exists(), Ordering::SeqCst);
                    exit_bg.store(true, Ordering::SeqCst);
                },
            );
        })
        .unwrap();

        started_barrier.wait();
        let RemovalClaim::WatchdogWon(lock) = gate.request_removal() else {
            panic!("expected WatchdogWon after timeout fired");
        };
        {
            let _guard = lock.lock().unwrap();
            // Now release the watchdog WHILE we hold `handoff_lock` across a 120 ms
            // delay before deleting + syncing `gateway.json`: the failed restore
            // MUST block on `handoff_lock` and MUST NOT exit before `gateway.json`
            // is durably gone!
            locked_barrier.wait();
            thread::sleep(Duration::from_millis(120));
            assert!(
                !exit_called.load(Ordering::SeqCst),
                "failed watchdog must block on handoff_lock while removal is in progress"
            );
            let _ = fs::remove_file(&cred_path);
            File::open(&cfg_path).unwrap().sync_all().unwrap();
        }
        gate.join_watchdog();
        assert!(
            !exec_called.load(Ordering::SeqCst),
            "failed restore must NOT call exec"
        );
        assert!(exit_called.load(Ordering::SeqCst));
        assert!(
            cred_absent_at_exit.load(Ordering::SeqCst),
            "gateway.json MUST be durably deleted BEFORE failed watchdog exits!"
        );
        assert!(!cred_path.exists());
        let StateLoad::Loaded(after) = load_state(&cfg_dir, &exe.to_string_lossy()) else {
            panic!("expected journal preserved after failed restore");
        };
        assert!(after.pending.is_some());

        // Ordering B: `gateway.json` still exists and watchdog acquires `handoff_lock`
        // AFTER `request_removal` set `removal_requested = true` — watchdog's
        // failed-restore handoff MUST delete + sync `gateway.json` itself before exiting!
        fs::write(&cred_path, b"{\"id\":\"revoked-cred-2\"}").unwrap();
        let exit2 = Arc::new(AtomicBool::new(false));
        let absent2 = Arc::new(AtomicBool::new(false));
        let exit2_bg = Arc::clone(&exit2);
        let absent2_bg = Arc::clone(&absent2);
        let wd_cfg2 = cfg_path.clone();
        let wd_dir2 = exe.parent().unwrap().to_path_buf();
        let wd_exe_str2 = exe.to_string_lossy().into_owned();
        let cred_check2 = cred_path.clone();
        let restore_gate = Arc::new(std::sync::Barrier::new(2));
        let rg_bg = Arc::clone(&restore_gate);
        let release_gate = Arc::new(std::sync::Barrier::new(2));
        let rel_bg = Arc::clone(&release_gate);

        let gate2 = ProbationGate::start(Duration::from_millis(10), move |handoff| {
            rg_bg.wait();
            rel_bg.wait();
            run_watchdog_timeout(
                handoff,
                &wd_cfg2,
                &wd_dir2,
                "penatia-agent",
                &wd_exe_str2,
                &new_sha,
                Version(9, 1, 0),
                || panic!("failed restore must not exec"),
                move |code| {
                    assert_eq!(code, 1);
                    absent2_bg.store(!cred_check2.exists(), Ordering::SeqCst);
                    exit2_bg.store(true, Ordering::SeqCst);
                },
            );
        })
        .unwrap();
        restore_gate.wait();
        let RemovalClaim::WatchdogWon(_) = gate2.request_removal() else {
            panic!("expected WatchdogWon");
        };
        release_gate.wait();
        // Do NOT delete `cred_path` on main thread — verify watchdog itself deletes it!
        gate2.join_watchdog();
        assert!(exit2.load(Ordering::SeqCst));
        assert!(
            absent2.load(Ordering::SeqCst),
            "watchdog failed-restore handoff MUST delete pending removal credential before exiting"
        );
        assert!(!cred_path.exists());
    }

    #[test]
    fn failed_backup_tmp_delete_during_cancellation_retains_record_and_recovers_on_boot() {
        // R5-1 regression test: if unlinking `backup_tmp` fails during
        // `cancel_transfer_and_join(true)` (e.g. read-only install_dir while
        // config_dir stays writable), `st.backup_tmp` MUST be retained so the
        // next boots recover cleanly to `Mode::Auto` (both link and copy modes),
        // preserving attempt history and unrelated files!
        let signing = SigningKey::from_bytes(&[41u8; 32]);
        let target = Target::current().unwrap();
        let payload = make_valid_elf(256);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let m = Manifest::new(Version(9, 1, 0), target, payload.len() as u32, digest).unwrap();
        let signed = SignedRelease::sign(&signing, m);

        for force_copy in [false, true] {
            for read_only_cancel in [false, true] {
                let (_tmp, home, exe) = setup_home();
                let bin_dir = exe.parent().unwrap().to_path_buf();
                let cfg_path = home.join(".config/penatia-agent");
                let cfg_dir = open_dir_nofollow_checked(&cfg_path, false, true).unwrap();
                let unrelated_marker = bin_dir.join("penatia-agent.prev.tmp-0123456789abcdef");
                fs::write(&unrelated_marker, b"unrelated-cancel-marker").unwrap();

                let mut u = Updater::boot_with_options(
                    &home,
                    &exe,
                    Some(&exe),
                    vec![],
                    ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap(),
                    None,
                    Duration::from_secs(300),
                    600,
                    true,
                )
                .unwrap();
                assert_eq!(u.mode, Mode::Auto);

                let ident = u.ident.clone().unwrap();
                let staging = StagingDir::open_in(&bin_dir).unwrap();
                let staged_name = StagingDir::partial_name(&digest);
                let staged_path = staging.path().join(&staged_name);
                fs::write(&staged_path, &payload).unwrap();
                fs::set_permissions(&staged_path, fs::Permissions::from_mode(0o700)).unwrap();
                let staged_file = File::open(&staged_path).unwrap();
                let staged_meta = staged_file.metadata().unwrap();

                let tmp_name = install::generate_backup_tmp_name();
                let dir_fd = open_dir_nofollow_checked(&bin_dir, false, false).unwrap();
                let backup = install::prepare_backup_tmp(
                    &dir_fd,
                    "penatia-agent",
                    &tmp_name,
                    &ident.image,
                    agent_version(),
                    force_copy,
                )
                .unwrap();
                let tmp_path = bin_dir.join(&tmp_name);
                assert!(tmp_path.exists());
                if !force_copy {
                    assert_eq!(fs::metadata(&exe).unwrap().nlink(), 2);
                }

                // Persist charged attempt + recorded `backup_tmp` with (dev, ino).
                let st = u.durable.as_mut().unwrap();
                st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
                    .unwrap();
                let bad_before = st.bad.clone();
                st.backup_tmp = Some(BackupTempRecord {
                    name: tmp_name.clone(),
                    version: agent_version().to_string(),
                    sha256: ident.image.sha256.clone(),
                    size: ident.image.size as u32,
                    dev: Some(backup.dev),
                    ino: Some(backup.ino),
                });
                save_state(&cfg_dir, st).unwrap();

                u.active_offer = Some(signed.clone());
                u.worker = Some(WorkerJob::Ready(PreparedCandidate {
                    signed: signed.clone(),
                    staged_name,
                    _staged_file: staged_file,
                    staged_dev: staged_meta.dev(),
                    staged_ino: staged_meta.ino(),
                    backup_tmp_name: tmp_name.clone(),
                    _backup_tmp_file: backup.file,
                    backup_tmp_dev: backup.dev,
                    backup_tmp_ino: backup.ino,
                    backup_meta: backup.meta,
                    job_id: 1,
                }));

                if read_only_cancel {
                    // Make install_dir read-only during cancellation while config_dir stays writable!
                    fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o500)).unwrap();
                }
                u.cancel_transfer_and_join(true);
                if read_only_cancel {
                    let StateLoad::Loaded(after_cancel) =
                        load_state(&cfg_dir, &exe.to_string_lossy())
                    else {
                        panic!("journal unreadable after failed delete");
                    };
                    assert!(
                        tmp_path.exists(),
                        "read-only install_dir should have prevented temp deletion"
                    );
                    assert_eq!(
                        after_cancel.backup_tmp.as_ref().map(|b| b.name.as_str()),
                        Some(tmp_name.as_str()),
                        "failed temp unlink during cancellation MUST retain backup_tmp record!"
                    );
                    assert_eq!(after_cancel.bad, bad_before);
                    // Restore directory permissions before subsequent boots!
                    fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).unwrap();
                } else {
                    assert!(!tmp_path.exists());
                    let StateLoad::Loaded(after_cancel) =
                        load_state(&cfg_dir, &exe.to_string_lossy())
                    else {
                        panic!("journal unreadable after clean cancel");
                    };
                    assert!(after_cancel.backup_tmp.is_none());
                }

                // Two consecutive fresh boots MUST both report `Mode::Auto`,
                // `nlink == 1`, temp file absent, `backup_tmp == None`,
                // unchanged attempt history, and unrelated marker preserved!
                for boot_n in 1..=2 {
                    let u_boot = Updater::boot_with_options(
                        &home,
                        &exe,
                        Some(&exe),
                        vec![],
                        ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap(),
                        None,
                        Duration::from_secs(300),
                        600,
                        true,
                    )
                    .unwrap();
                    assert_eq!(
                        u_boot.mode,
                        Mode::Auto,
                        "boot #{boot_n} must recover to Mode::Auto (force_copy={force_copy}, ro={read_only_cancel})"
                    );
                    assert_eq!(fs::metadata(&exe).unwrap().nlink(), 1);
                    assert!(!tmp_path.exists());
                    let StateLoad::Loaded(st_boot) = load_state(&cfg_dir, &exe.to_string_lossy())
                    else {
                        panic!("journal unreadable on boot #{boot_n}");
                    };
                    assert!(st_boot.backup_tmp.is_none());
                    assert_eq!(st_boot.bad, bad_before);
                    assert_eq!(
                        fs::read(&unrelated_marker).unwrap(),
                        b"unrelated-cancel-marker"
                    );
                }
            }
        }
    }

    #[test]
    fn changed_device_number_and_older_version_backup_tmp_recover_to_auto() {
        // Fable R5 note 1: if a filesystem (e.g. btrfs) assigns a different
        // device number (`st_dev`) after reboot while a recorded backup_tmp
        // hard link or exact copy remains, boot MUST still reconcile it to
        // `Mode::Auto` while continuing to preserve:
        //  - unrelated files matching the filename pattern,
        //  - a different-inode file on the SAME device, and
        //  - wrong-content files even when `dev` differs!
        for force_copy in [false, true] {
            let (_tmp, home, exe) = setup_home();
            let bin_dir = exe.parent().unwrap();
            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let live_bytes = fs::read(&exe).unwrap();
            let live_sha = hex::encode(Sha256::digest(&live_bytes));
            let live_meta = fs::metadata(&exe).unwrap();
            let rec_name = "penatia-agent.prev.tmp-2222333344445555";
            let rec_path = bin_dir.join(rec_name);
            if force_copy {
                fs::write(&rec_path, &live_bytes).unwrap();
                fs::set_permissions(&rec_path, fs::Permissions::from_mode(0o700)).unwrap();
            } else {
                fs::hard_link(&exe, &rec_path).unwrap();
                assert_eq!(fs::metadata(&exe).unwrap().nlink(), 2);
            }
            let rmeta = fs::metadata(&rec_path).unwrap();
            let marker = bin_dir.join("penatia-agent.prev.tmp-0123456789abcdef");
            fs::write(&marker, b"keep-marker-dev-change").unwrap();

            let mut st =
                UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some(live_sha.clone()));
            st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
                .unwrap();
            st.backup_tmp = Some(BackupTempRecord {
                name: rec_name.into(),
                version: agent_version().to_string(),
                sha256: live_sha,
                size: live_bytes.len() as u32,
                // Simulate mount device-number change across reboot!
                dev: Some(live_meta.dev().wrapping_add(77)),
                ino: Some(rmeta.ino()),
            });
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
                true,
            )
            .unwrap();
            assert_eq!(
                u.mode,
                Mode::Auto,
                "changed-dev leftover backup_tmp must reconcile to Auto (force_copy={force_copy})"
            );
            assert!(!rec_path.exists());
            assert_eq!(fs::metadata(&exe).unwrap().nlink(), 1);
            assert_eq!(fs::read(&marker).unwrap(), b"keep-marker-dev-change");
            let StateLoad::Loaded(after) = load_state(&cfg_dir, &exe.to_string_lossy()) else {
                panic!("journal unreadable");
            };
            assert!(after.backup_tmp.is_none());
        }

        // Same-device DIFFERENT inode MUST still be preserved (Astra R5 check)!
        {
            let (_tmp, home, exe) = setup_home();
            let bin_dir = exe.parent().unwrap();
            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let live_bytes = fs::read(&exe).unwrap();
            let live_sha = hex::encode(Sha256::digest(&live_bytes));
            let live_meta = fs::metadata(&exe).unwrap();
            let rec_name = "penatia-agent.prev.tmp-6666777788889999";
            let rec_path = bin_dir.join(rec_name);
            fs::write(&rec_path, &live_bytes).unwrap();
            let rmeta = fs::metadata(&rec_path).unwrap();

            let mut st =
                UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some(live_sha.clone()));
            st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
                .unwrap();
            st.backup_tmp = Some(BackupTempRecord {
                name: rec_name.into(),
                version: agent_version().to_string(),
                sha256: live_sha,
                size: live_bytes.len() as u32,
                dev: Some(live_meta.dev()),
                ino: Some(rmeta.ino().wrapping_add(999)),
            });
            save_state(&cfg_dir, &st).unwrap();
            let _u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                ReleaseKeys::empty(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            assert!(
                rec_path.exists(),
                "same-device file with mismatched recorded inode MUST be preserved"
            );
        }

        // Fable R5 note 3: older-version `backup_tmp` (e.g. prep crash followed
        // by rollback) with exact recorded SHA-256 & size IS cleaned on boot!
        {
            let (_tmp, home, exe) = setup_home();
            let bin_dir = exe.parent().unwrap();
            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let live_bytes = fs::read(&exe).unwrap();
            let live_sha = hex::encode(Sha256::digest(&live_bytes));
            let older_bytes = make_valid_elf(192);
            let older_sha = hex::encode(Sha256::digest(&older_bytes));
            let rec_name = "penatia-agent.prev.tmp-abcdef0123456789";
            let rec_path = bin_dir.join(rec_name);
            fs::write(&rec_path, &older_bytes).unwrap();
            let ometa = fs::metadata(&rec_path).unwrap();

            let mut st = UpdateStateFile::empty(exe.to_string_lossy().into_owned(), Some(live_sha));
            st.charge_attempt(Version(9, 2, 0), Version(9, 1, 0), unix_now_secs())
                .unwrap();
            st.backup_tmp = Some(BackupTempRecord {
                name: rec_name.into(),
                version: "9.1.0".into(),
                sha256: older_sha,
                size: older_bytes.len() as u32,
                dev: Some(ometa.dev()),
                ino: Some(ometa.ino()),
            });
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
                true,
            )
            .unwrap();
            assert_eq!(u.mode, Mode::Auto);
            assert!(
                !rec_path.exists(),
                "verified older-version backup_tmp must be cleaned after rollback"
            );
            let StateLoad::Loaded(after) = load_state(&cfg_dir, &exe.to_string_lossy()) else {
                panic!("journal unreadable");
            };
            assert!(after.backup_tmp.is_none());
        }
    }

    #[test]
    fn start_background_prepare_persists_backup_tmp_before_creating_file() {
        // Fable R5 note 2: verifies that `start_background_prepare` durably
        // persists `backup_tmp` in `update-state.json` BEFORE `prepare_backup_tmp`
        // creates the temporary backup file on disk! Removing the pre-spawn
        // `st.backup_tmp = Some(...)` + `save_state` assignment MUST fail this test!
        let (_tmp, home, exe) = setup_home();
        let bin_dir = exe.parent().unwrap().to_path_buf();
        let cfg_path = home.join(".config/penatia-agent");
        let target = Target::current().unwrap();
        let signing = SigningKey::from_bytes(&[42u8; 32]);
        let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();

        let started_flag = home.join("selftest.started");
        let release_flag = home.join("selftest.release");
        let script = format!(
            "#!/bin/sh\n\
             touch '{}'\n\
             while [ ! -f '{}' ]; do sleep 0.02; done\n\
             printf 'penatia-agent 9.1.0 {}\\n'\n",
            started_flag.display(),
            release_flag.display(),
            target,
        );
        let payload = script.into_bytes();
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let m = Manifest::new(Version(9, 1, 0), target, payload.len() as u32, digest).unwrap();
        let signed = SignedRelease::sign(&signing, m);

        let mut u = Updater::boot_with_options(
            &home,
            &exe,
            Some(&exe),
            vec![],
            keys,
            None,
            Duration::from_secs(300),
            600,
            true,
        )
        .unwrap();
        assert_eq!(u.mode, Mode::Auto);

        let staging = StagingDir::open_in(&bin_dir).unwrap();
        let staged_name = StagingDir::partial_name(&digest);
        let staged_path = staging.path().join(&staged_name);
        fs::write(&staged_path, &payload).unwrap();
        fs::set_permissions(&staged_path, fs::Permissions::from_mode(0o600)).unwrap();
        let staged_file = File::open(&staged_path).unwrap();
        let smeta = staged_file.metadata().unwrap();
        let verified = VerifiedStaged {
            signed,
            staged_name,
            staged_file,
            image: ImageIdentity {
                sha256: hex::encode(digest),
                size: smeta.len(),
                dev: smeta.dev(),
                ino: smeta.ino(),
                nlink: smeta.nlink(),
            },
        };

        // Start Phase 2 preparation: self-test pauses at `started_flag`, BEFORE
        // `prepare_backup_tmp` creates any temporary backup file!
        u.start_background_prepare(verified);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !started_flag.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(started_flag.exists(), "self-test script did not start");

        // Fresh read of `update-state.json` MUST ALREADY contain `backup_tmp`
        // BEFORE the temp file exists on disk!
        let fresh_cfg = open_dir_nofollow_checked(&cfg_path, false, true).unwrap();
        let StateLoad::Loaded(mid_st) = load_state(&fresh_cfg, &exe.to_string_lossy()) else {
            panic!("journal must already be persisted before temp file creation");
        };
        let bt = mid_st
            .backup_tmp
            .as_ref()
            .expect("backup_tmp MUST be persisted BEFORE prepare_backup_tmp creates the file!");
        assert!(bt.dev.is_none() && bt.ino.is_none());
        let expected_tmp_path = bin_dir.join(&bt.name);
        assert!(
            !expected_tmp_path.exists(),
            "temp backup file must NOT exist yet while self-test is paused"
        );

        // Release self-test -> worker creates the exact recorded temp file and
        // `poll_worker` records its `(dev, ino)` in `update-state.json`!
        fs::write(&release_flag, b"go").unwrap();
        let poll_deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(u.worker, Some(WorkerJob::Ready(_))) && Instant::now() < poll_deadline {
            u.poll_worker();
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            matches!(u.worker, Some(WorkerJob::Ready(_))),
            "worker should finish preparing candidate"
        );
        assert!(
            expected_tmp_path.exists(),
            "worker must create the exact pre-recorded backup_tmp path"
        );
        let tmeta = fs::metadata(&expected_tmp_path).unwrap();
        let StateLoad::Loaded(done_st) = load_state(&fresh_cfg, &exe.to_string_lossy()) else {
            panic!("journal unreadable after prepare");
        };
        let done_bt = done_st.backup_tmp.as_ref().unwrap();
        assert_eq!(done_bt.name, bt.name);
        assert_eq!(done_bt.dev, Some(tmeta.dev()));
        assert_eq!(done_bt.ino, Some(tmeta.ino()));
    }

    #[test]
    fn reconciling_retained_backup_tmp_runs_off_thread_without_blocking_reports() {
        // R6-1: In-process retry after a failed cancellation retains a hard-link
        // `backup_tmp`. After permissions are restored and a later release is
        // offered, content verification runs strictly on the background
        // `update-reconcile` worker thread while `tick()` and regular host + Conol
        // reporting continue unblocked! Once the worker completes, `poll_worker`
        // finishes O(1) cleanup and proceeds cleanly into download/verify.
        let (_tmp, home, exe) = setup_home();
        let bin_dir = exe.parent().unwrap().to_path_buf();
        let cfg_path = home.join(".config/penatia-agent");
        let cfg_dir = open_dir_nofollow_checked(&cfg_path, false, true).unwrap();
        let target = Target::current().unwrap();
        let signing = SigningKey::from_bytes(&[43u8; 32]);
        let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();

        let payload_910 = make_valid_elf(256);
        let d910: [u8; 32] = Sha256::digest(&payload_910).into();
        let signed_910 = SignedRelease::sign(
            &signing,
            Manifest::new(Version(9, 1, 0), target, payload_910.len() as u32, d910).unwrap(),
        );

        let payload_920 = make_valid_elf(CHUNK_SIZE + 64);
        let d920: [u8; 32] = Sha256::digest(&payload_920).into();
        let signed_920 = SignedRelease::sign(
            &signing,
            Manifest::new(Version(9, 2, 0), target, payload_920.len() as u32, d920).unwrap(),
        );
        let offer_920 = ControlResponse::Offer(signed_920).encode().unwrap();

        let mut u = Updater::boot_with_options(
            &home,
            &exe,
            Some(&exe),
            vec![],
            keys,
            None,
            Duration::from_secs(300),
            600,
            true,
        )
        .unwrap();
        assert_eq!(u.mode, Mode::Auto);

        // Simulate a prepared hard-link backup_tmp whose cancellation failed on
        // a transiently read-only `install_dir`, then restore permissions.
        let ident = u.ident.clone().unwrap();
        let staging = StagingDir::open_in(&bin_dir).unwrap();
        let staged_910_name = StagingDir::partial_name(&d910);
        let staged_910_path = staging.path().join(&staged_910_name);
        fs::write(&staged_910_path, &payload_910).unwrap();
        fs::set_permissions(&staged_910_path, fs::Permissions::from_mode(0o700)).unwrap();
        let staged_910_file = File::open(&staged_910_path).unwrap();
        let staged_910_meta = staged_910_file.metadata().unwrap();

        let tmp_name = install::generate_backup_tmp_name();
        let dir_fd = open_dir_nofollow_checked(&bin_dir, false, false).unwrap();
        let backup = install::prepare_backup_tmp(
            &dir_fd,
            "penatia-agent",
            &tmp_name,
            &ident.image,
            agent_version(),
            false,
        )
        .unwrap();
        let tmp_path = bin_dir.join(&tmp_name);
        assert_eq!(fs::metadata(&exe).unwrap().nlink(), 2);

        let st = u.durable.as_mut().unwrap();
        st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
            .unwrap();
        st.backup_tmp = Some(BackupTempRecord {
            name: tmp_name.clone(),
            version: agent_version().to_string(),
            sha256: ident.image.sha256.clone(),
            size: ident.image.size as u32,
            dev: Some(backup.dev),
            ino: Some(backup.ino),
        });
        save_state(&cfg_dir, st).unwrap();

        u.active_offer = Some(signed_910.clone());
        u.worker = Some(WorkerJob::Ready(PreparedCandidate {
            signed: signed_910,
            staged_name: staged_910_name,
            _staged_file: staged_910_file,
            staged_dev: staged_910_meta.dev(),
            staged_ino: staged_910_meta.ino(),
            backup_tmp_name: tmp_name.clone(),
            _backup_tmp_file: backup.file,
            backup_tmp_dev: backup.dev,
            backup_tmp_ino: backup.ino,
            backup_meta: backup.meta,
            job_id: 1,
        }));

        fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o500)).unwrap();
        u.cancel_transfer_and_join(true);
        assert!(tmp_path.exists());
        assert!(u.durable.as_ref().unwrap().backup_tmp.is_some());
        fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).unwrap();

        // Install bounded pause gate keyed to `tmp_name` on the background reconciliation worker!
        let gate = ReconcilePauseGate::new();
        let _gate_guard = ReconcileGateGuard(Arc::clone(&gate));
        RECONCILE_PAUSE_HOOKS
            .lock()
            .unwrap()
            .insert(tmp_name.clone(), Arc::clone(&gate));

        let p920 = payload_920.clone();
        let (gw, server) = scripted_session(move |r, k, nonces| {
            let mut seq = 1u32;
            let _ = read_line(r); // metadata
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            seq += 1;
            let req = read_line(r); // check -> offer 9.2.0
            assert!(req.contains("au1 check"), "{req}");
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, &offer_920)).unwrap();
            seq += 1;
            // Regular host + Conol report MUST arrive while reconciliation worker is paused!
            let host_line = read_line(r);
            assert!(host_line.contains(r#""cpu""#), "{host_line}");
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            seq += 1;
            let conol_line = read_line(r);
            assert!(conol_line.contains(r#""conol""#), "{conol_line}");
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            seq += 1;
            // After worker finishes, updater transitions to Downloading, sends metadata +
            // status-transition check (refreshing grant!), then fetches chunk 0 -> busy!
            let meta2 = read_line(r);
            assert!(meta2.contains(r#""downloading""#), "{meta2}");
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            seq += 1;
            let check2 = read_line(r);
            assert!(
                check2.contains("au1 check") && check2.contains("downloading"),
                "{check2}"
            );
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, &offer_920)).unwrap();
            seq += 1;
            let get0 = read_line(r);
            assert!(get0.ends_with(" 0"), "{get0}");
            let d0 = ControlResponse::Data {
                offset: 0,
                bytes: p920[..CHUNK_SIZE].to_vec(),
            }
            .encode()
            .unwrap();
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, &d0)).unwrap();
            seq += 1;
            let get1 = read_line(r);
            assert!(get1.contains("au1 get"), "{get1}");
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, "au1 busy")).unwrap();
        });

        let mut s = gw.connect().unwrap();
        s.hello().unwrap();
        // Tick #1 receives Offer 9.2.0 and spawns `WorkerJob::ReconcilingBackupTmp`
        // WITHOUT hashing or downloading on the report thread!
        u.tick(&mut s, Instant::now()).unwrap();
        assert!(
            gate.wait_entered(Duration::from_secs(5)),
            "reconciliation worker did not start within 5 s"
        );
        assert!(matches!(
            u.worker,
            Some(WorkerJob::ReconcilingBackupTmp { .. })
        ));
        assert!(u.download.is_none());
        let recorded_tid = gate.tid.lock().unwrap().unwrap();
        assert_ne!(
            recorded_tid,
            std::thread::current().id(),
            "backup_tmp reconciliation MUST execute off the report thread!"
        );

        // While worker is STILL paused, tick() returns immediately and normal
        // host + Conol reporting succeeds unblocked!
        let t0 = Instant::now();
        u.tick(&mut s, Instant::now()).unwrap();
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "tick must stay non-blocking while reconciliation worker runs"
        );
        let conol = r#"{"conol":{"v":1,"e":[["prod","offline"],null,null]}}"#;
        assert_eq!(
            s.report(r#"{"cpu":1}"#, Some(conol)).unwrap(),
            Reply::Accepted
        );

        // Release worker, let it complete off-thread, then tick() finishes O(1)
        // unlink + sync + clears record and proceeds cleanly into download!
        gate.release();
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while u.durable.as_ref().unwrap().backup_tmp.is_some() && Instant::now() < wait_deadline {
            u.tick(&mut s, Instant::now()).unwrap();
            thread::sleep(Duration::from_millis(10));
        }
        server.join().unwrap();
        assert!(!tmp_path.exists());
        assert_eq!(fs::metadata(&exe).unwrap().nlink(), 1);
        let StateLoad::Loaded(after) = load_state(&cfg_dir, &exe.to_string_lossy()) else {
            panic!("journal unreadable");
        };
        assert!(after.backup_tmp.is_none());
    }

    #[test]
    fn unverifiable_older_partial_and_foreign_backup_tmp_clear_record_before_download() {
        // Fable R6 follow-up A + Astra R6 non-blocking:
        //  (a) partial copy from another version -> preserved untouched on disk,
        //      stale record dropped BEFORE downloading, update proceeds!
        //  (b) foreign file with changed `dev`, SAME length, DIFFERENT bytes ->
        //      preserved untouched on disk, stale record dropped BEFORE downloading,
        //      update proceeds!
        //  (c) genuine unresolved I/O error (read-only install_dir with our real
        //      hard link) -> record RETAINED, update deferred with ZERO chunks downloaded!
        let target = Target::current().unwrap();
        let signing = SigningKey::from_bytes(&[44u8; 32]);
        let payload = make_valid_elf(CHUNK_SIZE + 32);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let signed = SignedRelease::sign(
            &signing,
            Manifest::new(Version(9, 2, 0), target, payload.len() as u32, digest).unwrap(),
        );

        // (a) Partial copy from another version (9.1.0, recorded size 256, 80 bytes on disk).
        {
            let (_tmp, home, exe) = setup_home();
            let bin_dir = exe.parent().unwrap();
            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            let rec_name = "penatia-agent.prev.tmp-1234123412341234";
            let rec_path = bin_dir.join(rec_name);
            let partial_bytes = vec![0x42u8; 80];
            fs::write(&rec_path, &partial_bytes).unwrap();
            let st = u.durable.as_mut().unwrap();
            st.charge_attempt(Version(9, 1, 0), Version(9, 0, 0), unix_now_secs())
                .unwrap();
            st.backup_tmp = Some(BackupTempRecord {
                name: rec_name.into(),
                version: "9.1.0".into(),
                sha256: "b".repeat(64),
                size: 256,
                dev: None,
                ino: None,
            });
            save_state(&cfg_dir, st).unwrap();

            u.handle_offer(signed.clone());
            assert!(matches!(
                u.worker,
                Some(WorkerJob::ReconcilingBackupTmp { .. })
            ));
            let deadline = Instant::now() + Duration::from_secs(5);
            while u.download.is_none() && Instant::now() < deadline {
                u.poll_worker();
                thread::sleep(Duration::from_millis(10));
            }
            assert!(
                u.download.is_some(),
                "older-version partial copy must clear stale record and start download"
            );
            assert_eq!(
                fs::read(&rec_path).unwrap(),
                partial_bytes,
                "unverifiable older-version partial file MUST be preserved untouched"
            );
            let StateLoad::Loaded(after) = load_state(&cfg_dir, &exe.to_string_lossy()) else {
                panic!("journal unreadable");
            };
            assert!(after.backup_tmp.is_none());
        }

        // (b) Foreign file with changed `dev`, SAME length as live, DIFFERENT bytes!
        {
            let (_tmp, home, exe) = setup_home();
            let bin_dir = exe.parent().unwrap();
            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            let live_meta = fs::metadata(&exe).unwrap();
            let live_bytes = fs::read(&exe).unwrap();
            let live_sha = hex::encode(Sha256::digest(&live_bytes));
            let rec_name = "penatia-agent.prev.tmp-5678567856785678";
            let rec_path = bin_dir.join(rec_name);
            let foreign_same_len = vec![0x99u8; live_bytes.len()];
            fs::write(&rec_path, &foreign_same_len).unwrap();
            let fmeta = fs::metadata(&rec_path).unwrap();

            let st = u.durable.as_mut().unwrap();
            st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
                .unwrap();
            st.backup_tmp = Some(BackupTempRecord {
                name: rec_name.into(),
                version: agent_version().to_string(),
                sha256: live_sha,
                size: live_bytes.len() as u32,
                dev: Some(live_meta.dev().wrapping_add(99)),
                ino: Some(fmeta.ino()),
            });
            save_state(&cfg_dir, st).unwrap();

            u.handle_offer(signed.clone());
            assert!(matches!(
                u.worker,
                Some(WorkerJob::ReconcilingBackupTmp { .. })
            ));
            let deadline = Instant::now() + Duration::from_secs(5);
            while u.download.is_none() && Instant::now() < deadline {
                u.poll_worker();
                thread::sleep(Duration::from_millis(10));
            }
            assert!(
                u.download.is_some(),
                "changed-dev foreign same-length file must drop stale record and start download"
            );
            assert_eq!(
                fs::read(&rec_path).unwrap(),
                foreign_same_len,
                "foreign file MUST be preserved untouched on disk"
            );
            let StateLoad::Loaded(after) = load_state(&cfg_dir, &exe.to_string_lossy()) else {
                panic!("journal unreadable");
            };
            assert!(after.backup_tmp.is_none());
        }

        // (c) Real unresolved hard-link on read-only install_dir: MUST retain record
        //     and refuse BEFORE downloading a single byte!
        {
            let (_tmp, home, exe) = setup_home();
            let bin_dir = exe.parent().unwrap().to_path_buf();
            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            let ident = u.ident.clone().unwrap();
            let rec_name = "penatia-agent.prev.tmp-9090909090909090";
            let rec_path = bin_dir.join(rec_name);
            fs::hard_link(&exe, &rec_path).unwrap();
            let rmeta = fs::metadata(&rec_path).unwrap();
            let st = u.durable.as_mut().unwrap();
            st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
                .unwrap();
            st.backup_tmp = Some(BackupTempRecord {
                name: rec_name.into(),
                version: agent_version().to_string(),
                sha256: ident.image.sha256.clone(),
                size: ident.image.size as u32,
                dev: Some(rmeta.dev()),
                ino: Some(rmeta.ino()),
            });
            save_state(&cfg_dir, st).unwrap();

            fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o500)).unwrap();
            u.handle_offer(signed);
            let deadline = Instant::now() + Duration::from_secs(5);
            while u.worker.is_some() && Instant::now() < deadline {
                u.poll_worker();
                thread::sleep(Duration::from_millis(10));
            }
            fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                u.download.is_none(),
                "unresolved read-only temp link must fail BEFORE starting download"
            );
            assert_eq!(u.state, UpdateState::Failed);
            assert_eq!(u.code, Some(ReasonCode::Io));
            assert!(rec_path.exists());
            let StateLoad::Loaded(after) = load_state(&cfg_dir, &exe.to_string_lossy()) else {
                panic!("journal unreadable");
            };
            assert_eq!(
                after.backup_tmp.as_ref().map(|b| b.name.as_str()),
                Some(rec_name),
                "transient unlink failure MUST retain backup_tmp record"
            );
        }
    }

    #[test]
    fn start_background_prepare_refuses_to_overwrite_unresolved_backup_tmp() {
        // Fable R6 follow-up B (guard 1): calling `start_background_prepare` while
        // `st.backup_tmp` is STILL `Some` MUST refuse without overwriting the
        // existing record, without charging a new attempt, and without spawning a
        // preparation worker! Removing the guard MUST fail this test!
        let (_tmp, home, exe) = setup_home();
        let bin_dir = exe.parent().unwrap();
        let cfg_dir =
            open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true).unwrap();
        let target = Target::current().unwrap();
        let signing = SigningKey::from_bytes(&[45u8; 32]);
        let payload = make_valid_elf(256);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let signed = SignedRelease::sign(
            &signing,
            Manifest::new(Version(9, 2, 0), target, payload.len() as u32, digest).unwrap(),
        );

        let mut u = Updater::boot_with_options(
            &home,
            &exe,
            Some(&exe),
            vec![],
            ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap(),
            None,
            Duration::from_secs(300),
            600,
            true,
        )
        .unwrap();
        let ident = u.ident.clone().unwrap();
        let existing_rec = BackupTempRecord {
            name: "penatia-agent.prev.tmp-fedcba9876543210".into(),
            version: agent_version().to_string(),
            sha256: ident.image.sha256.clone(),
            size: ident.image.size as u32,
            dev: Some(ident.image.dev),
            ino: Some(ident.image.ino),
        };
        let st = u.durable.as_mut().unwrap();
        st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
            .unwrap();
        let bad_before = st.bad.clone();
        st.backup_tmp = Some(existing_rec.clone());
        save_state(&cfg_dir, st).unwrap();

        let staging = StagingDir::open_in(bin_dir).unwrap();
        let staged_name = StagingDir::partial_name(&digest);
        let staged_path = staging.path().join(&staged_name);
        fs::write(&staged_path, &payload).unwrap();
        fs::set_permissions(&staged_path, fs::Permissions::from_mode(0o600)).unwrap();
        let staged_file = File::open(&staged_path).unwrap();
        let smeta = staged_file.metadata().unwrap();
        let verified = VerifiedStaged {
            signed,
            staged_name,
            staged_file,
            image: ImageIdentity {
                sha256: hex::encode(digest),
                size: smeta.len(),
                dev: smeta.dev(),
                ino: smeta.ino(),
                nlink: smeta.nlink(),
            },
        };

        u.start_background_prepare(verified);

        assert!(
            u.worker.is_none(),
            "must NOT spawn prepare worker when unresolved backup_tmp exists"
        );
        assert_eq!(u.state, UpdateState::Failed);
        assert_eq!(u.code, Some(ReasonCode::Io));
        let StateLoad::Loaded(after) = load_state(&cfg_dir, &exe.to_string_lossy()) else {
            panic!("journal unreadable");
        };
        assert_eq!(
            after.backup_tmp.as_ref(),
            Some(&existing_rec),
            "start_background_prepare MUST NOT overwrite an unresolved backup_tmp record"
        );
        assert_eq!(
            after.bad, bad_before,
            "refused prepare MUST NOT charge an attempt for 9.2.0"
        );
    }

    #[test]
    fn failed_preparation_clears_or_retains_backup_tmp_based_on_cleanup() {
        // Fable R6 follow-up B (guard 2):
        //  (a) When Phase 2 preparation fails before creating the temp file (e.g.
        //      failing `--self-test`), `poll_worker` MUST clear `st.backup_tmp` on
        //      disk after confirming absence + dir sync! Removing that cleanup
        //      from `Done::Prepared(Err)` MUST fail this test!
        //  (b) When Phase 2 preparation fails while a real recorded temp link
        //      cannot be deleted (read-only install_dir), `poll_worker` MUST
        //      retain `st.backup_tmp` while still saving failure cooldown!
        let target = Target::current().unwrap();
        let signing = SigningKey::from_bytes(&[46u8; 32]);

        // (a) Failing `--self-test` -> `Done::Prepared(Err(Selftest))` clears `backup_tmp`!
        {
            let (_tmp, home, exe) = setup_home();
            let bin_dir = exe.parent().unwrap();
            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let bad_script = b"#!/bin/sh\nexit 1\n".to_vec();
            let digest: [u8; 32] = Sha256::digest(&bad_script).into();
            let signed = SignedRelease::sign(
                &signing,
                Manifest::new(Version(9, 1, 0), target, bad_script.len() as u32, digest).unwrap(),
            );
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            let staging = StagingDir::open_in(bin_dir).unwrap();
            let staged_name = StagingDir::partial_name(&digest);
            let staged_path = staging.path().join(&staged_name);
            fs::write(&staged_path, &bad_script).unwrap();
            fs::set_permissions(&staged_path, fs::Permissions::from_mode(0o600)).unwrap();
            let staged_file = File::open(&staged_path).unwrap();
            let smeta = staged_file.metadata().unwrap();
            let verified = VerifiedStaged {
                signed,
                staged_name,
                staged_file,
                image: ImageIdentity {
                    sha256: hex::encode(digest),
                    size: smeta.len(),
                    dev: smeta.dev(),
                    ino: smeta.ino(),
                    nlink: smeta.nlink(),
                },
            };

            u.start_background_prepare(verified);
            let deadline = Instant::now() + Duration::from_secs(5);
            while u.worker.is_some() && Instant::now() < deadline {
                u.poll_worker();
                thread::sleep(Duration::from_millis(15));
            }
            assert_eq!(u.state, UpdateState::Failed);
            assert_eq!(u.code, Some(ReasonCode::Selftest));
            let StateLoad::Loaded(after) = load_state(&cfg_dir, &exe.to_string_lossy()) else {
                panic!("journal unreadable");
            };
            assert!(
                after.backup_tmp.is_none(),
                "failed preparation with absent temp file MUST clear backup_tmp on disk"
            );
            assert!(after.is_suppressed(Version(9, 1, 0), unix_now_secs()));
        }

        // (b) Failed preparation with un-deletable temp hard link (read-only dir)
        //     MUST RETAIN `backup_tmp` while saving failure cooldown!
        {
            let (_tmp, home, exe) = setup_home();
            let bin_dir = exe.parent().unwrap().to_path_buf();
            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let payload = make_valid_elf(128);
            let digest: [u8; 32] = Sha256::digest(&payload).into();
            let signed = SignedRelease::sign(
                &signing,
                Manifest::new(Version(9, 1, 0), target, payload.len() as u32, digest).unwrap(),
            );
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            let ident = u.ident.clone().unwrap();
            let rec_name = "penatia-agent.prev.tmp-abababababababab";
            let rec_path = bin_dir.join(rec_name);
            fs::hard_link(&exe, &rec_path).unwrap();
            let st = u.durable.as_mut().unwrap();
            let earlier = unix_now_secs() - 3600;
            st.charge_attempt(Version(9, 1, 0), agent_version(), earlier)
                .unwrap();
            let before_until = st.bad.iter().find(|b| b.version == "9.1.0").unwrap().until;
            st.backup_tmp = Some(BackupTempRecord {
                name: rec_name.into(),
                version: agent_version().to_string(),
                sha256: ident.image.sha256.clone(),
                size: ident.image.size as u32,
                dev: None,
                ino: None,
            });
            save_state(&cfg_dir, st).unwrap();

            let (tx, rx) = mpsc::channel();
            tx.send(Err(ReasonCode::Io)).unwrap();
            u.worker = Some(WorkerJob::Preparing {
                signed,
                job_id: 1,
                cancel: Arc::new(AtomicBool::new(false)),
                handle: None,
                rx,
            });
            fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o500)).unwrap();
            u.poll_worker();
            fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).unwrap();

            assert_eq!(u.state, UpdateState::Failed);
            assert_eq!(u.code, Some(ReasonCode::Io));
            assert!(rec_path.exists());
            let StateLoad::Loaded(after) = load_state(&cfg_dir, &exe.to_string_lossy()) else {
                panic!("journal unreadable");
            };
            assert_eq!(
                after.backup_tmp.as_ref().map(|b| b.name.as_str()),
                Some(rec_name),
                "failed preparation with un-deletable temp file MUST retain backup_tmp"
            );
            let bad_entry = after
                .bad
                .iter()
                .find(|b| b.version == "9.1.0")
                .expect("bad entry for 9.1.0 must exist");
            assert_eq!(
                bad_entry.attempts, 1,
                "attempt count must remain fixed at 1"
            );
            assert!(
                bad_entry.until > before_until,
                "failure cooldown deadline must advance on failed preparation ({} <= {})",
                bad_entry.until,
                before_until
            );
        }
    }

    #[test]
    fn reconcile_comparison_read_fault_retains_record_defers_download_and_recovers() {
        // R7-1 + Fable R7 notes 1–3: Inject a real one-shot `EIO` read fault
        // during comparison in ALL THREE content-comparison branches of
        // `inspect_recorded_backup_tmp` through the production
        // `handle_offer` -> `WorkerJob::ReconcilingBackupTmp` -> `poll_worker`
        // pipeline:
        //   1. Current-version prefix copy without `(dev, ino)` metadata
        //   2. Changed-device exact copy (`dev != live.dev`)
        //   3. Complete older-version copy (`version = "9.1.0"`)
        // In each case:
        //   - On the faulted attempt: `ReconcileTmpOutcome::IoError` retains the
        //     EXACT `backup_tmp` record, leaves `bad` history unchanged, creates
        //     NO download job, sets `Failed(Io)`, and preserves the file!
        //   - On retry once the one-shot fault clears: the verified file is
        //     removed, `backup_tmp` is cleared, and download proceeds cleanly!
        // Also verifies chunked cancellation aborts `inspect_recorded_backup_tmp`
        // with `IoError` and preserves `backup_tmp`!
        let target = Target::current().unwrap();
        let signing = SigningKey::from_bytes(&[47u8; 32]);
        let payload = make_valid_elf(CHUNK_SIZE + 32);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let signed = SignedRelease::sign(
            &signing,
            Manifest::new(Version(9, 2, 0), target, payload.len() as u32, digest).unwrap(),
        );

        #[derive(Clone, Copy)]
        enum Case {
            CurrentPrefixNoIno,
            ChangedDevExactCopy,
            OlderVersionCompleteCopy,
        }

        for case in [
            Case::CurrentPrefixNoIno,
            Case::ChangedDevExactCopy,
            Case::OlderVersionCompleteCopy,
        ] {
            let (_tmp, home, exe) = setup_home();
            let bin_dir = exe.parent().unwrap();
            let cfg_dir =
                open_dir_nofollow_checked(&home.join(".config/penatia-agent"), false, true)
                    .unwrap();
            let mut u = Updater::boot_with_options(
                &home,
                &exe,
                Some(&exe),
                vec![],
                ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap(),
                None,
                Duration::from_secs(300),
                600,
                true,
            )
            .unwrap();
            let live_bytes = fs::read(&exe).unwrap();
            let live_sha = hex::encode(Sha256::digest(&live_bytes));
            let live_meta = fs::metadata(&exe).unwrap();

            let (rec_name, rec, file_bytes) = match case {
                Case::CurrentPrefixNoIno => {
                    let prefix = live_bytes[..live_bytes.len() / 2].to_vec();
                    let name = "penatia-agent.prev.tmp-1010101010101010".to_owned();
                    let r = BackupTempRecord {
                        name: name.clone(),
                        version: agent_version().to_string(),
                        sha256: live_sha.clone(),
                        size: live_bytes.len() as u32,
                        dev: None,
                        ino: None,
                    };
                    (name, r, prefix)
                }
                Case::ChangedDevExactCopy => {
                    let name = "penatia-agent.prev.tmp-2020202020202020".to_owned();
                    let r = BackupTempRecord {
                        name: name.clone(),
                        version: agent_version().to_string(),
                        sha256: live_sha.clone(),
                        size: live_bytes.len() as u32,
                        dev: Some(live_meta.dev().wrapping_add(77)),
                        ino: Some(0), // filled after file creation
                    };
                    (name, r, live_bytes.clone())
                }
                Case::OlderVersionCompleteCopy => {
                    let older = make_valid_elf(192);
                    let older_sha = hex::encode(Sha256::digest(&older));
                    let name = "penatia-agent.prev.tmp-3030303030303030".to_owned();
                    let r = BackupTempRecord {
                        name: name.clone(),
                        version: "9.1.0".into(),
                        sha256: older_sha,
                        size: older.len() as u32,
                        dev: Some(live_meta.dev()),
                        ino: Some(0), // filled after file creation
                    };
                    (name, r, older)
                }
            };
            let rec_path = bin_dir.join(&rec_name);
            fs::write(&rec_path, &file_bytes).unwrap();
            let tmeta = fs::metadata(&rec_path).unwrap();
            let mut rec = rec;
            if rec.ino == Some(0) {
                rec.ino = Some(tmeta.ino());
            }

            let st = u.durable.as_mut().unwrap();
            st.charge_attempt(Version(9, 1, 0), agent_version(), unix_now_secs())
                .unwrap();
            let bad_before = st.bad.clone();
            st.backup_tmp = Some(rec.clone());
            save_state(&cfg_dir, st).unwrap();

            // Inject one-shot EIO on the comparison read of `rec_path`!
            install::inject_one_shot_tmp_read_fault(tmeta.dev(), tmeta.ino());
            u.handle_offer(signed.clone());
            assert!(matches!(
                u.worker,
                Some(WorkerJob::ReconcilingBackupTmp { .. })
            ));
            let deadline = Instant::now() + Duration::from_secs(5);
            while u.worker.is_some() && Instant::now() < deadline {
                u.poll_worker();
                thread::sleep(Duration::from_millis(10));
            }

            // Faulted attempt MUST retain the exact record, keep history unchanged,
            // leave the file intact, report Failed(Io), and start NO download!
            assert!(
                u.download.is_none(),
                "comparison read fault MUST NOT start a download"
            );
            assert_eq!(u.state, UpdateState::Failed);
            assert_eq!(u.code, Some(ReasonCode::Io));
            assert!(rec_path.exists());
            let StateLoad::Loaded(after_fault) = load_state(&cfg_dir, &exe.to_string_lossy())
            else {
                panic!("journal unreadable after comparison fault");
            };
            assert_eq!(
                after_fault.backup_tmp.as_ref(),
                Some(&rec),
                "comparison read fault MUST retain exact backup_tmp record!"
            );
            assert_eq!(after_fault.bad, bad_before);

            // Verify chunked cancellation also returns IoError without dropping record!
            let cancelled = AtomicBool::new(true);
            assert_eq!(
                inspect_recorded_backup_tmp(
                    bin_dir,
                    "penatia-agent",
                    Some(&live_sha),
                    &rec,
                    agent_version(),
                    &cancelled,
                ),
                ReconcileTmpOutcome::IoError(ReasonCode::Io)
            );

            // Retry once the one-shot fault has cleared -> verified file removed,
            // record cleared, and download starts cleanly!
            u.handle_offer(signed.clone());
            let retry_deadline = Instant::now() + Duration::from_secs(5);
            while u.download.is_none() && Instant::now() < retry_deadline {
                u.poll_worker();
                thread::sleep(Duration::from_millis(10));
            }
            assert!(
                u.download.is_some(),
                "retry after transient comparison fault must clear record and start download"
            );
            assert!(!rec_path.exists());
            let StateLoad::Loaded(after_retry) = load_state(&cfg_dir, &exe.to_string_lossy())
            else {
                panic!("journal unreadable after retry");
            };
            assert!(after_retry.backup_tmp.is_none());
            assert_eq!(after_retry.bad, bad_before);
        }
    }

    #[test]
    fn check_error_until_suppresses_status_transition_checks_during_backoff() {
        // Fable R3 note 5: removing `check_error_until` MUST fail this test!
        let (_tmp, home, exe) = setup_home();
        let mut u = Updater::boot_with_options(
            &home,
            &exe,
            Some(&exe),
            vec![],
            ReleaseKeys::empty(),
            None,
            Duration::from_secs(300),
            600,
            true,
        )
        .unwrap();
        u.note_check_reported();
        // Mutate state so `needs_status_check()` WOULD normally fire immediately.
        u.state = UpdateState::Failed;
        u.code = Some(ReasonCode::Io);
        assert!(u.needs_status_check());
        // After a control exchange error, `check_error_until` MUST suppress
        // immediate status-transition checks until backoff elapses!
        u.schedule_error_backoff();
        assert!(
            !u.needs_status_check(),
            "check_error_until must suppress status-transition check loops during error backoff"
        );
    }

    #[test]
    fn busy_during_refresh_preserves_partial_and_resumes_at_exact_offset() {
        // R2-7: periodic/transition refresh returning Busy pauses download,
        // preserves partial bytes on disk, backs off, and resumes at exact offset
        // after fresh authorization!
        let (_tmp, home, exe) = setup_home();
        let signing = SigningKey::from_bytes(&[12u8; 32]);
        let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
        let target = Target::current().unwrap();
        let payload = make_valid_elf(CHUNK_SIZE * 3 + 40);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let m = Manifest::new(Version(9, 0, 6), target, payload.len() as u32, digest).unwrap();
        let signed = SignedRelease::sign(&signing, m);
        let offer_s = ControlResponse::Offer(signed.clone()).encode().unwrap();

        // Session 1: fetch 1 chunk, then pause at cutoff.
        let p1 = payload.clone();
        let offer1 = offer_s.clone();
        let (gw1, srv1) = scripted_session(move |r, k, nonces| {
            let _ = read_line(r);
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
            let _ = read_line(r);
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, &offer1)).unwrap();
            let _ = read_line(r);
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 3, ".")).unwrap();
            let get0 = read_line(r);
            assert!(get0.ends_with(" 0"), "{get0}");
            // Sleep past the remaining CHUNK_CUTOFF window (1500 ms headroom +
            // 1650 ms sleep > 4000 ms cutoff) so chunk 0 ALWAYS finishes cleanly
            // even under heavy CI CPU load and the loop exits after chunk 0!
            thread::sleep(Duration::from_millis(1650));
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
            keys,
            None,
            Duration::from_secs(300),
            600,
            true,
        )
        .unwrap();
        let mut s1 = gw1.connect().unwrap();
        s1.hello().unwrap();
        // Leave 1500 ms headroom before the 4000 ms CHUNK_CUTOFF (Fable R4 note 2).
        u.tick(&mut s1, Instant::now() - Duration::from_millis(2500))
            .unwrap();
        srv1.join().unwrap();
        assert_eq!(u.download.as_ref().unwrap().offset(), CHUNK_SIZE as u32);

        // Now force a status-only refresh check that returns `au1 busy`.
        let (gw2, srv2) = scripted_session(move |r, k, nonces| {
            let _ = read_line(r); // metadata
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
            let req = read_line(r);
            assert!(req.contains("au1 check"), "{req}");
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, "au1 busy")).unwrap();
        });
        u.last_metadata_sent = None;
        u.last_check_reported = Some((
            UpdateState::Idle,
            None,
            None,
            Instant::now() - Duration::from_secs(600),
        ));
        let mut s2 = gw2.connect().unwrap();
        s2.hello().unwrap();
        u.tick(&mut s2, Instant::now()).unwrap();
        srv2.join().unwrap();
        // Download paused (no immediate au1 get!), backoff scheduled, partial preserved on disk!
        assert!(u.download.is_none());
        let staging = StagingDir::open_existing_in(exe.parent().unwrap()).unwrap();
        let partial_path = staging.path().join(StagingDir::partial_name(&digest));
        assert_eq!(
            fs::metadata(&partial_path).unwrap().len(),
            CHUNK_SIZE as u64
        );

        // After backoff expires, a fresh check returning Offer resumes at exact offset CHUNK_SIZE!
        u.next_check_at = Instant::now() - Duration::from_secs(1);
        let resumed_offset = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let off_flag = Arc::clone(&resumed_offset);
        let offer3 = offer_s;
        let (gw3, srv3) = scripted_session(move |r, k, nonces| {
            let _ = read_line(r); // metadata
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 1, ".")).unwrap();
            let _ = read_line(r); // check
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 2, &offer3)).unwrap();
            let get_line = read_line(r);
            if let Some(off) = get_line
                .split_whitespace()
                .last()
                .and_then(|s| s.parse().ok())
            {
                off_flag.store(off, Ordering::SeqCst);
            }
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', 3, "au1 busy")).unwrap();
        });
        u.last_metadata_sent = None;
        let mut s3 = gw3.connect().unwrap();
        s3.hello().unwrap();
        u.tick(&mut s3, Instant::now()).unwrap();
        srv3.join().unwrap();
        assert_eq!(resumed_offset.load(Ordering::SeqCst), CHUNK_SIZE as u32);
    }

    #[test]
    fn slow_block_reply_exceeding_cycle_budget_does_not_drop_session() {
        // R2-8: an `au1 get` admitted before the 4s cutoff whose reply arrives
        // 2.6 s later (past the 6 s cycle_deadline!) MUST still complete cleanly
        // without tearing down the session, and host+Conol reports continue.
        let (_tmp, home, exe) = setup_home();
        let signing = SigningKey::from_bytes(&[13u8; 32]);
        let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
        let target = Target::current().unwrap();
        let payload = make_valid_elf(CHUNK_SIZE * 2 + 10);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let m = Manifest::new(Version(9, 0, 7), target, payload.len() as u32, digest).unwrap();
        let signed = SignedRelease::sign(&signing, m);
        let offer_s = ControlResponse::Offer(signed).encode().unwrap();
        let p_clone = payload.clone();

        let (gw, server) = scripted_session(move |r, k, nonces| {
            let mut seq = 1u32;
            let _ = read_line(r); // metadata
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            seq += 1;
            let _ = read_line(r); // check
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, &offer_s)).unwrap();
            seq += 1;
            let _ = read_line(r); // downloading metadata
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            seq += 1;
            let _ = read_line(r); // au1 get 0
            // Delay 3.2 s with 1.0 s headroom before CHUNK_CUTOFF -> finishes at
            // ~6.2 s, safely past the 6 s REPORT_BUDGET even under heavy load!
            thread::sleep(Duration::from_millis(3200));
            let d0 = ControlResponse::Data {
                offset: 0,
                bytes: p_clone[..CHUNK_SIZE].to_vec(),
            }
            .encode()
            .unwrap();
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, &d0)).unwrap();
            seq += 1;
            // Session must remain alive for the next host + Conol report!
            let host_line = read_line(r);
            assert!(host_line.contains(r#""cpu""#));
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
            seq += 1;
            let conol_line = read_line(r);
            assert!(conol_line.contains(r#""conol""#));
            writeln!(r.get_mut(), "{}", sign_p1(k, nonces, 'G', seq, ".")).unwrap();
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
            true,
        )
        .unwrap();
        let mut s = gw.connect().unwrap();
        s.hello().unwrap();
        let fake_start = Instant::now() - Duration::from_millis(3000);
        u.tick(&mut s, fake_start).unwrap();
        assert_eq!(u.download.as_ref().unwrap().offset(), CHUNK_SIZE as u32);
        let conol = r#"{"conol":{"v":1,"e":[["prod","offline"],null,null]}}"#;
        assert_eq!(
            s.report(r#"{"cpu":1}"#, Some(conol)).unwrap(),
            Reply::Accepted
        );
        server.join().unwrap();
    }
}
