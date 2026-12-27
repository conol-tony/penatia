//! `penatia run`: run one packaged plugin against real hardware and show what
//! it does. This is the plugin runner wired to an in-memory core, and doubles
//! as a smoke test for a device: watch it report, optionally send one `set`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use penatia_app_http::{App, Tokens};
use penatia_core::Core;
use penatia_core::events::Event;
use penatia_core::grants::Scope;
use penatia_core::model::{CapabilityId, CapabilityRef, Principal, Privilege, Value};
use penatia_plugin_host::bridge::{self, CoreSink, unix_now};
use penatia_plugin_host::runner::{self, RestartPolicy, RunnerConfig, Sink, Status};
use penatia_plugin_host::serial::SystemSerial;
use penatia_plugin_host::types::{DeviceDecl, Effect, Observation};
use penatia_plugin_host::{Manifest, PluginRuntime, artifact};

/// Whoever runs the binary by hand is the owner.
const OWNER: Principal = Principal::User(1);

#[derive(clap::Args)]
pub struct RunArgs {
    /// Path to a packaged `plugin.toml` (see `cargo xtask plugins`).
    manifest: PathBuf,
    /// Grant a serial endpoint — a device path or `tcp://host:port`. Replaces
    /// the manifest's list: this is the owner's grant at install.
    #[arg(long, value_name = "ENDPOINT")]
    grant_serial: Vec<String>,
    /// A plugin setting, e.g. `--set port=/dev/ttyACM0`.
    #[arg(long = "set", value_name = "KEY=VALUE")]
    settings: Vec<String>,
    /// Stop after this many seconds. Without it, run until Ctrl-C.
    #[arg(long = "for", value_name = "SECONDS")]
    duration: Option<u64>,
    /// Send one `set` once the capability has a known value:
    /// `ENDPOINT:CAPABILITY=VALUE`, e.g. `1:0x0201/0x0011=24.5`. The value
    /// `current` re-sends what the capability holds now.
    #[arg(long, value_name = "EP:CAP=VALUE")]
    command: Option<String>,
    /// Also serve the HTTP API here (needs PENATIA_DEV_TOKEN).
    #[arg(long)]
    listen: Option<SocketAddr>,
}

/// Prints the runner's status, then lets the core have everything.
struct Reporting {
    inner: CoreSink,
    started: Instant,
}

impl Sink for Reporting {
    fn declared(&mut self, devices: &[DeviceDecl]) {
        for device in devices {
            let capabilities: usize = device.endpoints.iter().map(|e| e.capabilities.len()).sum();
            println!(
                "{} declared  {} ({}): {} endpoints, {capabilities} capabilities",
                stamp(self.started),
                device.name,
                device.model.as_deref().unwrap_or("-"),
                device.endpoints.len(),
            );
        }
        self.inner.declared(devices);
    }

    fn applied(&mut self, effects: &[Effect], observations: &[Observation]) {
        self.inner.applied(effects, observations);
    }

    fn command_finished(&mut self, id: u64, failure: Option<String>) {
        self.inner.command_finished(id, failure);
    }

    fn status(&mut self, status: &Status) {
        println!("{} plugin    {status:?}", stamp(self.started));
        self.inner.status(status);
    }
}

fn stamp(started: Instant) -> String {
    format!("[{:7.3}s]", started.elapsed().as_secs_f64())
}

struct WantedCommand {
    endpoint: u16,
    capability: CapabilityId,
    /// `None` is `current`.
    value: Option<Value>,
}

fn parse_command(text: &str) -> Result<WantedCommand> {
    let usage = || anyhow!("--command wants ENDPOINT:CAPABILITY=VALUE, got `{text}`");
    let (target, value) = text.rsplit_once('=').ok_or_else(usage)?;
    let (endpoint, capability) = target.split_once(':').ok_or_else(usage)?;
    let value = match value {
        "current" => None,
        "null" => Some(Value::Null),
        "true" => Some(Value::Bool(true)),
        "false" => Some(Value::Bool(false)),
        number => Some(match number.parse::<i64>() {
            Ok(integer) => Value::Int(integer),
            Err(_) => Value::Float(number.parse().map_err(|_| usage())?),
        }),
    };
    Ok(WantedCommand {
        endpoint: endpoint.parse().map_err(|_| usage())?,
        capability: capability.parse().map_err(|_| usage())?,
        value,
    })
}

