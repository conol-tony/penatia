//! The `penatia` binary: the core, the first-party applications, and the CLI.
//!
//! `serve` is the gateway (database, plugins, HTTP API); `serial-bridge`
//! carries a host serial port to a gateway in a container; `run` drives one
//! plugin by hand; the other commands inspect what ships.

mod agent_release;
mod run;
mod serial_bridge;
mod serve;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use penatia_plugin_host::artifact::{self, TrustedKeys};
use penatia_plugin_host::{Manifest, PluginRuntime};

#[derive(Parser)]
#[command(
    name = "penatia",
    version,
    about = "The private, AI-native layer of the home."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the gateway: database, plugins and the HTTP API.
    Serve(serve::ServeArgs),
    /// Carry a local serial port over TCP, for a gateway in a container.
    SerialBridge(serial_bridge::BridgeArgs),
    /// Run one packaged plugin against real hardware and show what it does.
    Run(run::RunArgs),
    /// List the embedded SQL migrations, or print one.
    Migrations {
        /// Print the SQL of this migration instead of listing.
        #[arg(long)]
        print: Option<String>,
    },
    /// Plugin tooling.
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
    /// Signed agent release tooling (keygen, sign, verify).
    AgentRelease {
        #[command(subcommand)]
        command: agent_release::AgentReleaseCommand,
    },
}

#[derive(Subcommand)]
enum PluginCommand {
    /// Check a packaged plugin: manifest, digest, signature, and that the
    /// component compiles on this machine.
    Check {
        /// Path to `plugin.toml`; the component is expected next to it.
        manifest: PathBuf,
        /// Detached Ed25519 signature over the component (64 raw bytes).
        #[arg(long, requires = "key")]
        signature: Option<PathBuf>,
        /// Hex Ed25519 public key trusted to sign plugins.
        #[arg(long, requires = "signature")]
        key: Option<String>,
    },
}

fn main() -> Result<()> {
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;
    // PENATIA_WIRE=1 shows every byte a plugin exchanges over `host.serial`.
    let wire = match std::env::var_os("PENATIA_WIRE") {
        Some(value) if !value.is_empty() => tracing::Level::TRACE,
        _ => tracing::Level::INFO,
    };
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(
            tracing_subscriber::filter::Targets::new()
                .with_default(tracing::Level::INFO)
                .with_target("penatia::wire", wire),
        )
        .init();
    match Cli::parse().command {
        Command::Serve(args) => serve::serve(&args),
        Command::SerialBridge(args) => serial_bridge::run(&args),
        Command::Run(args) => run::run(args),
        Command::Migrations { print } => migrations(print.as_deref()),
        Command::Plugin {
            command:
                PluginCommand::Check {
                    manifest,
                    signature,
                    key,
                },
        } => check_plugin(&manifest, signature.as_deref().zip(key.as_deref())),
        Command::AgentRelease { command } => agent_release::run(command),
    }
}

fn migrations(print: Option<&str>) -> Result<()> {
    match print {
        None => {
            for (name, sql) in penatia_store::MIGRATIONS {
                println!("{name}  ({} lines)", sql.lines().count());
            }
            eprintln!("`penatia serve --config …` applies them at start");
        }
        Some(wanted) => {
            let Some((_, sql)) = penatia_store::MIGRATIONS
                .iter()
                .find(|(name, _)| *name == wanted)
            else {
                bail!("no migration named `{wanted}`");
            };
            print!("{sql}");
        }
    }
    Ok(())
}

fn check_plugin(
    manifest_path: &std::path::Path,
    signed: Option<(&std::path::Path, &str)>,
) -> Result<()> {
    let text = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let manifest = Manifest::parse(&text)?;
    let wasm_path = manifest_path.with_file_name(&manifest.plugin.wasm);
    let wasm =
        std::fs::read(&wasm_path).with_context(|| format!("reading {}", wasm_path.display()))?;

    println!(
        "plugin       {} {}",
        manifest.plugin.id, manifest.plugin.version
    );
    println!("serial       {:?}", manifest.permissions.serial);
    println!("net          {:?}", manifest.permissions.net);
    println!("kv           {}", manifest.permissions.kv);
    println!("secrets      {:?}", manifest.permissions.secrets);
    println!(
        "limits       {} MB, {} ms per call",
        manifest.limits.memory_mb, manifest.limits.deadline_ms
    );

    artifact::check_format(&wasm)?;
    let digest = artifact::sha256_hex(&wasm);
    match manifest.plugin.sha256.as_deref() {
        Some(expected) if expected.eq_ignore_ascii_case(&digest) => println!("sha256       ok"),
        Some(expected) => bail!("sha256 mismatch: manifest {expected}, component {digest}"),
        None => bail!("the manifest carries no sha256 (package it with `cargo xtask plugins`)"),
    }

    match signed {
        Some((signature_path, key_hex)) => {
            let signature = std::fs::read(signature_path)
                .with_context(|| format!("reading {}", signature_path.display()))?;
            let key_bytes: [u8; 32] = hex::decode(key_hex)
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
                .context("--key must be 64 hex digits")?;
            let trusted =
                TrustedKeys::from_bytes(&[key_bytes]).context("--key is not a valid key")?;
            artifact::verify(&wasm, &manifest, &signature, &trusted)?;
            println!("signature    ok");
        }
        None => println!("signature    NOT CHECKED (pass --signature and --key)"),
    }

    PluginRuntime::new()?.compile(&wasm)?;
    println!("compile      ok (JIT, this machine)");
    Ok(())
}
