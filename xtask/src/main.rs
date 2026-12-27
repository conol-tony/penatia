use anyhow::{Result, bail};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("plugins") => {
            for plugin in xtask::PLUGINS {
                let packaged = xtask::build_plugin(plugin)?;
                println!("{}  {}", packaged.sha256, packaged.wasm.display());
            }
            Ok(())
        }
        Some("agent-fixtures") => {
            let out = args
                .next()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| xtask::workspace_root().join("target/agent-fixtures"));
            let info = xtask::build_agent_fixtures(&out)?;
            println!("public_key {}", info.public_key);
            println!("key_id     {}", info.key_id);
            println!("dir        {}", info.dir.display());
            Ok(())
        }
        _ => bail!("usage: cargo xtask plugins | cargo xtask agent-fixtures [OUT_DIR]"),
    }
}
