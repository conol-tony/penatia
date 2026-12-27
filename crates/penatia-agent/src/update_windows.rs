//! Windows agents are installed by hand: the updater needs Unix `exec` and
//! descriptor-relative files, and no Windows release is published. This keeps
//! the shared session loop identical without ever contacting the update path.

use std::path::Path;

use anyhow::Result;

use crate::protocol::{Reply, Session};

pub const VERSION_STR: &str = env!("PENATIA_AGENT_VERSION");
pub const BUILD_ID: &str = env!("PENATIA_AGENT_BUILD_ID");

pub fn platform_string() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

pub enum TickAction {
    Continue,
}

pub struct Updater;

#[allow(clippy::unused_self, clippy::unnecessary_wraps)] // mirrors the Unix updater
impl Updater {
    pub fn on_new_session(&mut self) {}

    pub fn pre_report_probation(&mut self, _: &mut Session<'_>) -> Result<Reply> {
        Ok(Reply::Accepted)
    }

    pub fn confirm_probation_if_pending(&mut self) {}

    pub fn tick(&mut self, _: &mut Session<'_>, _: std::time::Instant) -> Result<TickAction> {
        Ok(TickAction::Continue)
    }

    pub fn on_removed(&mut self, dir: &Path, name: &str) -> Result<()> {
        Ok(std::fs::remove_file(dir.join(name))?)
    }
}
