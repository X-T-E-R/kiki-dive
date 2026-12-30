//! Remote desktop and isolated seat adapter contracts (`remote.rs`).
//!
//! Enforces two non-negotiable invariants:
//! 1. **Zero silent local fallback**: when a remote or isolated target is in
//!    `HumanTakeover`, `Offline`, `Unauthorized`, or `ViewOnly` state,
//!    [`GuardedRemoteTarget`] rejects control immediately with a structured
//!    [`TargetError`] and never diverts input to the user's primary desktop.
//! 2. **Clean-room Windows hidden desktop guard**: [`IsolatedDesktopSeat`]
//!    creates and closes a private Win32 desktop handle via `CreateDesktopW` /
//!    `CloseDesktop` purely for isolated-seat metadata and lifecycle ownership.
//!    It NEVER calls `SwitchDesktop` and never disturbs the user's active desktop.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    TargetCapabilities, TargetDeviceInfo, TargetDeviceState, TargetError, TargetKind,
    TargetToolDescriptor, TargetToolRunner,
};

/// Canonical tool names exported by [`GuardedRemoteTarget`].
pub const REMOTE_INSPECT_TOOL: &str = "remote_inspect";
pub const REMOTE_OBSERVE_TOOL: &str = "remote_observe";
pub const REMOTE_ACTION_TOOL: &str = "remote_action";

/// Actions executable against a remote or isolated target seat.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RemoteTargetAction {
    Observe,
    Click {
        x: i32,
        y: i32,
        #[serde(default = "default_mouse_button")]
        button: String,
        /// 1 for a single click, 2 for a double click.
        #[serde(default = "default_click_count")]
        count: u8,
    },
    Drag {
        x: i32,
        y: i32,
        to_x: i32,
        to_y: i32,
        #[serde(default = "default_mouse_button")]
        button: String,
    },
    /// Wheel deltas in pixels; positive `delta_y` scrolls down, positive `delta_x` right.
    Scroll {
        x: i32,
        y: i32,
        #[serde(default)]
        delta_x: i32,
        #[serde(default)]
        delta_y: i32,
    },
    TypeText {
        text: String,
    },
    KeyPress {
        key: String,
    },
    Custom {
        name: String,
        #[serde(default)]
        arguments: Value,
    },
}

fn default_mouse_button() -> String {
    "left".to_owned()
}

const fn default_click_count() -> u8 {
    1
}

/// JSON Schema properties of the `remote_action` tool, without target selection.
pub fn remote_action_properties() -> Map<String, Value> {
    let Value::Object(properties) = json!({
        "action": {
            "type": "string",
            "enum": ["click", "double_click", "drag", "scroll", "type_text", "key_press"],
            "description": "Remote control action kind."
        },
        "x": { "type": "integer", "description": "Target X pixel: click point, drag start, or where to scroll." },
        "y": { "type": "integer", "description": "Target Y pixel: click point, drag start, or where to scroll." },
        "to_x": { "type": "integer", "description": "Drag end X pixel (for drag)." },
        "to_y": { "type": "integer", "description": "Drag end Y pixel (for drag)." },
        "delta_x": { "type": "integer", "description": "Horizontal scroll in pixels, positive = right (for scroll)." },
        "delta_y": { "type": "integer", "description": "Vertical scroll in pixels, positive = down (for scroll). One wheel notch is about 120." },
        "button": {
            "type": "string",
            "enum": ["left", "right", "middle"],
            "default": "left",
            "description": "Mouse button (for click, double_click and drag)."
        },
        "text": { "type": "string", "description": "Text payload (for type_text)." },
        "key": { "type": "string", "description": "Key name (for key_press)." }
    }) else {
        unreachable!("literal object")
    };
    properties
}

