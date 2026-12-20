use anyhow::{Result, bail};

fn main() -> Result<()> {
    let task = std::env::args().nth(1);
    match task.as_deref() {
        Some("plugins") => {
            for plugin in xtask::PLUGINS {
                let packaged = xtask::build_plugin(plugin)?;
                println!("{}  {}", packaged.sha256, packaged.wasm.display());
            }
            Ok(())
        }
        _ => bail!("usage: cargo xtask plugins   # build every plugin into target/plugins/"),
    }
}
