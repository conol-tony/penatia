//! One outbound, read-only device per computer.
mod agents;
mod collect;
#[cfg(unix)]
mod conol;
mod drive_health;
mod gpu;
mod protocol;
mod run;
#[cfg(unix)]
mod update;
#[cfg(windows)]
#[path = "update_windows.rs"]
mod update;
#[cfg(all(test, not(windows)))]
mod update_windows;
#[cfg(windows)]
mod windows;

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use collect::Collector;
#[cfg(unix)]
use conol::Readers;
#[cfg(windows)]
type Readers = ();
use penatia_plugin_host_monitor::Report;
use protocol::{Address, Gateway, Reply};
use update::{TickAction, Updater};

const INTERVAL: Duration = Duration::from_secs(6);

fn readers() -> Option<Readers> {
    #[cfg(unix)]
    return std::env::home_dir().as_deref().and_then(Readers::load);
    #[cfg(windows)]
    None
}

fn private_file() -> OpenOptions {
    #[cfg(unix)]
    {
        let mut options = OpenOptions::new();
        options.mode(0o600);
        options
    }
    #[cfg(windows)]
    OpenOptions::new()
}

fn enroll(path: &Path, target: Option<&Address>) -> Result<Gateway> {
    match fs::File::open(path) {
        Ok(file) => {
            #[cfg(unix)]
            ensure!(
                file.metadata()?.permissions().mode() & 0o077 == 0,
                "Set permissions to 0600 on {}",
                path.display()
            );
            let mut saved: Gateway = serde_json::from_reader(file)?;
            ensure!(saved.valid(), "Invalid gateway file");
            if let Some(address) = target {
                saved.route(address);
            }
            Ok(saved)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let gateway = protocol::discover(target)?;
            let tmp = path.with_extension(format!("{}.tmp", gateway.id));
            let mut file = private_file().write(true).create_new(true).open(&tmp)?;
            file.write_all(&serde_json::to_vec(&gateway)?)?;
            file.sync_all()?;
            fs::rename(tmp, path)?;
            if let Some(parent) = path.parent()
                && let Ok(dir_fd) = fs::File::open(parent)
            {
                let _ = dir_fd.sync_all();
            }
            Ok(gateway)
        }
        Err(e) => Err(e.into()),
    }
}

fn sample(
    collector: &mut Collector,
    readers: &mut Option<Readers>,
) -> Result<(String, Option<String>)> {
    #[cfg(unix)]
    let conol = readers
        .as_mut()
        .map(|r| serde_json::to_string(&r.sample()))
        .transpose()?;
    #[cfg(windows)]
    let conol = {
        let _ = readers;
        None
    };
    Ok((collector.host_json()?, conol))
}

enum SessionEnd {
    Removed,
    #[cfg(unix)]
    ExecRestart {
        install_path: PathBuf,
        args: Vec<String>,
        fallback_state: Box<(PathBuf, String, penatia_wire::release::Version, String)>,
    },
}

// Ok(SessionEnd::Removed) means the authenticated controller explicitly ended the pairing.
fn run(
    gateway: &Gateway,
    delay: &mut u64,
    readers: &mut Option<Readers>,
    drives: &drive_health::Monitor,
    gpu_sampler: &mut gpu::Sampler,
    updater: &mut Updater,
) -> Result<SessionEnd> {
    let mut session = gateway.connect()?;
    if matches!(session.hello()?, Reply::Removed) {
        return Ok(SessionEnd::Removed);
    }
    updater.on_new_session();
    if matches!(updater.pre_report_probation(&mut session)?, Reply::Removed) {
        return Ok(SessionEnd::Removed);
    }
    let mut outbox = drives.outbox();
    gpu_sampler.reset_connection();
    let mut collector = Collector::new()?;
    sleep(Duration::from_secs(1)); // two snapshots for CPU and counter deltas
    loop {
        let start = Instant::now();
        let (host, conol) = sample(&mut collector, readers)?;
        if matches!(session.report(&host, conol.as_deref())?, Reply::Removed) {
            return Ok(SessionEnd::Removed);
        }
        updater.confirm_probation_if_pending();
        *delay = 1;
        if let Some(line) = outbox.next_line()
            && matches!(session.extra(&line)?, Reply::Removed)
        {
            return Ok(SessionEnd::Removed);
        }
        if let Some(gpu_line) = gpu_sampler.next_wire_line()
            && matches!(session.extra(&gpu_line)?, Reply::Removed)
        {
            return Ok(SessionEnd::Removed);
        }
        match updater.tick(&mut session, start)? {
            TickAction::Continue => {}
            TickAction::Removed => return Ok(SessionEnd::Removed),
            #[cfg(unix)]
            TickAction::ExecRestart {
                install_path,
                args,
                fallback_state,
            } => {
                return Ok(SessionEnd::ExecRestart {
                    install_path,
                    args,
                    fallback_state,
                });
            }
        }
        sleep(INTERVAL.saturating_sub(start.elapsed()));
    }
}