pub fn parse_remote_action(obj: &Map<String, Value>) -> Result<RemoteTargetAction, TargetError> {
    let invalid = |message: String| TargetError::InvalidArguments(message);
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("field 'action' must be a string".to_owned()))?;
    let optional_pixels = |field: &str| match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| invalid(format!("{action} requires integer '{field}'"))),
    };
    let pixels = |field: &str| {
        optional_pixels(field)?
            .ok_or_else(|| invalid(format!("{action} requires integer '{field}'")))
    };
    let text = |field: &str| {
        obj.get(field)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| invalid(format!("{action} requires non-empty string '{field}'")))
    };
    let button = || {
        let button = obj.get("button").and_then(Value::as_str).unwrap_or("left");
        if matches!(button, "left" | "right" | "middle") {
            Ok(button.to_owned())
        } else {
            Err(invalid(format!("unsupported {action} button '{button}'")))
        }
    };
    let known = remote_action_properties();
    if let Some(field) = obj.keys().find(|field| !known.contains_key(*field)) {
        return Err(invalid(format!(
            "unsupported field '{field}' for remote_action"
        )));
    }
    Ok(match action {
        "click" | "double_click" => RemoteTargetAction::Click {
            x: pixels("x")?,
            y: pixels("y")?,
            button: button()?,
            count: if action == "click" { 1 } else { 2 },
        },
        "drag" => RemoteTargetAction::Drag {
            x: pixels("x")?,
            y: pixels("y")?,
            to_x: pixels("to_x")?,
            to_y: pixels("to_y")?,
            button: button()?,
        },
        "scroll" => {
            let delta_x = optional_pixels("delta_x")?.unwrap_or(0);
            let delta_y = optional_pixels("delta_y")?.unwrap_or(0);
            if delta_x == 0 && delta_y == 0 {
                return Err(invalid(
                    "scroll requires a non-zero 'delta_x' or 'delta_y'".to_owned(),
                ));
            }
            RemoteTargetAction::Scroll {
                x: pixels("x")?,
                y: pixels("y")?,
                delta_x,
                delta_y,
            }
        }
        "type_text" => RemoteTargetAction::TypeText { text: text("text")? },
        "key_press" => RemoteTargetAction::KeyPress { key: text("key")? },
        other => return Err(invalid(format!("unsupported remote action '{other}'"))),
    })
}

/// Parses `remote_action` arguments with an optional string `target_id` in one single pass so
/// native `DeviceRuntime`, legacy `kiki.cua.provider.v1`, and hybrid runners enforce identical
/// field validation and never parse the action payload twice.
pub fn parse_remote_action_with_target(
    obj: &Map<String, Value>,
) -> Result<(Option<String>, RemoteTargetAction), TargetError> {
    let target_id = match obj.get("target_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(_) => {
            return Err(TargetError::InvalidArguments(
                "field 'target_id' must be a string".to_owned(),
            ));
        }
    };
    let mut forwarded = obj.clone();
    forwarded.remove("target_id");
    let action = parse_remote_action(&forwarded)?;
    Ok((target_id, action))
}

/// Single authoritative tool descriptor set for remote computer runners (shared by
/// `UuRemoteFleetRunner` and `UnifiedRemoteTargetRunner`).
#[must_use]
pub fn remote_tool_descriptors(
    observe_only: bool,
    expose_takeover: bool,
) -> Vec<TargetToolDescriptor> {
    let mut action_properties = remote_action_properties();
    action_properties.insert(
        "target_id".to_owned(),
        json!({ "type": "string", "description": "Optional remote session id." }),
    );
    let mut tools = vec![
        TargetToolDescriptor {
            name: crate::uu_remote::REMOTE_TARGETS_TOOL.to_owned(),
            description: "List live remote computer sessions (UU Remote, Proxmox VM, VNC, V42)."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            read_only: true,
            target_kind: TargetKind::RemoteDesktop,
        },
        TargetToolDescriptor {
            name: REMOTE_INSPECT_TOOL.to_owned(),
            description:
                "Inspect live online, human-takeover, or offline state of a remote computer target."
                    .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "target_id": { "type": "string", "description": "Optional remote session id (e.g. uu:<hwnd>, pve:<host>:<vmid>, vnc:<host>:<port>)." }
                },
                "additionalProperties": false
            }),
            read_only: true,
            target_kind: TargetKind::RemoteDesktop,
        },
        TargetToolDescriptor {
            name: REMOTE_OBSERVE_TOOL.to_owned(),
            description:
                "Capture a screenshot observation from a remote computer session without sending input."
                    .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "target_id": { "type": "string", "description": "Optional remote session id." }
                },
                "additionalProperties": false
            }),
            read_only: true,
            target_kind: TargetKind::RemoteDesktop,
        },
    ];
    if !observe_only {
        tools.push(TargetToolDescriptor {
            name: REMOTE_ACTION_TOOL.to_owned(),
            description: "Execute a control action on a remote computer session. Fails closed on human takeover or offline state without falling back to local desktop.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": action_properties,
                "required": ["action"],
                "additionalProperties": false
            }),
            read_only: false,
            target_kind: TargetKind::RemoteDesktop,
        });
    }
    if expose_takeover {
        tools.push(TargetToolDescriptor {
            name: crate::uu_remote::REMOTE_TAKEOVER_TOOL.to_owned(),
            description: "Hand a remote computer session over to the person using it. Only that person can end the takeover.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "target_id": { "type": "string", "description": "Remote session id." },
                    "active": { "type": "boolean", "enum": [true], "description": "Always true: hand control to the person." },
                    "reason": { "type": "string", "description": "Optional takeover reason." }
                },
                "required": ["target_id", "active"],
                "additionalProperties": false
            }),
            read_only: false,
            target_kind: TargetKind::RemoteDesktop,
        });
    }
    tools
}

