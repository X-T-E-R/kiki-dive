//! What the UI can ask of the app: settings, the assistant, the local service,
//! voice, plugins and diagnostics.
//!
//! Commands that tell the UI what changed take the [`DesktopApp`](crate::DesktopApp);
//! the others take the [`DesktopAppState`] alone.

mod assist;
mod assistant;
mod assistant_start;
mod bridges;
mod capsule;
mod chat;
mod config;
mod confirmations;
mod controls;
mod credentials;
mod daemon;
mod delivery;
mod devices;
mod diagnostics;
mod embedded;
mod links;
mod permissions;
mod plugins;
mod provider_probe;
mod providers;
mod remote;
mod sessions;
mod skydive;
mod state;
mod takeover;
mod task;
mod time;
mod tools;
mod turns;
mod unsaved;
mod voice_preview;

// What the commands answer with that other crates define.
pub use cua_targets::{
    DeviceReadiness, DeviceReport, McpConnectionReport, McpConnectionState, McpToolNotice,
    McpToolNoticeKind, TargetCapabilities, TargetKind,
};
pub use kiki_dive_cli::{
    capability_report::{CapabilityLayer, ToolCapabilityReport},
    settings_applicability::{Applicability, SettingApplicability, SettingsEngine},
};

pub use assist::*;
pub use assistant::*;
pub use assistant_start::*;
pub use bridges::*;
pub use capsule::*;
use chat::*;
pub use config::*;
pub use confirmations::*;
pub use controls::*;
pub use credentials::*;
pub use daemon::*;
pub use delivery::*;
pub use devices::*;
pub use diagnostics::*;
pub use embedded::*;
use links::*;
pub use permissions::*;
pub use plugins::*;
pub use provider_probe::*;
pub use providers::*;
pub use remote::*;
pub use sessions::*;
pub use skydive::*;
use state::ConfigNotSaved;
pub use state::*;
pub use takeover::*;
pub use task::*;
pub(crate) use time::*;
pub use tools::*;
pub use turns::*;
use unsaved::UnsavedChanges;
pub use voice_preview::*;