fn self_test() -> Result<()> {
    let mut collector = Collector::new()?;
    sleep(Duration::from_secs(1));
    // The exact line a session would send, with volumes trimmed to fit.
    let json = collector.host_json()?;
    ensure!(
        json.len() <= penatia_wire::release::MAX_BODY && Report::parse(json.as_bytes()).is_some(),
        "self-test report failed validation"
    );
    println!(
        "penatia-agent {} {}",
        update::VERSION_STR,
        update::platform_string()
    );
    Ok(())
}

/// Acquire the exclusive close-on-exec agent lock. Prefers the symlink-free
/// verified descriptor path (`lock_trusted = true`); falls back to standard
/// path locking (`lock_trusted = false`) when the config directory lives behind
/// a user symlink so monitoring still starts while updater mutations/recovery
/// stay disabled in safe manual/off mode (R2-5, Fable B1).
#[cfg(unix)]
fn acquire_agent_lock(dir: &Path) -> Result<(fs::File, bool)> {
    let (lock, trusted) = match update::state::open_dir_nofollow_checked(dir, true, true)
        .and_then(|cfg_fd| update::state::open_lock_nofollow(&cfg_fd))
    {
        Ok(file) => (file, true),
        Err(_) => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(dir.join("lock"))?;
            (file, false)
        }
    };
    lock.try_lock().context("Another agent is running")?;
    Ok((lock, trusted))
}