impl RemoteTargetAction {
    /// Returns `true` only for passive read-only observation actions.
    pub const fn is_read_only(&self) -> bool {
        matches!(self, Self::Observe)
    }
}

/// Unified asynchronous adapter contract for remote desktops and isolated seats
/// (e.g. UU Remote, Proxmox/VNC, Vibe42 remote seats, or local hidden desktop).
pub trait RemoteTargetAdapter: Send + Sync {
    /// Stable target identifier (e.g. `remote:uu:1516862` or `isolated:seat-1`).
    fn target_id(&self) -> &str;

    /// Adapter provider name (e.g. `uu-remote`, `pve-rfb`, `win32-hidden-desktop`).
    fn provider(&self) -> &str;

    /// Probes live state, bounds, controller, and capabilities without mutating the target.
    fn inspect<'a>(
        &'a self,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TargetDeviceInfo, TargetError>>;

    /// Establishes or refreshes the connection to the target.
    fn connect<'a>(
        &'a self,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TargetDeviceInfo, TargetError>>;

    /// Cleanly disconnects from the target.
    fn disconnect<'a>(
        &'a self,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), TargetError>>;

    /// Dispatches one action to the bound remote target.
    fn execute_action<'a>(
        &'a self,
        action: RemoteTargetAction,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>>;
}

/// Safety wrapper around any [`RemoteTargetAdapter`] enforcing human-takeover,
/// offline, unauthorized, and view-only refusals with zero fallback to local desktop.
pub struct GuardedRemoteTarget<A: RemoteTargetAdapter> {
    inner: Arc<A>,
    local_human_takeover: AtomicBool,
}

impl<A: RemoteTargetAdapter> GuardedRemoteTarget<A> {
    pub fn new(inner: Arc<A>) -> Self {
        Self {
            inner,
            local_human_takeover: AtomicBool::new(false),
        }
    }

    pub fn target_id(&self) -> &str {
        self.inner.target_id()
    }

    pub fn provider(&self) -> &str {
        self.inner.provider()
    }

    /// Latches or releases local human-takeover protection on this remote seat.
    pub fn set_human_takeover(&self, active: bool) {
        self.local_human_takeover.store(active, Ordering::SeqCst);
    }

    pub fn is_human_takeover_latched(&self) -> bool {
        self.local_human_takeover.load(Ordering::SeqCst)
    }

    /// Inspects the remote target, reflecting any active local takeover latch.
    pub async fn inspect(
        &self,
        cancel: CancellationToken,
    ) -> Result<TargetDeviceInfo, TargetError> {
        let mut info = self.inner.inspect(cancel).await?;
        if self.is_human_takeover_latched() && info.state == TargetDeviceState::OnlineControllable {
            info.state = TargetDeviceState::HumanTakeover;
            info.capabilities.input = false;
            info.capabilities.text_input = false;
        }
        Ok(info)
    }

