//! The `penatia` binary: the core, the first-party applications, and the CLI.
//!
//! v0.1 skeleton. `serve` runs the HTTP application on an in-memory core with
//! no database and no plugins loaded; the other commands inspect what ships.

mod run;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use penatia_app_http::{App, Tokens};
use penatia_core::Core;
use penatia_core::grants::Scope;
use penatia_core::model::{Principal, Privilege};
use penatia_plugin_host::artifact::{self, TrustedKeys};
use penatia_plugin_host::{Manifest, PluginRuntime};

/// SQL migrations, embedded so the binary can always say what schema it
/// expects. Applied in name order to the database `penatia` (DR-0009).
const MIGRATIONS: [(&str, &str); 3] = [
    (
        "0001_roles_and_schemas.sql",
        include_str!("../../../migrations/0001_roles_and_schemas.sql"),
    ),
    (
        "0002_app.sql",
        include_str!("../../../migrations/0002_app.sql"),
    ),
    (
        "0003_telemetry.sql",
        include_str!("../../../migrations/0003_telemetry.sql"),
    ),
];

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
    /// Run the gateway (skeleton: in-memory core, HTTP API only).
    Serve {
        /// Address for the HTTP API. Plain HTTP: keep it on loopback.
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: SocketAddr,
    },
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
        Some(_) => tracing::Level::TRACE,
        None => tracing::Level::INFO,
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
        Command::Serve { listen } => serve(listen),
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
    }
}

fn serve(listen: SocketAddr) -> Result<()> {
    let mut core = Core::in_memory();
    let mut tokens = Tokens::new();
    // Until home setup and local auth exist, the only way in is a token the
    // operator supplies. Without it every API call is refused.
    match std::env::var("PENATIA_DEV_TOKEN") {
        Ok(token) if !token.is_empty() => {
            let owner = Principal::User(1);
            core.grants_mut()
                .grant(owner.clone(), Scope::All, Privilege::Admin, None);
            tokens.insert(&token, owner);
        }
        _ => tracing::warn!("PENATIA_DEV_TOKEN is not set: the API will refuse every request"),
    }
    tracing::warn!("skeleton: state is in memory, no database, no plugins loaded, no TLS");

    let app = App {
        core: Arc::new(Mutex::new(core)),
        tokens: Arc::new(tokens),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(listen).await?;
        tracing::info!(%listen, "HTTP API listening");
        axum_serve(listener, app).await
    })
}

async fn axum_serve(listener: tokio::net::TcpListener, app: App) -> Result<()> {
    penatia_app_http::serve(listener, app, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
    .context("serving HTTP")
}

fn migrations(print: Option<&str>) -> Result<()> {
    match print {
        None => {
            for (name, sql) in MIGRATIONS {
                println!("{name}  ({} lines)", sql.lines().count());
            }
            eprintln!("applying migrations is not implemented: no PostgreSQL client is chosen yet");
            eprintln!("apply by hand: psql -v ON_ERROR_STOP=1 -d penatia -f migrations/<file>");
        }
        Some(wanted) => {
            let Some((_, sql)) = MIGRATIONS.iter().find(|(name, _)| *name == wanted) else {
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
