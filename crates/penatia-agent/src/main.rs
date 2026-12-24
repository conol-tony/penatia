//! One outbound, read-only device per computer.
mod agents;
mod collect;
mod conol;
mod protocol;

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use collect::Collector;
use protocol::{Address, Gateway, Reply};

const INTERVAL: Duration = Duration::from_secs(6);

fn enroll(path: &Path, target: Option<&Address>) -> Result<Gateway> {
    match fs::File::open(path) {
        Ok(file) => {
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
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&serde_json::to_vec(&gateway)?)?;
            file.sync_all()?;
            fs::rename(tmp, path)?;
            Ok(gateway)
        }
        Err(e) => Err(e.into()),
    }
}

// Success means the authenticated controller explicitly ended the pairing.
fn run(gateway: &Gateway, delay: &mut u64) -> Result<()> {
    let mut session = gateway.connect()?;
    if matches!(session.hello()?, Reply::Removed) {
        return Ok(());
    }
    let mut collector = Collector::new();
    sleep(Duration::from_secs(1)); // two snapshots for CPU and counter deltas
    loop {
        let start = Instant::now();
        let report = serde_json::to_string(&collector.sample()?)?;
        if matches!(session.exchange(&report)?, Reply::Removed) {
            return Ok(());
        }
        *delay = 1;
        sleep(INTERVAL.saturating_sub(start.elapsed()));
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = "Usage: penatia-agent [--sample | --gateway HOST:PORT | --setup-conol [SLOT:ROLE:PROFILE[:/absolute/dataDir] ...]]";
    let gateway = match args.next().as_deref() {
        Some("--setup-conol") => {
            return conol::setup(
                &std::env::home_dir().context("No home directory")?,
                args.collect(),
            );
        }
        Some("--sample") if args.next().is_none() => {
            let mut collector = Collector::new();
            sleep(Duration::from_secs(1));
            println!("{}", serde_json::to_string(&collector.sample()?)?);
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
    let dir = std::env::home_dir()
        .context("No home directory")?
        .join(".config/penatia-agent");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("lock"))?;
    lock.try_lock().context("Another agent is running")?;
    let path = dir.join("gateway.json");
    loop {
        let gateway = enroll(&path, target.as_ref())?;
        eprintln!("Enrolled · {}", &gateway.id[..8]);
        let mut delay = 1;
        while let Err(e) = run(&gateway, &mut delay) {
            eprintln!("{e}. Retrying in {delay}s");
            sleep(Duration::from_secs(delay));
            delay = (delay * 2).min(60);
        }
        fs::remove_file(&path)?;
    }
}