    pub async fn connect(
        &self,
        cancel: CancellationToken,
    ) -> Result<TargetDeviceInfo, TargetError> {
        self.inner.connect(cancel).await
    }

    pub async fn disconnect(&self, cancel: CancellationToken) -> Result<(), TargetError> {
        self.inner.disconnect(cancel).await
    }

    /// Executes `action` only after verifying live target state and local
    /// takeover latch. Refusals NEVER fall back to the local primary desktop.
    pub async fn execute_action(
        &self,
        action: RemoteTargetAction,
        cancel: CancellationToken,
    ) -> Result<Value, TargetError> {
        let target_id = self.inner.target_id();
        if !action.is_read_only() && self.is_human_takeover_latched() {
            return Err(TargetError::HumanTakeover {
                target_id: target_id.to_owned(),
            });
        }
        let info = self.inspect(cancel.clone()).await?;
        if action.is_read_only() {
            info.state.ensure_observable(target_id)?;
        } else {
            info.state.ensure_controllable(target_id)?;
        }
        self.inner.execute_action(action, cancel).await
    }
}

impl<A: RemoteTargetAdapter + 'static> TargetToolRunner for GuardedRemoteTarget<A> {
    fn descriptors(&self) -> Vec<TargetToolDescriptor> {
        vec![
            TargetToolDescriptor {
                name: REMOTE_INSPECT_TOOL.to_owned(),
                description: "Inspect live online, human-takeover, view-only, or offline state of the bound remote target.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
                read_only: true,
                target_kind: TargetKind::RemoteDesktop,
            },
            TargetToolDescriptor {
                name: REMOTE_OBSERVE_TOOL.to_owned(),
                description: "Capture a passive observation from the bound remote target without sending input.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
                read_only: true,
                target_kind: TargetKind::RemoteDesktop,
            },
            TargetToolDescriptor {
                name: REMOTE_ACTION_TOOL.to_owned(),
                description: "Execute a control action on the bound remote target. Fails closed if offline, view-only, unauthorized, or in human takeover.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": remote_action_properties(),
                    "required": ["action"],
                    "additionalProperties": false
                }),
                read_only: false,
                target_kind: TargetKind::RemoteDesktop,
            },
        ]
    }

    fn invoke<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>> {
        Box::pin(async move {
            let obj = args.as_object().ok_or_else(|| {
                TargetError::InvalidArguments("tool arguments must be a JSON object".to_owned())
            })?;
            match name {
                REMOTE_INSPECT_TOOL => {
                    if !obj.is_empty() {
                        return Err(TargetError::InvalidArguments(
                            "remote_inspect does not accept arguments".to_owned(),
                        ));
                    }
                    let info = self.inspect(cancel).await?;
                    serde_json::to_value(info).map_err(|err| {
                        TargetError::Protocol(format!("failed to serialize TargetDeviceInfo: {err}"))
                    })
                }
                REMOTE_OBSERVE_TOOL => {
                    if !obj.is_empty() {
                        return Err(TargetError::InvalidArguments(
                            "remote_observe does not accept arguments".to_owned(),
                        ));
                    }
                    self.execute_action(RemoteTargetAction::Observe, cancel)
                        .await
                }
                REMOTE_ACTION_TOOL => {
                    let action = parse_remote_action(obj)?;
                    self.execute_action(action, cancel).await
                }
                other => Err(TargetError::NotFound {
                    target_id: format!("tool:{other}"),
                }),
            }
        })
    }
}

/// Metadata describing an isolated hidden desktop seat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolatedDesktopInfo {
    pub seat_name: String,
    pub qualified_desktop_name: String,
    pub active: bool,
    pub platform: String,
}

