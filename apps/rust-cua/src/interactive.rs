//! Terminal loop attached to the resident E1 service.
//!
//! Ported from upstream DeskDive `src/interactive.rs`. The legacy local
//! `ControlHandle` loop is intentionally gone: the single binary either
//! attaches to the resident service or starts it first, never owns a second
//! writable desktop session in the console process.

use std::io::{self, BufRead};

use deskdive::{
    control::{CommandOutcome, SessionState},
    daemon::IpcRequest,
    host::{Host, IpcHost},
    ui_copy::*,
};
use tokio::sync::mpsc;

use super::Error;

// A pending Tokio stdin read can keep runtime shutdown waiting for Enter
// after Stop or double-Escape. The console reader owns no session resources.
pub(crate) fn console() -> io::Result<mpsc::Receiver<io::Result<String>>> {
    let (tx, rx) = mpsc::channel(8);
    std::thread::Builder::new()
        .name("rust-cua-stdin".into())
        .spawn(move || {
            for line in io::stdin().lock().lines() {
                let failed = line.is_err();
                if tx.blocking_send(line).is_err() || failed {
                    break;
                }
            }
        })?;
    Ok(rx)
}

fn show(state: SessionState) {
    let text = match state {
        SessionState::Ready => STATUS_READY,
        SessionState::Listening => STATUS_LISTENING,
        SessionState::Running => STATUS_RUNNING,
        SessionState::Paused => STATUS_PAUSED,
        SessionState::Editing => STATUS_EDITING,
        SessionState::Reviewing => STATUS_REVIEWING,
        SessionState::Terminated => STATUS_TERMINATED,
    };
    eprintln!("{text}");
}

/// IPC v2 returns a terminal acknowledgement per prompt. Closing the console
/// detaches without stopping the resident session.
pub async fn attached(host: &IpcHost, prompt: Option<String>) -> Result<(), Error> {
    let mut lines = console()?;
    let mut first = prompt;
    show(host.status().await?.state);
    loop {
        let line = match first.take() {
            Some(prompt) => prompt,
            None => match lines.recv().await {
                Some(line) => line?,
                None => return Ok(()),
            },
        };
        match line.trim() {
            "" => continue,
            "/quit" => return Ok(()),
            text if text.eq_ignore_ascii_case("quit") => return Ok(()),
            "/stop" => host.stop().await?,
            "/pause" => host.pause().await?,
            "/resume" => host.resume().await?,
            "/reconnect" => {
                return Err("Reconnect the monitor at the resident desktop service".into());
            }
            _ => match host.command(IpcRequest::Prompt { text: line }).await? {
                Some(CommandOutcome::Failed) => return Err("Command failed".into()),
                Some(CommandOutcome::Cancelled | CommandOutcome::Stopped) => {
                    return Err("Command cancelled".into());
                }
                Some(CommandOutcome::Planned) => eprintln!("Planned"),
                Some(CommandOutcome::AppliedUnverified) => {
                    eprintln!("Applied without verification")
                }
                Some(CommandOutcome::Completed) | None => {}
            },
        }
        show(host.status().await?.state);
    }
}