pub fn run(args: RunArgs) -> Result<()> {
    let started = Instant::now();
    let text = std::fs::read_to_string(&args.manifest)
        .with_context(|| format!("reading {}", args.manifest.display()))?;
    let mut manifest = Manifest::parse(&text)?;
    let wasm_path = args.manifest.with_file_name(&manifest.plugin.wasm);
    let wasm =
        std::fs::read(&wasm_path).with_context(|| format!("reading {}", wasm_path.display()))?;
    match manifest.plugin.sha256.as_deref() {
        Some(expected) if expected.eq_ignore_ascii_case(&artifact::sha256_hex(&wasm)) => {}
        _ => bail!("the component does not match the manifest's sha256"),
    }
    // Running by hand skips the install step, and with it the signature check.
    tracing::warn!("signature not checked: `penatia run` is for development");
    if !args.grant_serial.is_empty() {
        manifest.permissions.serial.clone_from(&args.grant_serial);
    }
    let settings = args
        .settings
        .iter()
        .map(|pair| {
            let (key, value) = pair
                .split_once('=')
                .with_context(|| format!("--set wants KEY=VALUE: `{pair}`"))?;
            Ok((key.to_owned(), value.to_owned()))
        })
        .collect::<Result<Vec<_>>>()?;
    let wanted = args.command.as_deref().map(parse_command).transpose()?;

    let instance = manifest.plugin.id.clone();
    let catalog = Arc::new(std::collections::HashMap::from([(
        instance.clone(),
        std::mem::take(&mut manifest.capabilities),
    )]));
    println!(
        "{} plugin    {instance} {}",
        stamp(started),
        manifest.plugin.version
    );
    println!(
        "{} granted   serial {:?}",
        stamp(started),
        manifest.permissions.serial
    );

    let mut core = Core::in_memory();
    core.grants_mut()
        .grant(OWNER, Scope::All, Privilege::Admin, None);
    let events = core.bus_mut().subscribe(1024);
    let finished = core.bus_mut().subscribe(1024);
    let core = Arc::new(Mutex::new(core));

    let runtime = Arc::new(PluginRuntime::new()?);
    let component = runtime.compile(&wasm)?;
    println!(
        "{} compiled  {} bytes of wasm (JIT)",
        stamp(started),
        wasm.len()
    );

    let printer = {
        let core = core.clone();
        std::thread::spawn(move || print_events(&events, &core, started))
    };
    let handle = runner::spawn(
        runtime,
        component,
        RunnerConfig {
            instance: instance.clone(),
            manifest,
            settings,
            serial: Box::new(|| Box::new(SystemSerial)),
            kv: runner::memory_kv(),
            restart: RestartPolicy::default(),
        },
        Box::new(Reporting {
            inner: CoreSink::new(core.clone(), &instance, true),
            started,
        }),
    )?;

    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    if let Some(listen) = args.listen {
        let mut tokens = Tokens::new();
        match std::env::var("PENATIA_DEV_TOKEN") {
            Ok(token) if !token.is_empty() => tokens.insert(&token, OWNER),
            _ => tracing::warn!("PENATIA_DEV_TOKEN is not set: the API will refuse every request"),
        }
        let app = App {
            core: core.clone(),
            tokens: Arc::new(tokens),
            catalog,
            provision: None,
            dispatch: None,
            history: None,
            locations: None,
            updates: None,
            web: None,
        };
        let listener = tokio.block_on(tokio::net::TcpListener::bind(listen))?;
        println!("{} http      listening on {listen}", stamp(started));
        tokio.spawn(penatia_app_http::serve(
            listener,
            app,
            std::future::pending(),
        ));
    }

    let command_result = wanted.map(|wanted| {
        let result = send_command(&core, &handle, &finished, &instance, &wanted, started);
        if let Err(err) = &result {
            println!("{} command   FAILED: {err:#}", stamp(started));
        }
        result
    });

    tokio.block_on(async {
        let limit = async {
            match args.duration {
                Some(seconds) => tokio::time::sleep(Duration::from_secs(seconds)).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = limit => {}
            _ = tokio::signal::ctrl_c() => println!(),
        }
    });

    handle.shutdown();
    let observed = summary(&core, &instance)?;
    // Dropping the core's bus ends the printer.
    drop(printer);
    command_result.transpose()?;
    if !observed {
        bail!("the device never reported any state");
    }
    Ok(())
}

fn print_events(events: &Receiver<Event>, core: &Arc<Mutex<Core>>, started: Instant) {
    for event in events {
        let line = match &event {
            Event::StateChanged { series, value, .. } => {
                let Ok(core) = core.lock() else { return };
                let Some(target) = core.registry().series(*series) else {
                    continue;
                };
                format!(
                    "state     ep{} {} = {}",
                    target.endpoint,
                    target.capability,
                    show(value)
                )
            }
            Event::AvailabilityChanged { availability, .. } => {
                format!("device    {availability:?}")
            }
            Event::CommandFinished {
                command, failure, ..
            } => match failure {
                None => format!("command   #{command} succeeded"),
                Some(reason) => format!("command   #{command} failed: {reason}"),
            },
            Event::DeviceDiscovered { device } => format!("device    discovered, id {}", device.0),
        };
        println!("{} {line}", stamp(started));
    }
}

fn show(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Text(s) => format!("{s:?}"),
    }
}