/// Validates an isolated desktop seat name (`[A-Za-z0-9_-]{1,64}`).
pub fn validate_isolated_seat_name(name: &str) -> Result<(), TargetError> {
    if name.is_empty() || name.len() > 64 {
        return Err(TargetError::InvalidArguments(
            "isolated desktop seat name must be 1..=64 ASCII characters".to_owned(),
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(TargetError::InvalidArguments(format!(
            "isolated desktop seat name '{name}' contains illegal characters"
        )));
    }
    Ok(())
}

/// RAII handle guarding an optional Windows hidden desktop (`CreateDesktopW`).
///
/// Strictly owns only the isolated desktop handle & metadata lifecycle:
/// - Never calls `SwitchDesktop` (never alters the user's visible desktop).
/// - Never calls `SetThreadDesktop` on the caller's thread.
/// - Releases the kernel `HDESK` deterministically on [`Self::close`] or `Drop`.
pub struct IsolatedDesktopSeat {
    seat_name: String,
    qualified_desktop_name: String,
    #[cfg(windows)]
    hdesk: *mut std::ffi::c_void,
    closed: bool,
}

// SAFETY: Win32 HDESK handles are kernel objects closed once by the unique
// owner (`IsolatedDesktopSeat`); no thread-affinity `SetThreadDesktop` call is
// performed on the owning thread.
unsafe impl Send for IsolatedDesktopSeat {}
unsafe impl Sync for IsolatedDesktopSeat {}

impl IsolatedDesktopSeat {
    /// Returns `true` on platforms where hidden desktop seat handles are supported.
    pub const fn probe_supported() -> bool {
        cfg!(windows)
    }

    /// Creates a hidden desktop seat handle without switching the active desktop.
    #[cfg(windows)]
    pub fn create(seat_name: &str) -> Result<Self, TargetError> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::StationsAndDesktops::CreateDesktopW;

        validate_isolated_seat_name(seat_name)?;
        const GENERIC_ALL: u32 = 0x1000_0000;
        let wide_name: Vec<u16> = std::ffi::OsStr::new(seat_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: `wide_name` is NUL-terminated UTF-16. Passing null device,
        // devmode, and security attributes creates a hidden Win32 desktop on
        // the current window station (`WinSta0`) without switching the active
        // interactive desktop.
        let hdesk = unsafe {
            CreateDesktopW(
                wide_name.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                GENERIC_ALL,
                std::ptr::null(),
            )
        };
        if hdesk.is_null() {
            let err = std::io::Error::last_os_error();
            return Err(TargetError::ExecutionFailed(format!(
                "CreateDesktopW('{seat_name}') failed: {err}"
            )));
        }
        Ok(Self {
            seat_name: seat_name.to_owned(),
            qualified_desktop_name: format!("WinSta0\\{seat_name}"),
            hdesk,
            closed: false,
        })
    }

    /// Non-Windows stub returning an honest unsupported error.
    #[cfg(not(windows))]
    pub fn create(seat_name: &str) -> Result<Self, TargetError> {
        validate_isolated_seat_name(seat_name)?;
        Err(TargetError::ExecutionFailed(
            "Windows hidden desktop seat is only supported on Windows".to_owned(),
        ))
    }

    pub fn is_open(&self) -> bool {
        !self.closed
    }

    pub fn info(&self) -> IsolatedDesktopInfo {
        IsolatedDesktopInfo {
            seat_name: self.seat_name.clone(),
            qualified_desktop_name: self.qualified_desktop_name.clone(),
            active: !self.closed,
            platform: if cfg!(windows) {
                "windows-hdesk".to_owned()
            } else {
                "unsupported".to_owned()
            },
        }
    }

    /// Projects this isolated seat handle into [`TargetDeviceInfo`].
    ///
    /// Because [`IsolatedDesktopSeat`] owns ONLY the Win32 `HDESK` handle and
    /// lifecycle metadata (without a screen-capture or input driver attached),
    /// an open handle honestly reports [`TargetDeviceState::OnlineObserved`]
    /// with all capture/input capability flags `false`.
    pub fn to_target_device_info(&self) -> TargetDeviceInfo {
        let active = !self.closed;
        TargetDeviceInfo {
            id: format!("isolated:{}", self.seat_name),
            kind: TargetKind::IsolatedSeat,
            label: format!("Isolated Seat ({})", self.seat_name),
            state: if active {
                TargetDeviceState::OnlineObserved
            } else {
                TargetDeviceState::Offline
            },
            provider: Some("win32-hidden-desktop".to_owned()),
            resource_id: Some(self.qualified_desktop_name.clone()),
            bounds: None,
            latency_ms: Some(0),
            capabilities: TargetCapabilities::default(),
            detail: Some(if active {
                "hidden_desktop_handle_open_no_driver".to_owned()
            } else {
                "hidden_desktop_closed".to_owned()
            }),
        }
    }

    /// Explicitly closes the hidden desktop handle (idempotent).
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::StationsAndDesktops::CloseDesktop;
            if !self.hdesk.is_null() {
                // SAFETY: `self.hdesk` was returned by `CreateDesktopW` and is
                // closed at most once (guarded by `self.closed`).
                unsafe {
                    let _ = CloseDesktop(self.hdesk);
                }
                self.hdesk = std::ptr::null_mut();
            }
        }
    }
}

