//! One outbound, read-only device per computer.
mod agents;
mod collect;
#[cfg(unix)]
mod conol;
mod drive_health;
mod gpu;
mod protocol;
mod run;
#[cfg(windows)]
mod windows;

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use collect::Collector;
#[cfg(unix)]
use conol::Readers;
#[cfg(windows)]
type Readers = ();
use protocol::{Address, Gateway, Reply};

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

// Success means the authenticated controller explicitly ended the pairing.
fn run(
    gateway: &Gateway,
    delay: &mut u64,
    readers: &mut Option<Readers>,
    drives: &drive_health::Monitor,
    gpu_sampler: &mut gpu::Sampler,
) -> Result<()> {
    let mut session = gateway.connect()?;
    if matches!(session.hello()?, Reply::Removed) {
        return Ok(());
    }
    let mut outbox = drives.outbox();
    gpu_sampler.reset_connection();
    let mut collector = Collector::new();
    sleep(Duration::from_secs(1)); // two snapshots for CPU and counter deltas
    loop {
        let start = Instant::now();
        let (host, conol) = sample(&mut collector, readers)?;
        if matches!(session.report(&host, conol.as_deref())?, Reply::Removed) {
            return Ok(());
        }
        if let Some(line) = outbox.next_line()
            && matches!(session.extra(&line)?, Reply::Removed)
        {
            return Ok(());
        }
        if let Some(gpu_line) = gpu_sampler.next_wire_line()
            && matches!(session.extra(&gpu_line)?, Reply::Removed)
        {
            return Ok(());
        }
        *delay = 1;
        sleep(INTERVAL.saturating_sub(start.elapsed()));
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = "Usage: penatia-agent [--sample | --sample-drives | --sample-gpu | --gateway HOST:PORT | --setup-conol [SLOT:ROLE:PROFILE[:/absolute/dataDir] ...]]";
    let gateway = match args.next().as_deref() {
        Some("--setup-conol") => {
            #[cfg(windows)]
            anyhow::bail!("Conol session monitoring is unavailable on Windows");
            #[cfg(unix)]
            return conol::setup(
                &std::env::home_dir().context("No home directory")?,
                args.collect(),
            );
        }
        Some("--sample") if args.next().is_none() => {
            let mut readers = readers();
            let mut collector = Collector::new();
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
        Some("--gateway") => Some(args.next().context(usage)?),
        Some("--help" | "-h") => {
            println!("{usage}\nGateway defaults to PENATIA_GATEWAY, then LAN discovery.");
            return Ok(());
        }
        Some(_) => anyhow::bail!(usage),
        None => {
            std::env::var_os("PENATIA_GATEWAY").map(|value| value.to_string_lossy().into_owned())
        }
    };
    ensure!(args.next().is_none(), usage);
    let target = gateway.as_deref().map(str::parse::<Address>).transpose()?;
    #[cfg(unix)]
    let dir = {
        let home = std::env::home_dir().context("No home directory")?;
        let dir = home.join(".config/penatia-agent");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        dir
    };
    #[cfg(windows)]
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
        while let Err(e) = run(
            &gateway,
            &mut delay,
            &mut readers,
            monitor,
            &mut gpu_sampler,
        ) {
            eprintln!("{e}. Retrying in {delay}s");
            sleep(Duration::from_secs(delay));
            delay = (delay * 2).min(60);
        }
        fs::remove_file(&path)?;
    }
}