fn main() -> Result<()> {
    #[cfg(unix)]
    let argv0 = std::env::args_os().next().map(PathBuf::from);
    let orig_args: Vec<String> = std::env::args().skip(1).collect();
    let mut args = orig_args.iter().map(String::as_str);
    let usage = "Usage: penatia-agent [--version | --self-test | --update-status | --rollback | --sample | --sample-drives | --sample-gpu | --gateway HOST:PORT | --setup-conol [SLOT:ROLE:PROFILE[:/absolute/dataDir] ...]]";
    let gateway = match args.next() {
        Some("--version") if args.next().is_none() => {
            println!(
                "penatia-agent {} {} {}",
                update::VERSION_STR,
                update::platform_string(),
                update::BUILD_ID
            );
            return Ok(());
        }
        Some("--self-test") if args.next().is_none() => {
            return self_test();
        }
        #[cfg(windows)]
        Some("--update-status" | "--rollback") => {
            anyhow::bail!("Automatic updates are unavailable on Windows")
        }
        #[cfg(unix)]
        Some("--update-status") if args.next().is_none() => {
            let home = std::env::home_dir().context("No home directory")?;
            let exe = std::env::current_exe().context("Could not determine executable path")?;
            return update::print_update_status(&home, &exe, argv0.as_deref());
        }
        #[cfg(unix)]
        Some("--rollback") if args.next().is_none() => {
            let home = std::env::home_dir().context("No home directory")?;
            let exe = std::env::current_exe().context("Could not determine executable path")?;
            let dir = home.join(".config/penatia-agent");
            let cfg_fd = update::state::open_dir_nofollow_checked(&dir, false, true)
                .with_context(|| format!("opening private config directory {}", dir.display()))?;
            let lock = update::state::open_lock_nofollow(&cfg_fd)
                .context("opening agent lock without following symlinks")?;
            lock.try_lock()
                .context("Stop the penatia-agent service before running --rollback")?;
            return update::offline_rollback(&home, &exe);
        }
        Some("--setup-conol") => {
            #[cfg(windows)]
            anyhow::bail!("Conol session monitoring is unavailable on Windows");
            #[cfg(unix)]
            return conol::setup(
                &std::env::home_dir().context("No home directory")?,
                args.map(str::to_owned).collect(),
            );
        }
        Some("--sample") if args.next().is_none() => {
            let mut readers = readers();
            let mut collector = Collector::new()?;
            sleep(Duration::from_secs(1));
            let (host, conol) = sample(&mut collector, &mut readers)?;
            println!("{host}");
            if let Some(record) = conol {
                println!("{record}");
            }
            return Ok(());
        }
        Some("--sample-drives") if args.next().is_none() => {
            for line in drive_health::sample_drives() {
                println!("{line}");
            }
            return Ok(());
        }
        Some("--sample-gpu") if args.next().is_none() => {
            let mut gpu_sampler = gpu::Sampler::new();
            if let Some(line) = gpu_sampler.sample_blocking() {
                println!("{line}");
            }
            return Ok(());
        }
        Some("--gateway") => Some(args.next().context(usage)?.to_owned()),
        Some("--help" | "-h") => {
            println!(
                "{usage}\nGateway defaults to PENATIA_GATEWAY, then LAN discovery.\nLocal update mode defaults to PENATIA_UPDATE, then ~/.config/penatia-agent/update.json, then auto."
            );
            return Ok(());
        }
        Some(_) => anyhow::bail!(usage),
        None => {
            std::env::var_os("PENATIA_GATEWAY").map(|value| value.to_string_lossy().into_owned())
        }
    };
    ensure!(args.next().is_none(), usage);
    let target = gateway.as_deref().map(str::parse::<Address>).transpose()?;
    // Keep `_lock` (O_CLOEXEC) alive through exec and every returning path!
    #[cfg(unix)]
    let (dir, _lock, mut updater) = {
        let home = std::env::home_dir().context("No home directory")?;
        let exe = std::env::current_exe().context("Could not determine executable path")?;
        let dir = home.join(".config/penatia-agent");
        let (lock, lock_trusted) = acquire_agent_lock(&dir)?;
        let updater = Updater::boot(
            &home,
            &exe,
            argv0.as_deref(),
            orig_args,
            update::default_trusted_keys(),
            lock_trusted,
        )?;
        (dir, lock, updater)
    };
    #[cfg(windows)]
    let (dir, _lock, mut updater) = {
        let dir = windows::private_dir()?;
        // Windows cannot lock an append-only handle.
        let lock = private_file()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("lock"))?;
        lock.try_lock()
            .context("Cannot lock agent directory (another agent may be running)")?;
        (dir, lock, Updater::new())
    };
    let path = dir.join("gateway.json");
    let mut readers = readers();
    let mut drives: Option<drive_health::Monitor> = None;
    let mut gpu_sampler = gpu::Sampler::new();
    eprintln!("Penatia agent started · {}", std::env::consts::OS);
    loop {
        let gateway = enroll(&path, target.as_ref())?;
        eprintln!("Enrolled · {}", &gateway.id[..8]);
        let monitor = drives.get_or_insert_with(drive_health::Monitor::spawn);
        let mut delay = 1;
        loop {
            match run(
                &gateway,
                &mut delay,
                &mut readers,
                monitor,
                &mut gpu_sampler,
                &mut updater,
            ) {
                Ok(SessionEnd::Removed) => {
                    updater
                        .on_removed(&dir, "gateway.json")
                        .context("removing revoked gateway credential")?;
                    break;
                }
                #[cfg(unix)]
                Ok(SessionEnd::ExecRestart {
                    install_path,
                    args,
                    fallback_state,
                }) => {
                    // Do NOT drop `_lock` before exec: Rust opens files with O_CLOEXEC,
                    // so the kernel releases the lock atomically on successful exec and
                    // keeps it held if exec fails and returns!
                    let err = update::install::exec_installed(&install_path, &args);
                    eprintln!("Exec restart failed ({err}); restoring previous binary");
                    let (install_dir, exe_name, to_ver, expected_new_sha) = *fallback_state;
                    match updater.handle_exec_failure(
                        &install_dir,
                        &exe_name,
                        to_ver,
                        &expected_new_sha,
                    ) {
                        Ok(()) => {
                            // Re-exec ONLY after verified restore & durable journal succeeded!
                            let err2 = update::install::exec_installed(&install_path, &args);
                            anyhow::bail!("Could not re-exec verified restored binary: {err2}");
                        }
                        Err(code) => {
                            anyhow::bail!(
                                "Exec restart failed ({err}) and verified backup restore failed ({code}); manual rescue required"
                            );
                        }
                    }
                }
                Err(e) => {
                    eprintln!("{e}. Retrying in {delay}s");
                    sleep(Duration::from_secs(delay));
                    delay = (delay * 2).min(60);
                }
            }
        }
    }
}