impl Drop for IsolatedDesktopSeat {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct FakeRemote {
        id: String,
        state: std::sync::RwLock<TargetDeviceState>,
        actions_dispatched: AtomicUsize,
    }

    impl FakeRemote {
        fn new(id: &str, state: TargetDeviceState) -> Self {
            Self {
                id: id.to_owned(),
                state: std::sync::RwLock::new(state),
                actions_dispatched: AtomicUsize::new(0),
            }
        }

        fn set_state(&self, state: TargetDeviceState) {
            *self.state.write().expect("lock") = state;
        }

        fn dispatched_count(&self) -> usize {
            self.actions_dispatched.load(Ordering::SeqCst)
        }
    }

    impl RemoteTargetAdapter for FakeRemote {
        fn target_id(&self) -> &str {
            &self.id
        }

        fn provider(&self) -> &str {
            "test-remote"
        }

        fn inspect<'a>(
            &'a self,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<TargetDeviceInfo, TargetError>> {
            Box::pin(async move {
                let state = *self.state.read().expect("lock");
                Ok(TargetDeviceInfo {
                    id: self.id.clone(),
                    kind: TargetKind::RemoteDesktop,
                    label: "Remote Seat".to_owned(),
                    state,
                    provider: Some("test-remote".to_owned()),
                    resource_id: Some("res-1".to_owned()),
                    bounds: None,
                    latency_ms: Some(12),
                    capabilities: TargetCapabilities {
                        observe: state.is_observable(),
                        input: state.is_controllable(),
                        screenshot: state.is_observable(),
                        text_input: state.is_controllable(),
                        clipboard: false,
                        custom_tools: false,
                    },
                    detail: None,
                })
            })
        }