/// Wait for the capability to have a value, request the set through the core
/// (grant → audit → ticket), hand it to the plugin, wait for the result.
fn send_command(
    core: &Arc<Mutex<Core>>,
    handle: &runner::PluginHandle,
    finished: &Receiver<Event>,
    plugin: &str,
    wanted: &WantedCommand,
    started: Instant,
) -> Result<()> {
    let lock = || core.lock().map_err(|_| anyhow!("the core is poisoned"));
    let deadline = Instant::now() + Duration::from_secs(15);
    let (target, current) = loop {
        {
            let core = lock()?;
            let device = core
                .registry()
                .devices()
                .find(|device| device.plugin == plugin);
            if let Some(device) = device {
                let target = CapabilityRef {
                    device: device.id,
                    endpoint: wanted.endpoint,
                    capability: wanted.capability.clone(),
                };
                let state = core.read(&OWNER, &target, unix_now()).ok();
                if let Some(value) = state.and_then(|state| state.effective().cloned()) {
                    break (target, value);
                }
            }
        }
        if Instant::now() > deadline {
            bail!("the capability has no known value after 15 s; not sending a command");
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    let value = wanted.value.clone().unwrap_or_else(|| current.clone());
    println!(
        "{} command   set ep{} {} = {} (now {})",
        stamp(started),
        target.endpoint,
        target.capability,
        show(&value),
        show(&current)
    );
    let now = unix_now();
    let ticket = lock()?
        .request_set(&OWNER, &target, value, now, 10_000)
        .map_err(|refusal| anyhow!("the core refused: {refusal}"))?;
    lock()?
        .begin_delivery(ticket.command, now)
        .map_err(|refusal| anyhow!("{refusal}"))?;
    println!(
        "{} command   #{} audited, handed to the plugin",
        stamp(started),
        ticket.command
    );
    handle.command(bridge::command(&ticket, now));

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match finished.recv_timeout(remaining) {
            Ok(Event::CommandFinished {
                command, failure, ..
            }) if command == ticket.command => {
                return match failure {
                    None => Ok(()),
                    Some(reason) => Err(anyhow!("the device refused: {reason}")),
                };
            }
            Ok(_) => {}
            Err(_) => bail!("no result for command #{} after 15 s", ticket.command),
        }
    }
}

/// Print the final state and the audit log. Returns whether anything was ever
/// observed.
fn summary(core: &Arc<Mutex<Core>>, plugin: &str) -> Result<bool> {
    let core = core.lock().map_err(|_| anyhow!("the core is poisoned"))?;
    let now = unix_now();
    let mut observed = false;
    println!("\nfinal state");
    for device in core
        .registry()
        .devices()
        .filter(|device| device.plugin == plugin)
    {
        for endpoint in &device.endpoints {
            println!("  endpoint {} — {}", endpoint.number, endpoint.label);
            for capability in &endpoint.capabilities {
                let target = CapabilityRef {
                    device: device.id,
                    endpoint: endpoint.number,
                    capability: capability.schema.id.clone(),
                };
                let state = core.read(&OWNER, &target, now).ok();
                let value = state.and_then(|state| state.effective());
                observed |= value.is_some();
                println!(
                    "    {:<26} {:<10} {:<8} {}",
                    capability.schema.id.to_string(),
                    value.map_or("unknown".to_owned(), show),
                    capability.schema.unit.as_deref().unwrap_or(""),
                    format!("{:?}", capability.schema.fidelity).to_lowercase(),
                );
            }
        }
    }
    let records = core.audit().records();
    if !records.is_empty() {
        println!("\naudit");
        for record in records {
            println!(
                "  #{} {:?} ep{} {} {}",
                record.seq,
                record.entry.kind,
                record.entry.target.endpoint,
                record.entry.target.capability,
                record.entry.detail
            );
        }
    }
    Ok(observed)
}
