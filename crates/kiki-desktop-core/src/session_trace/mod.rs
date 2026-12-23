//! Records of past and running conversations.
//!
//! Reads the append-only `brain-session-*.jsonl` (chat) and
//! `skydive-session-*.jsonl` (SkyDive) journals in `<config_dir>/run/`, and keeps
//! what the user adds to them (title, archived, pinned) in `sessions-meta.json`.
//! Journals are never rewritten.

mod chat;
mod cleanup;
mod describe;
mod digest;
mod files;
mod list;
mod media;
mod meta;
mod outcome;
mod pointer;
mod skydive;
mod timeline;
mod types;
mod watch;

pub(crate) use describe::{settle_tool_status, summarize_tool_call_zh, summarize_tool_output};

pub use cleanup::*;
pub use list::*;
pub use media::*;
pub use meta::*;
pub use pointer::*;
pub use types::*;
pub use watch::{SessionWatch, watch_sessions};

use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::commands::DesktopAppState;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn absolute_config_dir(config_dir: &Path) -> PathBuf {
    if config_dir.is_absolute() {
        return config_dir.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(config_dir))
        .unwrap_or_else(|_| config_dir.to_path_buf())
}

fn run_dir_from_state(state: &DesktopAppState) -> PathBuf {
    absolute_config_dir(&state.config_dir).join("run")
}

/// Ids become file names, so anything that could leave the run directory is refused.
fn validate_safe_id(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("会话标识无效。".to_owned());
    }
    Ok(())
}