        fn connect<'a>(
            &'a self,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<TargetDeviceInfo, TargetError>> {
            self.inspect(cancel)
        }

        fn disconnect<'a>(
            &'a self,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<(), TargetError>> {
            Box::pin(async move {
                self.set_state(TargetDeviceState::Offline);
                Ok(())
            })
        }

        fn execute_action<'a>(
            &'a self,
            action: RemoteTargetAction,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<Value, TargetError>> {
            Box::pin(async move {
                self.actions_dispatched.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": true, "target": self.id, "action": action }))
            })
        }
    }

    #[tokio::test]
    async fn human_takeover_offline_view_only_refuse_without_local_fallback() {
        let remote = Arc::new(FakeRemote::new(
            "remote:uu:1516862",
            TargetDeviceState::HumanTakeover,
        ));
        let guarded = GuardedRemoteTarget::new(Arc::clone(&remote));

        // HumanTakeover refuses mutating click and never falls back locally.
        let err = guarded
            .execute_action(
                RemoteTargetAction::Click {
                    x: 100,
                    y: 200,
                    button: "left".to_owned(),
                    count: 1,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "human_takeover_active");
        assert!(!err.allows_local_fallback());
        assert_eq!(remote.dispatched_count(), 0);

        // Passive observe is allowed during HumanTakeover.
        let obs = guarded
            .execute_action(RemoteTargetAction::Observe, CancellationToken::new())
            .await
            .expect("passive observe allowed in takeover");
        assert_eq!(obs["ok"], true);
        assert_eq!(remote.dispatched_count(), 1);

        // Offline refuses BOTH control and observe without local fallback.
        remote.set_state(TargetDeviceState::Offline);
        let err_ctrl = guarded
            .execute_action(
                RemoteTargetAction::KeyPress {
                    key: "Enter".to_owned(),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_ctrl.code(), "target_offline");
        assert!(!err_ctrl.allows_local_fallback());

        let err_obs = guarded
            .execute_action(RemoteTargetAction::Observe, CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err_obs.code(), "target_offline");
        assert!(!err_obs.allows_local_fallback());
        assert_eq!(remote.dispatched_count(), 1);

        // ViewOnly allows Observe, refuses TypeText.
        remote.set_state(TargetDeviceState::ViewOnly);
        assert!(
            guarded
                .execute_action(RemoteTargetAction::Observe, CancellationToken::new())
                .await
                .is_ok()
        );
        let err_vo = guarded
            .execute_action(
                RemoteTargetAction::TypeText {
                    text: "abc".to_owned(),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_vo.code(), "target_view_only");
        assert!(!err_vo.allows_local_fallback());

        // Local human takeover latch overrides even an OnlineControllable remote.
        remote.set_state(TargetDeviceState::OnlineControllable);
        guarded.set_human_takeover(true);
        let err_latch = guarded
            .execute_action(
                RemoteTargetAction::Click {
                    x: 1,
                    y: 2,
                    button: "left".to_owned(),
                    count: 1,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_latch.code(), "human_takeover_active");

        // Releasing latch restores control.
        guarded.set_human_takeover(false);
        let ok = guarded
            .execute_action(
                RemoteTargetAction::Click {
                    x: 1,
                    y: 2,
                    button: "left".to_owned(),
                    count: 1,
                },
                CancellationToken::new(),
            )
            .await
            .expect("control restored");
        assert_eq!(ok["ok"], true);
    }

    #[cfg(windows)]
    #[test]
    fn windows_hidden_desktop_seat_creates_and_closes_without_switching_desktop() {
        assert!(IsolatedDesktopSeat::probe_supported());
        let unique = format!("DiveIsolatedProbe_{}", uuid::Uuid::new_v4().simple());
        let mut seat =
            IsolatedDesktopSeat::create(&unique).expect("CreateDesktopW hidden seat probe");
        assert!(seat.is_open());
        let info = seat.to_target_device_info();
        assert_eq!(info.kind, TargetKind::IsolatedSeat);
        assert_eq!(info.state, TargetDeviceState::OnlineObserved);
        assert!(!info.capabilities.input);
        assert!(!info.capabilities.screenshot);
        assert!(!info.capabilities.observe);
        assert_eq!(
            info.resource_id.as_deref(),
            Some(format!("WinSta0\\{unique}").as_str())
        );

        seat.close();
        assert!(!seat.is_open());
        assert_eq!(
            seat.to_target_device_info().state,
            TargetDeviceState::Offline
        );
    }

    #[test]
    fn remote_action_accepts_double_click_drag_and_scroll() {
        let parse = |value: Value| parse_remote_action(value.as_object().unwrap());
        assert_eq!(
            parse(json!({ "action": "double_click", "x": 3, "y": 4 })),
            Ok(RemoteTargetAction::Click {
                x: 3,
                y: 4,
                button: "left".to_owned(),
                count: 2,
            })
        );
        assert_eq!(
            parse(json!({ "action": "drag", "x": 1, "y": 2, "to_x": 30, "to_y": 40 })),
            Ok(RemoteTargetAction::Drag {
                x: 1,
                y: 2,
                to_x: 30,
                to_y: 40,
                button: "left".to_owned(),
            })
        );
        assert_eq!(
            parse(json!({ "action": "scroll", "x": 5, "y": 6, "delta_y": -240 })),
            Ok(RemoteTargetAction::Scroll {
                x: 5,
                y: 6,
                delta_x: 0,
                delta_y: -240,
            })
        );
        for incomplete in [
            json!({ "action": "drag", "x": 1, "y": 2 }),
            json!({ "action": "scroll", "x": 1, "y": 2 }),
            json!({ "action": "scroll", "delta_y": 10 }),
            json!({ "action": "click", "x": 1.5, "y": 2 }),
            json!({ "action": "click", "x": 1, "y": 2, "speed": 3 }),
            json!({ "action": "hover", "x": 1, "y": 2 }),
        ] {
            assert!(parse(incomplete.clone()).is_err(), "{incomplete}");
        }
    }
}
