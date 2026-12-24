//! One outbound, read-only device per computer.
mod collect;
mod protocol;

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use collect::Collector;
use protocol::{Gateway, Reply};

const INTERVAL: Duration = Duration::from_secs(6);

fn enroll(path: &Path) -> Result<Gateway> {
    match fs::File::open(path) {
        Ok(file) => {
            ensure!(
                file.metadata()?.permissions().mode() & 0o077 == 0,
                "Set permissions to 0600 on {}",
                path.display()
            );
            let saved: Gateway = serde_json::from_reader(file)?;
            ensure!(saved.valid(), "Invalid gateway file");
            Ok(saved)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let gateway = protocol::discover()?;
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
    if let Some(arg) = args.next() {
        ensure!(
            arg == "--sample" && args.next().is_none(),
            "Usage: penatia-agent [--sample]"
        );
        let mut collector = Collector::new();
        sleep(Duration::from_secs(1));
        println!("{}", serde_json::to_string(&collector.sample()?)?);
        return Ok(());
    }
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
        let gateway = enroll(&path)?;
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
