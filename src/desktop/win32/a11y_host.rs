//! Production Win32 trait implementations binding `cua-a11y`'s single-UIA
//! [`Win32AutomationHost`] and [`WgcDxgiCaptureHost`] directly into
//! `deskdive::desktop::win32::{actions, capture}`.

#[cfg(feature = "byok")]
use std::collections::VecDeque;
use std::sync::OnceLock;
#[cfg(feature = "byok")]
use std::sync::Arc;
#[cfg(feature = "byok")]
use std::sync::atomic::{AtomicBool, Ordering};

use cua_a11y::ElementData;
pub use cua_a11y::win32_host::WgcDxgiCaptureHost;
use cua_a11y::win32_host::Win32AutomationHost;
use cua_a11y::win32_uia_bridge::{BridgeError, BridgeTarget};
#[cfg(feature = "byok")]
use cua_a11y::win32_uia_bridge::{hwnd_belongs_to_target, root_window_of};
use cua_a11y::xa11y_core::capture::CaptureOptions;
#[cfg(feature = "byok")]
use cua_contract::{DesktopDirectOutcome, DirectActionError, DirectEvidenceItem};
#[cfg(feature = "byok")]
use tokio_util::sync::CancellationToken;

#[cfg(feature = "byok")]
use super::actions::{AuthorizedTarget, TargetLanding, value_write, window_click};
#[cfg(feature = "byok")]
use super::actions::delivery_chain::{DeliveryOutcome, InteractionPolicy};
use super::actions::UiaTarget;
use super::actions::delivery_chain::{ActionError, ActionErrorCode, Deadline, DeliveryDisposition};
use super::actions::edit_replace::NativeEditWindow;
use super::actions::value_write::UiaValueBackend;
use super::actions::window_click::{HitIdentity, UiaClickBackend, win32_foreground_click, win32_point_owner};
use super::capture::{CaptureError, FrameGeometry, RawBgraFrame, WindowCaptureExtensions};
use crate::desktop::Rect;

fn bridge_target(target: &UiaTarget) -> BridgeTarget {
    BridgeTarget {
        window_hwnd: target.window_hwnd,
        pid: target.pid,
        handle: target.handle,
    }
}

fn bridge_action_error(error: BridgeError, operation: &str) -> ActionError {
    #[cfg(feature = "byok")]
    let kind = match &error {
        BridgeError::PermissionDenied(_) => "permission_denied",
        BridgeError::Stale(_) => "stale",
        BridgeError::NotSupported(_) => "not_supported",
        BridgeError::Backend(_) => "backend",
    };
    let code = match error {
        BridgeError::PermissionDenied(_) => ActionErrorCode::PermissionDenied,
        BridgeError::Stale(_) => ActionErrorCode::ActionFailed,
        BridgeError::NotSupported(_) | BridgeError::Backend(_) => ActionErrorCode::Backend,
    };
    let action = ActionError::new(code, format!("{operation}: {error}"));
    #[cfg(feature = "byok")]
    let action = action.with_detail("bridge_kind", serde_json::json!(kind));
    action
}

fn bridge_mutation_error(error: BridgeError, operation: &str) -> ActionError {
    let delivery = if matches!(error, BridgeError::PermissionDenied(_) | BridgeError::Stale(_)) {
        DeliveryDisposition::NotDelivered
    } else {
        DeliveryDisposition::Unknown
    };
    bridge_action_error(error, operation).with_delivery(delivery)
}

impl UiaValueBackend for Win32AutomationHost {
    fn verify_target_uipi(&self, target: &UiaTarget, operation: &str) -> Result<(), ActionError> {
        self.check_uipi_target(target.window_hwnd, operation)
            .map_err(|error| bridge_action_error(error, "check_uipi_target"))
    }

    fn native_edit_window(&self, target: &UiaTarget) -> Result<Option<NativeEditWindow>, ActionError> {
        let native = self
            .bridge()
            .native_edit_window(&bridge_target(target))
            .map_err(|error| bridge_action_error(error, "native_edit_window"))?;
        Ok(native.map(|(hwnd, expected_pid)| NativeEditWindow {
            hwnd,
            expected_pid,
            expected_root_hwnd: target.window_hwnd,
        }))
    }

    fn class_name(&self, target: &UiaTarget) -> Result<Option<String>, ActionError> {
        self.bridge()
            .element_class_name(&bridge_target(target))
            .map_err(|error| bridge_action_error(error, "element_class_name"))
    }

    fn is_password_element(&self, target: &UiaTarget) -> Result<bool, ActionError> {
        self.bridge()
            .is_password_element(&bridge_target(target))
            .map_err(|error| bridge_action_error(error, "is_password_element"))
    }

    fn value_pattern_writable(&self, target: &UiaTarget) -> Result<bool, ActionError> {
        self.bridge()
            .value_pattern_writable(&bridge_target(target))
            .map_err(|error| bridge_action_error(error, "value_pattern_writable"))
    }

    fn range_value_pattern_writable(&self, target: &UiaTarget) -> Result<bool, ActionError> {
        self.bridge()
            .range_value_pattern_writable(&bridge_target(target))
            .map_err(|error| bridge_action_error(error, "range_value_pattern_writable"))
    }

    fn set_value_pattern(&self, target: &UiaTarget, value: &str) -> Result<bool, ActionError> {
        self.bridge()
            .set_value_pattern(&bridge_target(target), value)
            .map_err(|error| bridge_mutation_error(error, "ValuePattern.SetValue"))
    }

    fn set_range_value_pattern(&self, target: &UiaTarget, value: f64) -> Result<bool, ActionError> {
        self.bridge()
            .set_range_value_pattern(&bridge_target(target), value)
            .map_err(|error| bridge_mutation_error(error, "RangeValuePattern.SetValue"))
    }

    fn set_legacy_value(&self, target: &UiaTarget, value: &str) -> Result<bool, ActionError> {
        self.bridge()
            .set_legacy_value(&bridge_target(target), value)
            .map_err(|error| bridge_mutation_error(error, "LegacyIAccessible.SetValue"))
    }

    fn read_value_gated(&self, target: &UiaTarget) -> Result<Option<String>, ActionError> {
        self.bridge()
            .read_value_gated(&bridge_target(target))
            .map_err(|error| bridge_action_error(error, "read_value_gated"))
    }

    fn read_numeric_value(&self, target: &UiaTarget) -> Result<Option<f64>, ActionError> {
        self.bridge()
            .read_numeric_value(&bridge_target(target))
            .map_err(|error| bridge_action_error(error, "read_numeric_value"))
    }
}

impl UiaClickBackend for Win32AutomationHost {
    fn verify_target_uipi(&self, target: &UiaTarget, operation: &str) -> Result<(), ActionError> {
        self.check_uipi_target(target.window_hwnd, operation)
            .map_err(|error| bridge_action_error(error, "check_uipi_target"))
    }

    fn native_button_handle(&self, target: &UiaTarget) -> Result<Option<(isize, u32)>, ActionError> {
        self.bridge()
            .native_button_window(&bridge_target(target))
            .map_err(|error| bridge_action_error(error, "native_button_window"))
    }

    fn invoke_pattern_available(&self, target: &UiaTarget) -> Result<bool, ActionError> {
        self.bridge()
            .invoke_pattern_available(&bridge_target(target))
            .map_err(|error| bridge_action_error(error, "invoke_pattern_available"))
    }

    fn invoke(&self, target: &UiaTarget) -> Result<bool, ActionError> {
        self.bridge()
            .invoke(&bridge_target(target))
            .map_err(|error| bridge_mutation_error(error, "InvokePattern.Invoke"))
    }

    fn legacy_default_action(&self, target: &UiaTarget) -> Result<Option<String>, ActionError> {
        self.bridge()
            .legacy_default_action(&bridge_target(target))
            .map_err(|error| bridge_action_error(error, "legacy_default_action"))
    }

    fn perform_legacy_default_action(&self, target: &UiaTarget) -> Result<bool, ActionError> {
        self.bridge()
            .perform_legacy_default_action(&bridge_target(target))
            .map_err(|error| bridge_mutation_error(error, "LegacyIAccessible.DoDefaultAction"))
    }

    fn hit_identity(&self, x: i32, y: i32) -> Result<HitIdentity, ActionError> {
        let hit = self
            .bridge()
            .hit_identity(x, y)
            .map_err(|error| bridge_action_error(error, "hit_identity"))?;
        Ok(HitIdentity {
            uia_pid: hit.uia_pid,
            uia_root: hit.uia_root,
            win32_root: hit.win32_root,
            win32_pid: hit.win32_pid,
        })
    }

    fn foreground_click(
        &self,
        x: i32,
        y: i32,
        button: cua_contract::MouseButton,
        deadline: Deadline,
    ) -> Result<(), ActionError> {
        let (target_hwnd, _) = win32_point_owner(x, y);
        win32_foreground_click(target_hwnd.unwrap_or(0), x, y, button, deadline)
    }
}

impl WindowCaptureExtensions for WgcDxgiCaptureHost {
    fn capture_dxgi_fullscreen(&self, hwnd: isize, window_rect: Rect) -> Result<Option<RawBgraFrame>, CaptureError> {
        let frame = WgcDxgiCaptureHost::capture_dxgi_fullscreen(
            self,
            hwnd,
            window_rect.x,
            window_rect.y,
            window_rect.width,
            window_rect.height,
        )
        .map_err(CaptureError::Backend)?;
        Ok(frame.map(|frame| RawBgraFrame {
            bgra: frame.bgra,
            width: frame.width,
            height: frame.height,
            geometry: FrameGeometry {
                left: frame.geometry.left,
                top: frame.geometry.top,
                width: frame.geometry.width,
                height: frame.geometry.height,
            },
        }))
    }

    fn capture_wgc(&self, hwnd: isize) -> Result<RawBgraFrame, CaptureError> {
        let frame = WgcDxgiCaptureHost::capture_wgc(self, hwnd).map_err(CaptureError::Backend)?;
        Ok(RawBgraFrame {
            bgra: frame.bgra,
            width: frame.width,
            height: frame.height,
            geometry: FrameGeometry {
                left: frame.geometry.left,
                top: frame.geometry.top,
                width: frame.geometry.width,
                height: frame.geometry.height,
            },
        })
    }
}

/// Execution authority scope bound to one snapshot token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionScope {
    pub session_id: String,
    pub generation_id: u64,
    pub execution_epoch: cua_contract::ExecutionEpoch,
    pub observation_id: Option<u64>,
}

/// Snapshot token store, execution scope binding, and wire token helpers.
/// Compiled only for Form B (`byok`) so Form A summaries keep their original
/// `stable_id` / `uia:<handle>` node references unchanged.
#[cfg(feature = "byok")]
mod snapshot {
    use super::*;

    /// Maximum retained accessibility snapshots in the worker's token store.
    pub const SNAPSHOT_HISTORY_LIMIT: usize = 4;

    tokio::task_local! {
        static SNAPSHOT_SCOPE: ExecutionScope;
    }

    /// Runs an accessibility summary future with the caller's execution scope
    /// so snapshot tokens are bound to this session, generation, execution
    /// epoch, and observation.
    pub async fn with_snapshot_scope<F: std::future::Future>(scope: ExecutionScope, fut: F) -> F::Output {
        SNAPSHOT_SCOPE.scope(scope, fut).await
    }

    pub(super) fn current_snapshot_scope() -> Option<ExecutionScope> {
        SNAPSHOT_SCOPE.try_with(Clone::clone).ok()
    }

    /// Formats the wire token issued for one accessibility snapshot row:
    /// `s<8 hex snapshot seq>:<decimal row>`.
    pub fn format_snapshot_token(seq: u32, row: usize) -> String {
        format!("s{seq:08x}:{row}")
    }

    /// Strict parser for [`format_snapshot_token`]: exactly one `s`, eight ASCII
    /// hex digits with a nonzero sequence, `:`, and a decimal row index.
    pub fn parse_snapshot_token(raw: &str) -> Option<(u32, usize)> {
        let bytes = raw.as_bytes();
        if bytes.len() < 11 || bytes[0] != b's' || bytes[9] != b':' {
            return None;
        }
        let hex = &raw[1..9];
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let seq = u32::from_str_radix(hex, 16).ok()?;
        if seq == 0 {
            return None;
        }
        let row = &raw[10..];
        if row.is_empty() || !row.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let row = row.parse::<usize>().ok()?;
        Some((seq, row))
    }

    /// One resolved accessibility row captured by the single UIA worker.
    #[derive(Clone, Debug)]
    pub struct SnapshotElement {
        pub token: String,
        pub snapshot_seq: u32,
        pub row: usize,
        /// Top-level window handle this snapshot was bound to.
        pub window_hwnd: isize,
        /// PID of the bound top-level window.
        pub pid: u32,
        /// Element's owning application pid (differs from window pid on hosted windows).
        pub element_pid: Option<u32>,
        pub handle: u64,
        pub role: String,
        pub label: Option<String>,
        pub is_password: bool,
        pub identity: Option<cua_a11y::NodeIdentity>,
    }

    /// Result of resolving an element reference against the snapshot store.
    #[derive(Clone, Debug)]
    pub enum ElementLookup {
        Found(SnapshotElement),
        NotFound,
        Ambiguous { candidates: Vec<String> },
        Stale {
            reason: &'static str,
            candidates: Vec<String>,
        },
    }

    #[derive(Debug)]
    struct SnapshotRecord {
        seq: u32,
        window_hwnd: isize,
        pid: u32,
        scope: Option<ExecutionScope>,
        elements: Vec<SnapshotElement>,
    }

    /// Bounded snapshot-to-native-handle store owned by the UIA worker thread.
    #[derive(Debug)]
    pub struct SnapshotHandleStore {
        next_seq: u32,
        snapshots: VecDeque<SnapshotRecord>,
    }

    fn initial_snapshot_seq() -> u32 {
        // Seed each store with a process-unique random sequence start so tokens
        // issued before a daemon restart are never reused by the next process.
        let seed = uuid::Uuid::new_v4().as_u128() as u32;
        if seed == 0 { 1 } else { seed }
    }

    impl Default for SnapshotHandleStore {
        fn default() -> Self {
            Self {
                next_seq: initial_snapshot_seq(),
                snapshots: VecDeque::new(),
            }
        }
    }

    fn scope_stale_reason(record: &ExecutionScope, action: &ExecutionScope) -> Option<&'static str> {
        if record.session_id != action.session_id {
            return Some("session_changed");
        }
        if record.generation_id != action.generation_id {
            return Some("generation_changed");
        }
        if record.execution_epoch != action.execution_epoch {
            return Some("epoch_changed");
        }
        match (record.observation_id, action.observation_id) {
            (Some(expected), Some(actual)) if expected == actual => None,
            (Some(_), _) => Some("observation_changed"),
            // A snapshot produced without an observation binding (legacy
            // non-direct view path) still requires a valid observation now.
            (None, Some(_)) => None,
            (None, None) => Some("observation_missing"),
        }
    }

    impl SnapshotHandleStore {
        pub fn new() -> Self {
            Self::default()
        }

        /// Starts a new unscoped snapshot bound to `(window_hwnd, pid)`, evicting
        /// the oldest record beyond [`SNAPSHOT_HISTORY_LIMIT`].
        pub fn begin_snapshot(&mut self, window_hwnd: isize, pid: u32) -> u32 {
            self.begin_snapshot_with_scope(None, window_hwnd, pid)
        }

        /// Starts a new snapshot bound to the caller's execution scope.
        pub fn begin_snapshot_scoped(
            &mut self,
            scope: ExecutionScope,
            window_hwnd: isize,
            pid: u32,
        ) -> u32 {
            self.begin_snapshot_with_scope(Some(scope), window_hwnd, pid)
        }

        fn begin_snapshot_with_scope(
            &mut self,
            scope: Option<ExecutionScope>,
            window_hwnd: isize,
            pid: u32,
        ) -> u32 {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            if self.next_seq == 0 {
                self.next_seq = 1;
            }
            self.snapshots.push_back(SnapshotRecord {
                seq,
                window_hwnd,
                pid,
                scope,
                elements: Vec::new(),
            });
            while self.snapshots.len() > SNAPSHOT_HISTORY_LIMIT {
                self.snapshots.pop_front();
            }
            seq
        }

        /// Records one emitted row, returning its reusable token.
        #[allow(clippy::too_many_arguments)]
        pub fn record_element(
            &mut self,
            snapshot_seq: u32,
            row: usize,
            window_hwnd: isize,
            pid: u32,
            element_pid: Option<u32>,
            handle: u64,
            role: &str,
            label: Option<&str>,
            is_password: bool,
            identity: Option<cua_a11y::NodeIdentity>,
        ) -> Option<String> {
            let record = self.snapshots.iter_mut().find(|r| r.seq == snapshot_seq)?;
            let token = format_snapshot_token(snapshot_seq, row);
            record.elements.push(SnapshotElement {
                token: token.clone(),
                snapshot_seq,
                row,
                window_hwnd,
                pid,
                element_pid,
                handle,
                role: role.to_owned(),
                label: label.map(str::to_owned),
                is_password,
                identity,
            });
            Some(token)
        }

        fn latest_record(
            &self,
            window_hwnd: isize,
            pid: Option<u32>,
            scope: Option<&ExecutionScope>,
        ) -> Option<&SnapshotRecord> {
            self.snapshots.iter().rev().find(|r| {
                if r.window_hwnd != window_hwnd || !pid.is_none_or(|pid| r.pid == pid) {
                    return false;
                }
                match scope {
                    Some(action) => r
                        .scope
                        .as_ref()
                        .is_some_and(|record| scope_stale_reason(record, action).is_none()),
                    None => true,
                }
            })
        }

        /// Candidate tokens from the latest snapshot bound to the foreground window.
        pub fn candidates_for(&self, window_hwnd: Option<isize>, pid: Option<u32>) -> Vec<String> {
            let Some(window_hwnd) = window_hwnd else {
                return Vec::new();
            };
            self.latest_record(window_hwnd, pid, None)
                .map(|record| record.elements.iter().take(32).map(|e| e.token.clone()).collect())
                .unwrap_or_default()
        }

        /// Candidate tokens from the latest snapshot matching `scope`.
        pub fn candidates_for_scoped(
            &self,
            window_hwnd: Option<isize>,
            pid: Option<u32>,
            scope: &ExecutionScope,
        ) -> Vec<String> {
            let Some(window_hwnd) = window_hwnd else {
                return Vec::new();
            };
            self.latest_record(window_hwnd, pid, Some(scope))
                .map(|record| record.elements.iter().take(32).map(|e| e.token.clone()).collect())
                .unwrap_or_default()
        }

        /// Resolves an issued unscoped token, or falls back to a unique exact
        /// label in the latest snapshot bound to the current foreground `(hwnd, pid)`.
        pub fn resolve_element(
            &self,
            element: &str,
            foreground_hwnd: Option<isize>,
            foreground_pid: Option<u32>,
        ) -> ElementLookup {
            self.resolve(element, foreground_hwnd, foreground_pid, None)
        }

        /// Resolves an issued token against the active execution scope. Any
        /// session, generation, execution epoch, or observation drift is stale.
        pub fn resolve_element_scoped(
            &self,
            element: &str,
            foreground_hwnd: Option<isize>,
            foreground_pid: Option<u32>,
            scope: &ExecutionScope,
        ) -> ElementLookup {
            self.resolve(element, foreground_hwnd, foreground_pid, Some(scope))
        }

        fn resolve(
            &self,
            element: &str,
            foreground_hwnd: Option<isize>,
            foreground_pid: Option<u32>,
            scope: Option<&ExecutionScope>,
        ) -> ElementLookup {
            let raw = element.trim();
            let candidates = || match scope {
                Some(scope) => self.candidates_for_scoped(foreground_hwnd, foreground_pid, scope),
                None => self.candidates_for(foreground_hwnd, foreground_pid),
            };
            if let Some((seq, row)) = parse_snapshot_token(raw) {
                let Some(record) = self.snapshots.iter().find(|r| r.seq == seq) else {
                    return ElementLookup::Stale {
                        reason: "snapshot_expired",
                        candidates: candidates(),
                    };
                };
                if let Some(action_scope) = scope {
                    let Some(record_scope) = record.scope.as_ref() else {
                        return ElementLookup::Stale {
                            reason: "scope_unbound",
                            candidates: candidates(),
                        };
                    };
                    if let Some(reason) = scope_stale_reason(record_scope, action_scope) {
                        return ElementLookup::Stale {
                            reason,
                            candidates: candidates(),
                        };
                    }
                }
                let Some(entry) = record.elements.iter().find(|e| e.row == row) else {
                    return ElementLookup::Stale {
                        reason: "element_removed",
                        candidates: candidates(),
                    };
                };
                if foreground_hwnd != Some(entry.window_hwnd) {
                    return ElementLookup::Stale {
                        reason: "window_changed",
                        candidates: candidates(),
                    };
                }
                if entry.pid != 0 && foreground_pid != Some(entry.pid) {
                    return ElementLookup::Stale {
                        reason: "process_changed",
                        candidates: candidates(),
                    };
                }
                return ElementLookup::Found(entry.clone());
            }
            if raw.is_empty() {
                return ElementLookup::NotFound;
            }
            let Some(foreground_hwnd) = foreground_hwnd else {
                return ElementLookup::NotFound;
            };
            let Some(record) = self.latest_record(foreground_hwnd, foreground_pid, scope) else {
                return ElementLookup::NotFound;
            };
            let matches: Vec<&SnapshotElement> = record
                .elements
                .iter()
                .filter(|entry| entry.label.as_deref() == Some(raw))
                .collect();
            match matches.as_slice() {
                [] => ElementLookup::NotFound,
                [only] => ElementLookup::Found((*only).clone()),
                many => ElementLookup::Ambiguous {
                    candidates: many.iter().map(|entry| entry.token.clone()).collect(),
                },
            }
        }
    }
}

#[cfg(feature = "byok")]
pub use snapshot::*;

/// Persistent single-thread worker owning one [`Win32AutomationHost`] (`IUIAutomation`)
/// so every accessibility summary and direct UIA action runs on the provider's own thread
/// with zero per-frame COM/UIA re-initialization.
pub(super) struct Win32A11yWorker {
    tx: std::sync::mpsc::Sender<A11yJob>,
}

enum A11yJob {
    Summary {
        window_id: Option<String>,
        config: cua_contract::EffectiveA11yConfig,
        scope: Option<ExecutionScope>,
        reply: tokio::sync::oneshot::Sender<cua_contract::AxSummary>,
    },
    #[cfg(feature = "byok")]
    Action {
        action: A11yAction,
        scope: ExecutionScope,
        cancel: CancellationToken,
        dispatch_started: Arc<AtomicBool>,
        reply: tokio::sync::oneshot::Sender<DesktopDirectOutcome>,
    },
}

#[cfg(feature = "byok")]
enum A11yAction {
    Press { element: String },
    Set { element: String, value: String },
    Focus { element: String },
}

pub(super) fn shared_worker() -> &'static Win32A11yWorker {
    static WORKER: OnceLock<Win32A11yWorker> = OnceLock::new();
    WORKER.get_or_init(Win32A11yWorker::spawn)
}

impl Win32A11yWorker {
    pub(super) fn spawn() -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<A11yJob>();
        let _ = std::thread::Builder::new()
            .name("deskdive-win32-a11y".into())
            .spawn(move || {
                let mut host: Option<Win32AutomationHost> = None;
                #[cfg(feature = "byok")]
                let mut store = SnapshotHandleStore::new();
                while let Ok(job) = rx.recv() {
                    match job {
                        A11yJob::Summary {
                            window_id,
                            config,
                            scope,
                            reply,
                        } => {
                            #[cfg(feature = "byok")]
                            let summary = run_a11y_snapshot(
                                &mut host,
                                &mut store,
                                window_id.as_deref(),
                                config,
                                scope,
                            );
                            #[cfg(not(feature = "byok"))]
                            let summary = {
                                let _ = scope;
                                run_a11y_snapshot(&mut host, window_id.as_deref(), config)
                            };
                            let _ = reply.send(summary);
                        }
                        #[cfg(feature = "byok")]
                        A11yJob::Action {
                            action,
                            scope,
                            cancel,
                            dispatch_started,
                            reply,
                        } => {
                            let outcome = run_a11y_action(
                                &mut host,
                                &mut store,
                                action,
                                &scope,
                                &cancel,
                                &dispatch_started,
                            );
                            let _ = reply.send(outcome);
                        }
                    }
                }
            });
        Self { tx }
    }

    pub(super) async fn summary(&self, window_id: Option<&str>, max_nodes: u32) -> cua_contract::AxSummary {
        self.summary_with_config(
            window_id,
            cua_contract::EffectiveA11yConfig {
                max_nodes,
                ..cua_contract::EffectiveA11yConfig::default()
            },
        )
        .await
    }

    pub(super) async fn summary_bounded(
        &self,
        window_id: Option<&str>,
        max_nodes: u32,
        max_depth: Option<u32>,
    ) -> cua_contract::AxSummary {
        self.summary_with_config(
            window_id,
            cua_contract::EffectiveA11yConfig {
                max_depth: max_depth.unwrap_or(cua_contract::DEFAULT_A11Y_MAX_DEPTH),
                max_nodes,
                ..cua_contract::EffectiveA11yConfig::default()
            },
        )
        .await
    }

    pub(super) async fn summary_with_config(
        &self,
        window_id: Option<&str>,
        config: cua_contract::EffectiveA11yConfig,
    ) -> cua_contract::AxSummary {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        #[cfg(feature = "byok")]
        let scope = snapshot::current_snapshot_scope();
        #[cfg(not(feature = "byok"))]
        let scope = None;
        if self
            .tx
            .send(A11yJob::Summary {
                window_id: window_id.map(str::to_owned),
                config,
                scope,
                reply: reply_tx,
            })
            .is_err()
        {
            return cua_contract::AxSummary {
                status: cua_contract::AxStatus::Unavailable,
                detail: Some("Win32 accessibility worker thread is unavailable".into()),
                ..Default::default()
            };
        }
        let timeout = std::time::Duration::from_millis(config.timeout_ms);
        match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(summary)) => summary,
            Ok(Err(_)) => cua_contract::AxSummary {
                status: cua_contract::AxStatus::Unavailable,
                detail: Some("Win32 accessibility snapshot dropped before completion".into()),
                ..Default::default()
            },
            Err(_) => cua_contract::AxSummary {
                status: cua_contract::AxStatus::TimedOut,
                detail: Some("Win32 accessibility snapshot timed out".into()),
                ..Default::default()
            },
        }
    }
}

fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn parse_hwnd_id(raw: &str) -> Option<isize> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        usize::from_str_radix(hex, 16).ok().map(|v| v as isize)
    } else {
        trimmed.parse::<isize>().ok()
    }
}

fn current_foreground_hwnd() -> Option<isize> {
    let hwnd = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
    (!hwnd.is_null()).then_some(hwnd as isize)
}

#[cfg(feature = "byok")]
fn window_process_id(hwnd: isize) -> Option<u32> {
    if hwnd == 0 {
        return None;
    }
    let raw = hwnd as windows_sys::Win32::Foundation::HWND;
    let mut pid = 0u32;
    let thread = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(raw, &mut pid)
    };
    (thread != 0 && pid != 0).then_some(pid)
}

fn window_title(hwnd: isize) -> Option<String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowTextLengthW, GetWindowTextW};
    let raw = hwnd as windows_sys::Win32::Foundation::HWND;
    let len = unsafe { GetWindowTextLengthW(raw) };
    if len <= 0 {
        return None;
    }
    let mut buf = vec![0u16; len as usize + 1];
    let copied = unsafe { GetWindowTextW(raw, buf.as_mut_ptr(), buf.len() as i32) };
    (copied > 0).then(|| String::from_utf16_lossy(&buf[..copied as usize]))
}

fn truncate_text(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn effective_a11y_budget(config: cua_contract::EffectiveA11yConfig) -> (usize, CaptureOptions) {
    let limit = config.max_nodes.clamp(1, cua_contract::A11Y_MAX_NODES_CAP) as usize;
    let depth = config.max_depth.clamp(1, cua_contract::A11Y_MAX_DEPTH_CAP) as usize;
    let max_nodes = limit.clamp(1, cua_a11y::win32_host::SNAPSHOT_MAX_ELEMENTS);
    let options = CaptureOptions::new()
        .max_depth(depth)
        .max_nodes(max_nodes)
        .timeout(std::time::Duration::from_millis(config.timeout_ms));
    (limit, options)
}

/// Structured truncation/incompleteness flags for a Win32 accessibility snapshot.
///
/// Any `true` field proves the returned `AxSummary.nodes` is not an exhaustive
/// walk of the window tree, so negative presence predicates (`ax_present(exists=false)`)
/// must treat zero hits as `Unknown` rather than `Matched`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Win32AxTruncation {
    pub by_nodes: bool,
    pub by_depth: bool,
    pub by_text: bool,
    pub by_summary_limit: bool,
    pub by_time: bool,
    pub by_cancel: bool,
}

impl Win32AxTruncation {
    #[must_use]
    pub const fn from_flags(
        by_nodes: bool,
        by_depth: bool,
        by_text: bool,
        by_summary_limit: bool,
        by_time: bool,
        by_cancel: bool,
    ) -> Self {
        Self {
            by_nodes,
            by_depth,
            by_text,
            by_summary_limit,
            by_time,
            by_cancel,
        }
    }

    #[must_use]
    pub const fn is_incomplete(&self) -> bool {
        self.by_nodes
            || self.by_depth
            || self.by_text
            || self.by_summary_limit
            || self.by_time
            || self.by_cancel
    }

    #[must_use]
    pub fn format_detail(&self) -> Option<String> {
        if !self.is_incomplete() {
            return None;
        }
        let mut reasons = Vec::new();
        if self.by_nodes {
            reasons.push("by_nodes");
        }
        if self.by_depth {
            reasons.push("by_depth");
        }
        if self.by_text {
            reasons.push("by_text");
        }
        if self.by_summary_limit {
            reasons.push("by_summary_limit");
        }
        if self.by_time {
            reasons.push("by_time");
        }
        if self.by_cancel {
            reasons.push("by_cancel");
        }
        Some(format!(
            "ax_tree_truncated: incomplete accessibility snapshot ({})",
            reasons.join(",")
        ))
    }
}

#[cfg(feature = "byok")]
#[allow(clippy::too_many_arguments)]
fn summarize_visible_elements(
    elements: Vec<(ElementData, Option<cua_a11y::NodeIdentity>)>,
    limit: usize,
    text_cap_chars: usize,
    store: &mut SnapshotHandleStore,
    snapshot_seq: u32,
    window_hwnd: isize,
    window_pid: u32,
) -> (Vec<cua_contract::AxNodeSummary>, bool) {
    let mut nodes = Vec::with_capacity(elements.len().min(limit));
    let mut summary_truncated = false;
    for (el, identity) in elements {
        if !el.states.visible {
            continue;
        }
        if nodes.len() >= limit {
            summary_truncated = true;
            break;
        }
        let is_password = el.states.password;
        let role = serde_json::to_value(el.role)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{:?}", el.role).to_ascii_lowercase());
        let label = el
            .name
            .as_deref()
            .map(|s| truncate_text(s, text_cap_chars))
            .filter(|s| !s.is_empty());
        let row = nodes.len();
        let node_ref = store
            .record_element(
                snapshot_seq,
                row,
                window_hwnd,
                window_pid,
                el.pid,
                el.handle,
                &role,
                label.as_deref(),
                is_password,
                identity,
            )
            .unwrap_or_else(|| format_snapshot_token(snapshot_seq, row));
        // Never leak password control values into wire summaries.
        let value = if is_password {
            None
        } else {
            el.value
                .as_deref()
                .map(|s| truncate_text(s, text_cap_chars))
                .filter(|s| !s.is_empty())
        };
        let mut states = Vec::new();
        if !el.states.enabled {
            states.push("disabled".into());
        }
        if el.states.focused {
            states.push("focused".into());
        }
        if el.states.editable {
            states.push("editable".into());
        }
        if el.states.selected {
            states.push("selected".into());
        }
        if el.states.modal {
            states.push("modal".into());
        }
        if el.states.required {
            states.push("required".into());
        }
        if el.states.busy {
            states.push("busy".into());
        }
        if is_password {
            states.push("password".into());
        }
        let bounds = el.bounds.map(|r| Rect {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        });
        nodes.push(cua_contract::AxNodeSummary {
            node_ref,
            role,
            label,
            value,
            states,
            bounds,
            is_password,
        });
    }
    (nodes, summary_truncated)
}

#[cfg(not(feature = "byok"))]
fn summarize_visible_elements(
    elements: Vec<ElementData>,
    limit: usize,
    text_cap_chars: usize,
) -> (Vec<cua_contract::AxNodeSummary>, bool) {
    let mut nodes = Vec::with_capacity(elements.len().min(limit));
    let mut summary_truncated = false;
    for el in elements {
        if !el.states.visible {
            continue;
        }
        if nodes.len() >= limit {
            summary_truncated = true;
            break;
        }
        let is_password = el.states.password;
        let role = serde_json::to_value(el.role)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{:?}", el.role).to_ascii_lowercase());
        let node_ref = el
            .stable_id
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("uia:{:#x}", el.handle));
        let label = el
            .name
            .as_deref()
            .map(|s| truncate_text(s, text_cap_chars))
            .filter(|s| !s.is_empty());
        // Never leak password control values into wire summaries.
        let value = if is_password {
            None
        } else {
            el.value
                .as_deref()
                .map(|s| truncate_text(s, text_cap_chars))
                .filter(|s| !s.is_empty())
        };
        let mut states = Vec::new();
        if !el.states.enabled {
            states.push("disabled".into());
        }
        if el.states.focused {
            states.push("focused".into());
        }
        if el.states.editable {
            states.push("editable".into());
        }
        if el.states.selected {
            states.push("selected".into());
        }
        if el.states.modal {
            states.push("modal".into());
        }
        if el.states.required {
            states.push("required".into());
        }
        if el.states.busy {
            states.push("busy".into());
        }
        if is_password {
            states.push("password".into());
        }
        let bounds = el.bounds.map(|r| Rect {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        });
        nodes.push(cua_contract::AxNodeSummary {
            node_ref,
            role,
            label,
            value,
            states,
            bounds,
            is_password,
        });
    }
    (nodes, summary_truncated)
}

fn run_a11y_snapshot(
    host_slot: &mut Option<Win32AutomationHost>,
    #[cfg(feature = "byok")] store: &mut SnapshotHandleStore,
    requested_window_id: Option<&str>,
    config: cua_contract::EffectiveA11yConfig,
    #[cfg(feature = "byok")] scope: Option<ExecutionScope>,
) -> cua_contract::AxSummary {
    let sampled_at_ms = unix_ms_now();
    let fg_before = current_foreground_hwnd();
    let (target_hwnd, require_fg_match) = match requested_window_id {
        Some(raw) if !raw.trim().is_empty() => match parse_hwnd_id(raw) {
            Some(hwnd) => (hwnd, fg_before == Some(hwnd)),
            None => {
                return cua_contract::AxSummary {
                    status: cua_contract::AxStatus::Unavailable,
                    sampled_at_ms,
                    detail: Some(format!("Invalid Win32 window handle '{raw}'")),
                    ..Default::default()
                };
            }
        },
        _ => match fg_before {
            Some(hwnd) => (hwnd, true),
            None => {
                return cua_contract::AxSummary {
                    status: cua_contract::AxStatus::Unavailable,
                    sampled_at_ms,
                    detail: Some("No foreground window available for accessibility summary".into()),
                    ..Default::default()
                };
            }
        },
    };
    let win_id = format!("{:#x}", target_hwnd as usize);
    let title = window_title(target_hwnd);
    #[cfg(feature = "byok")]
    let target_pid = window_process_id(target_hwnd).unwrap_or(0);

    let host = match host_slot {
        Some(existing) => existing,
        None => match Win32AutomationHost::new() {
            Ok(created) => host_slot.insert(created),
            Err(err) => {
                return cua_contract::AxSummary {
                    status: cua_contract::AxStatus::Unavailable,
                    window_id: Some(win_id),
                    window_title: title,
                    sampled_at_ms,
                    detail: Some(err),
                    nodes: Vec::new(),
                };
            }
        },
    };

    if let Err(err) = host.check_uipi_target(target_hwnd, "accessibility_snapshot") {
        let status = match err {
            BridgeError::PermissionDenied(_) => cua_contract::AxStatus::Denied,
            _ => cua_contract::AxStatus::Unavailable,
        };
        return cua_contract::AxSummary {
            status,
            window_id: Some(win_id),
            window_title: title,
            sampled_at_ms,
            detail: Some(err.to_string()),
            nodes: Vec::new(),
        };
    }

    let (limit, capture_options) = effective_a11y_budget(config);
    let capture = match host.snapshot_window_bounded(target_hwnd, &capture_options) {
        Ok(capture) => capture,
        Err(err) => {
            return cua_contract::AxSummary {
                status: cua_contract::AxStatus::Unavailable,
                window_id: Some(win_id),
                window_title: title,
                sampled_at_ms,
                detail: Some(err),
                nodes: Vec::new(),
            };
        }
    };

    if require_fg_match && current_foreground_hwnd() != Some(target_hwnd) {
        return cua_contract::AxSummary {
            status: cua_contract::AxStatus::WindowChanged,
            window_id: Some(win_id),
            window_title: title,
            sampled_at_ms,
            detail: Some("Foreground window changed during accessibility snapshot".into()),
            nodes: Vec::new(),
        };
    }

    if capture.truncated.by_time {
        return cua_contract::AxSummary {
            status: cua_contract::AxStatus::TimedOut,
            window_id: Some(win_id),
            window_title: title,
            sampled_at_ms,
            detail: Some("Win32 accessibility snapshot timed out".into()),
            nodes: Vec::new(),
        };
    }

    let capture_truncated = capture.truncated;

    #[cfg(feature = "byok")]
    let (nodes, summary_truncated) = {
        let elements: Vec<(ElementData, Option<cua_a11y::NodeIdentity>)> = capture
            .nodes
            .into_iter()
            .map(|node| {
                let identity = node.element.identity().ok();
                (node.element.data().clone(), identity)
            })
            .collect();
        let snapshot_seq = match scope {
            Some(scope) => store.begin_snapshot_scoped(scope, target_hwnd, target_pid),
            None => store.begin_snapshot(target_hwnd, target_pid),
        };
        summarize_visible_elements(
            elements,
            limit,
            config.text_cap_chars,
            store,
            snapshot_seq,
            target_hwnd,
            target_pid,
        )
    };
    #[cfg(not(feature = "byok"))]
    let (nodes, summary_truncated) = {
        let elements: Vec<ElementData> = capture
            .nodes
            .into_iter()
            .map(|node| node.element.data().clone())
            .collect();
        summarize_visible_elements(elements, limit, config.text_cap_chars)
    };

    let truncation = Win32AxTruncation::from_flags(
        capture_truncated.by_nodes,
        capture_truncated.by_depth,
        capture_truncated.by_text,
        summary_truncated,
        capture_truncated.by_time,
        capture_truncated.by_cancel,
    );

    cua_contract::AxSummary {
        status: cua_contract::AxStatus::Ok,
        window_id: Some(win_id),
        window_title: title,
        sampled_at_ms,
        detail: truncation.format_detail(),
        nodes,
    }
}

#[cfg(feature = "byok")]
impl Win32A11yWorker {
    async fn run_action(
        &self,
        action: A11yAction,
        scope: ExecutionScope,
        cancel: CancellationToken,
    ) -> DesktopDirectOutcome {
        let requested = match &action {
            A11yAction::Press { element }
            | A11yAction::Set { element, .. }
            | A11yAction::Focus { element } => element.clone(),
        };
        if cancel.is_cancelled() {
            return cancelled_before_dispatch_outcome(&requested);
        }
        let dispatch_started = Arc::new(AtomicBool::new(false));
        let action_cancel = cancel.child_token();
        let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel();
        if self
            .tx
            .send(A11yJob::Action {
                action,
                scope,
                cancel: action_cancel.clone(),
                dispatch_started: Arc::clone(&dispatch_started),
                reply: reply_tx,
            })
            .is_err()
        {
            return action_error_outcome(
                "accessibility_unavailable",
                "Win32 accessibility worker thread is unavailable",
                Some(&requested),
                Vec::new(),
            );
        }
        let timeout = tokio::time::sleep(std::time::Duration::from_millis(5000));
        tokio::pin!(timeout);
        tokio::select! {
            biased;
            result = &mut reply_rx => match result {
                Ok(outcome) => outcome,
                Err(_) => {
                    if dispatch_started.load(Ordering::Acquire) {
                        unknown_delivery_outcome(
                            &requested,
                            "accessibility_unavailable",
                            "Win32 accessibility action ended after dispatch started; delivery outcome is unknown",
                        )
                    } else {
                        action_error_outcome(
                            "accessibility_unavailable",
                            "Win32 accessibility action dropped before completion",
                            Some(&requested),
                            Vec::new(),
                        )
                    }
                }
            },
            _ = cancel.cancelled() => {
                action_cancel.cancel();
                if dispatch_started.load(Ordering::Acquire) {
                    unknown_delivery_outcome(
                        &requested,
                        "cancelled",
                        "Accessibility action was cancelled after dispatch started; delivery outcome is unknown",
                    )
                } else {
                    cancelled_before_dispatch_outcome(&requested)
                }
            }
            _ = &mut timeout => {
                action_cancel.cancel();
                if dispatch_started.load(Ordering::Acquire) {
                    unknown_delivery_outcome(
                        &requested,
                        "accessibility_timeout",
                        "Win32 accessibility action timed out after dispatch started; delivery outcome is unknown",
                    )
                } else {
                    action_error_outcome(
                        "accessibility_timeout",
                        "Win32 accessibility action timed out before dispatch",
                        Some(&requested),
                        Vec::new(),
                    )
                }
            }
        }
    }

    pub(super) async fn press(
        &self,
        element: &str,
        scope: ExecutionScope,
        cancel: CancellationToken,
    ) -> DesktopDirectOutcome {
        self.run_action(
            A11yAction::Press {
                element: element.to_owned(),
            },
            scope,
            cancel,
        )
        .await
    }

    pub(super) async fn set(
        &self,
        element: &str,
        value: &str,
        scope: ExecutionScope,
        cancel: CancellationToken,
    ) -> DesktopDirectOutcome {
        self.run_action(
            A11yAction::Set {
                element: element.to_owned(),
                value: value.to_owned(),
            },
            scope,
            cancel,
        )
        .await
    }

    pub(super) async fn focus(
        &self,
        element: &str,
        scope: ExecutionScope,
        cancel: CancellationToken,
    ) -> DesktopDirectOutcome {
        self.run_action(
            A11yAction::Focus {
                element: element.to_owned(),
            },
            scope,
            cancel,
        )
        .await
    }
}

/// Direct UI press through the process-wide single UIA worker.
#[cfg(feature = "byok")]
pub async fn press_element(
    element: &str,
    scope: ExecutionScope,
    cancel: CancellationToken,
) -> DesktopDirectOutcome {
    shared_worker().press(element, scope, cancel).await
}

/// Direct UI value set through the process-wide single UIA worker.
#[cfg(feature = "byok")]
pub async fn set_element(
    element: &str,
    value: &str,
    scope: ExecutionScope,
    cancel: CancellationToken,
) -> DesktopDirectOutcome {
    shared_worker().set(element, value, scope, cancel).await
}

/// Direct UI element focus through the process-wide single UIA worker.
#[cfg(feature = "byok")]
pub async fn focus_element(
    element: &str,
    scope: ExecutionScope,
    cancel: CancellationToken,
) -> DesktopDirectOutcome {
    shared_worker().focus(element, scope, cancel).await
}

/// Pure outcome builder for confirmed/unconfirmed UI focus by element identity.
#[cfg(feature = "byok")]
pub fn direct_outcome_for_focus(element: &str, focused: bool) -> DesktopDirectOutcome {
    let mut outcome = DesktopDirectOutcome {
        ok: focused,
        route: "accessibility".into(),
        state: "executed".into(),
        executed: 1,
        effect: if focused { "confirmed" } else { "unverifiable" }.into(),
        element: Some(element.to_owned()),
        focused: Some(focused),
        ..Default::default()
    };
    outcome.evidence.push(DirectEvidenceItem {
        kind: "uia_focus".into(),
        detail: if focused {
            "focused state confirmed on the same live element identity".into()
        } else {
            "SetFocus completed but focused state was not confirmed on the same identity".into()
        },
    });
    if !focused {
        outcome.error = Some(DirectActionError {
            code: "focus_not_confirmed".into(),
            hint: "SetFocus was delivered, but the element did not confirm keyboard focus.".into(),
            field: None,
            failed_index: None,
            candidates: Vec::new(),
        });
    }
    outcome
}

/// Pure outcome builder for UI value writes: password fields return delivery-only
/// status and never echo the supplied value or any readback; readable non-password
/// fields report `matched` plus the observed readback.
#[cfg(feature = "byok")]
pub fn direct_outcome_for_set(
    element: &str,
    is_password: bool,
    expected: &str,
    delivered: bool,
    readback: Option<&str>,
) -> DesktopDirectOutcome {
    if !delivered {
        return action_error_outcome(
            "unsupported_action",
            "Element does not expose a writable value pattern",
            Some(element),
            Vec::new(),
        );
    }
    let mut outcome = DesktopDirectOutcome {
        ok: true,
        route: "accessibility".into(),
        state: "executed".into(),
        executed: 1,
        effect: "unverifiable".into(),
        element: Some(element.to_owned()),
        ..Default::default()
    };
    if is_password {
        outcome.evidence.push(DirectEvidenceItem {
            kind: "uia_set".into(),
            detail: "password value delivered; readback withheld".into(),
        });
        return outcome;
    }
    match readback {
        Some(observed) if set_readback_matches(expected, observed) => {
            outcome.effect = "confirmed".into();
            outcome.matched = Some(true);
            outcome.readback = Some(observed.to_owned());
            outcome.evidence.push(DirectEvidenceItem {
                kind: "uia_set".into(),
                detail: "value delivered and readback matched".into(),
            });
        }
        Some(observed) => {
            outcome.ok = false;
            outcome.effect = "suspected_noop".into();
            outcome.matched = Some(false);
            outcome.readback = Some(observed.to_owned());
            outcome.evidence.push(DirectEvidenceItem {
                kind: "uia_set".into(),
                detail: "value delivered but readback differed".into(),
            });
            outcome.error = Some(DirectActionError {
                code: "readback_mismatch".into(),
                hint: "The field value did not match after the write; inspect the control before continuing."
                    .into(),
                field: None,
                failed_index: None,
                candidates: Vec::new(),
            });
        }
        None => {
            outcome.evidence.push(DirectEvidenceItem {
                kind: "uia_set".into(),
                detail: "value delivered; readback unavailable".into(),
            });
        }
    }
    outcome
}

#[cfg(feature = "byok")]
fn set_readback_matches(expected: &str, observed: &str) -> bool {
    let normalized = value_write::without_terminal_paragraph(observed.to_owned(), expected);
    if normalized == expected {
        return true;
    }
    match (
        value_write::parse_finite_f64(expected),
        value_write::parse_finite_f64(&normalized),
    ) {
        (Some(expected), Some(observed)) => expected == observed,
        _ => false,
    }
}

#[cfg(feature = "byok")]
fn action_error_outcome(
    code: &str,
    hint: impl Into<String>,
    element: Option<&str>,
    candidates: Vec<String>,
) -> DesktopDirectOutcome {
    let mut outcome = DesktopDirectOutcome {
        ok: false,
        route: "accessibility".into(),
        state: "not_executed".into(),
        executed: 0,
        effect: "refused".into(),
        element: element.map(str::to_owned),
        ..Default::default()
    };
    outcome.error = Some(DirectActionError {
        code: code.into(),
        hint: hint.into(),
        field: element.is_none().then(|| "element".into()),
        failed_index: None,
        candidates,
    });
    outcome
}

#[cfg(feature = "byok")]
fn map_action_bridge_error(
    error: BridgeError,
    element: &str,
    candidates: Vec<String>,
) -> DesktopDirectOutcome {
    match error {
        BridgeError::PermissionDenied(message) => action_error_outcome(
            "uipi_elevated_window",
            format!("Target window is elevated or unreadable: {message}"),
            Some(element),
            Vec::new(),
        ),
        BridgeError::Stale(message) => action_error_outcome(
            "stale_element",
            format!("Element is stale ({message}); refresh and use a candidate token."),
            Some(element),
            candidates,
        ),
        BridgeError::NotSupported(message) => {
            action_error_outcome("unsupported_action", message, Some(element), Vec::new())
        }
        BridgeError::Backend(message) => action_error_outcome(
            "backend_error",
            format!("UIA action failed: {message}"),
            Some(element),
            Vec::new(),
        ),
    }
}

#[cfg(feature = "byok")]
fn action_error_from_action_error(
    error: ActionError,
    element: &str,
    candidates: Vec<String>,
) -> DesktopDirectOutcome {
    let bridge_kind = error.details.get("bridge_kind").and_then(|value| value.as_str());
    let (code, hint) = match error.code {
        ActionErrorCode::PermissionDenied => (
            "uipi_elevated_window",
            format!("Target window is elevated or unreadable: {}", error.message),
        ),
        ActionErrorCode::PolicyDenied => (
            "unsupported_action",
            "Element exposes no InvokePattern, native button, or primary legacy default action"
                .to_owned(),
        ),
        ActionErrorCode::DeadlineExceeded => ("accessibility_timeout", error.message.clone()),
        ActionErrorCode::InvalidArgs => ("invalid_input", error.message.clone()),
        ActionErrorCode::Covered => ("covered", error.message.clone()),
        ActionErrorCode::ActionFailed => match bridge_kind {
            Some("cancelled") => return cancelled_before_dispatch_outcome(element),
            Some("stale") => (
                "stale_element",
                format!(
                    "Element is stale ({}); refresh and use a candidate token.",
                    error.message
                ),
            ),
            _ => ("action_failed", error.message.clone()),
        },
        ActionErrorCode::Backend => match bridge_kind {
            Some("not_supported") => ("unsupported_action", error.message.clone()),
            _ => ("backend_error", format!("UIA action failed: {}", error.message)),
        },
    };
    match error.delivery {
        DeliveryDisposition::NotDelivered => {
            action_error_outcome(&code, hint, Some(element), candidates)
        }
        DeliveryDisposition::DeliveredUnverified => {
            let mut outcome = DesktopDirectOutcome {
                ok: false,
                route: "accessibility".into(),
                state: "executed".into(),
                executed: 1,
                effect: "unverifiable".into(),
                element: Some(element.to_owned()),
                ..Default::default()
            };
            outcome.evidence.push(DirectEvidenceItem {
                kind: "uia_action".into(),
                detail: format!("delivered without verified effect: {}", error.message),
            });
            outcome.error = Some(DirectActionError {
                code: code.to_string(),
                hint,
                field: None,
                failed_index: None,
                candidates,
            });
            outcome
        }
        DeliveryDisposition::Unknown => unknown_delivery_outcome(element, &code, hint),
    }
}

#[cfg(feature = "byok")]
fn unknown_delivery_outcome(
    element: &str,
    code: &str,
    hint: impl Into<String>,
) -> DesktopDirectOutcome {
    let mut outcome = DesktopDirectOutcome {
        ok: false,
        route: "accessibility".into(),
        state: "unknown".into(),
        executed: 1,
        effect: "unknown".into(),
        element: Some(element.to_owned()),
        ..Default::default()
    };
    outcome.evidence.push(DirectEvidenceItem {
        kind: "in_flight_unknown".into(),
        detail: "Dispatch started before cancellation or timeout; delivery outcome is unknown"
            .into(),
    });
    outcome.error = Some(DirectActionError {
        code: code.into(),
        hint: hint.into(),
        field: None,
        failed_index: None,
        candidates: Vec::new(),
    });
    outcome
}

#[cfg(feature = "byok")]
fn cancelled_action_error() -> ActionError {
    ActionError::new(
        ActionErrorCode::ActionFailed,
        "Accessibility action was cancelled before dispatch; nothing was executed",
    )
    .not_delivered()
    .with_details(serde_json::json!({ "bridge_kind": "cancelled" }))
}

/// Wraps a UIA delivery backend so read-only capability probes stay free of
/// `dispatch_started` latching and every actual mutation re-checks `cancel`
/// right before crossing the side-effect boundary (D07).
#[cfg(feature = "byok")]
struct CancellableUiaBackend<'a, B> {
    inner: &'a B,
    cancel: &'a tokio_util::sync::CancellationToken,
    dispatch_started: &'a std::sync::atomic::AtomicBool,
}

#[cfg(feature = "byok")]
impl<'a, B> CancellableUiaBackend<'a, B> {
    fn check_not_cancelled(&self) -> Result<(), ActionError> {
        if self.cancel.is_cancelled() {
            Err(cancelled_action_error())
        } else {
            Ok(())
        }
    }

    fn begin_mutation(&self) -> Result<(), ActionError> {
        self.check_not_cancelled()?;
        self.dispatch_started
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

#[cfg(feature = "byok")]
impl<B: UiaClickBackend> UiaClickBackend for CancellableUiaBackend<'_, B> {
    fn verify_target_uipi(&self, target: &UiaTarget, operation: &str) -> Result<(), ActionError> {
        self.check_not_cancelled()?;
        self.inner.verify_target_uipi(target, operation)
    }

    fn native_button_handle(&self, target: &UiaTarget) -> Result<Option<(isize, u32)>, ActionError> {
        self.check_not_cancelled()?;
        let res = self.inner.native_button_handle(target)?;
        self.check_not_cancelled()?;
        Ok(res)
    }

    fn click_native_button(
        &self,
        hwnd: isize,
        expected_pid: u32,
        expected_root_hwnd: isize,
        deadline: Deadline,
    ) -> Result<bool, ActionError> {
        self.begin_mutation()?;
        self.inner
            .click_native_button(hwnd, expected_pid, expected_root_hwnd, deadline)
    }

    fn invoke_pattern_available(&self, target: &UiaTarget) -> Result<bool, ActionError> {
        self.check_not_cancelled()?;
        let res = self.inner.invoke_pattern_available(target)?;
        self.check_not_cancelled()?;
        Ok(res)
    }

    fn invoke(&self, target: &UiaTarget) -> Result<bool, ActionError> {
        self.begin_mutation()?;
        self.inner.invoke(target)
    }

    fn legacy_default_action(&self, target: &UiaTarget) -> Result<Option<String>, ActionError> {
        self.check_not_cancelled()?;
        let res = self.inner.legacy_default_action(target)?;
        self.check_not_cancelled()?;
        Ok(res)
    }

    fn perform_legacy_default_action(&self, target: &UiaTarget) -> Result<bool, ActionError> {
        self.begin_mutation()?;
        self.inner.perform_legacy_default_action(target)
    }

    fn hit_identity(&self, x: i32, y: i32) -> Result<HitIdentity, ActionError> {
        self.check_not_cancelled()?;
        let res = self.inner.hit_identity(x, y)?;
        self.check_not_cancelled()?;
        Ok(res)
    }

    fn foreground_click(
        &self,
        x: i32,
        y: i32,
        button: cua_contract::MouseButton,
        deadline: Deadline,
    ) -> Result<(), ActionError> {
        self.begin_mutation()?;
        self.inner.foreground_click(x, y, button, deadline)
    }
}

#[cfg(feature = "byok")]
impl<B: UiaValueBackend> UiaValueBackend for CancellableUiaBackend<'_, B> {
    fn verify_target_uipi(&self, target: &UiaTarget, operation: &str) -> Result<(), ActionError> {
        self.check_not_cancelled()?;
        self.inner.verify_target_uipi(target, operation)
    }

    fn native_edit_window(&self, target: &UiaTarget) -> Result<Option<NativeEditWindow>, ActionError> {
        self.check_not_cancelled()?;
        let res = self.inner.native_edit_window(target)?;
        if res.is_some() {
            // `value_write::set_value_steps` immediately passes `Some(window)` to
            // `replace_text`, so gate and mark dispatch right before returning it.
            self.begin_mutation()?;
        } else {
            self.check_not_cancelled()?;
        }
        Ok(res)
    }

    fn class_name(&self, target: &UiaTarget) -> Result<Option<String>, ActionError> {
        self.inner.class_name(target)
    }

    fn is_password_element(&self, target: &UiaTarget) -> Result<bool, ActionError> {
        self.inner.is_password_element(target)
    }

    fn value_pattern_writable(&self, target: &UiaTarget) -> Result<bool, ActionError> {
        self.check_not_cancelled()?;
        let res = self.inner.value_pattern_writable(target)?;
        self.check_not_cancelled()?;
        Ok(res)
    }

    fn range_value_pattern_writable(&self, target: &UiaTarget) -> Result<bool, ActionError> {
        self.check_not_cancelled()?;
        let res = self.inner.range_value_pattern_writable(target)?;
        self.check_not_cancelled()?;
        Ok(res)
    }

    fn set_value_pattern(&self, target: &UiaTarget, value: &str) -> Result<bool, ActionError> {
        self.begin_mutation()?;
        self.inner.set_value_pattern(target, value)
    }

    fn set_range_value_pattern(&self, target: &UiaTarget, value: f64) -> Result<bool, ActionError> {
        self.begin_mutation()?;
        self.inner.set_range_value_pattern(target, value)
    }

    fn set_legacy_value(&self, target: &UiaTarget, value: &str) -> Result<bool, ActionError> {
        self.begin_mutation()?;
        self.inner.set_legacy_value(target, value)
    }

    fn read_value_gated(&self, target: &UiaTarget) -> Result<Option<String>, ActionError> {
        self.inner.read_value_gated(target)
    }

    fn read_numeric_value(&self, target: &UiaTarget) -> Result<Option<f64>, ActionError> {
        self.inner.read_numeric_value(target)
    }
}

#[cfg(feature = "byok")]
fn cancelled_before_dispatch_outcome(element: &str) -> DesktopDirectOutcome {
    action_error_outcome(
        "cancelled",
        "Accessibility action was cancelled before dispatch; nothing was executed",
        Some(element),
        Vec::new(),
    )
}

#[cfg(feature = "byok")]
fn read_back_value(
    host: &Win32AutomationHost,
    target: &UiaTarget,
    expected: &str,
) -> Option<String> {
    if let Some(observed) = host.read_value_gated(target).ok().flatten() {
        return Some(observed);
    }
    if value_write::parse_finite_f64(expected).is_some() {
        return host
            .read_numeric_value(target)
            .ok()
            .flatten()
            .map(|value| value.to_string());
    }
    None
}

#[cfg(feature = "byok")]
fn press_success_outcome(element: &str, settled_label: &str) -> DesktopDirectOutcome {
    let mut outcome = DesktopDirectOutcome {
        ok: true,
        route: "accessibility".into(),
        state: "executed".into(),
        executed: 1,
        effect: "unverifiable".into(),
        element: Some(element.to_owned()),
        ..Default::default()
    };
    outcome.evidence.push(DirectEvidenceItem {
        kind: "uia_press".into(),
        detail: format!("delivery chain settled via {settled_label}"),
    });
    outcome
}

#[cfg(feature = "byok")]
fn run_a11y_action(
    host_slot: &mut Option<Win32AutomationHost>,
    store: &mut SnapshotHandleStore,
    action: A11yAction,
    scope: &ExecutionScope,
    cancel: &CancellationToken,
    dispatch_started: &AtomicBool,
) -> DesktopDirectOutcome {
    let requested = match &action {
        A11yAction::Press { element }
        | A11yAction::Set { element, .. }
        | A11yAction::Focus { element } => element.clone(),
    };
    if cancel.is_cancelled() {
        return cancelled_before_dispatch_outcome(&requested);
    }
    let Some(foreground) = current_foreground_hwnd() else {
        return action_error_outcome(
            "no_foreground_window",
            "No foreground window is available for an accessibility action",
            Some(&requested),
            Vec::new(),
        );
    };
    let foreground_pid = window_process_id(foreground);
    let entry = match store.resolve_element_scoped(&requested, Some(foreground), foreground_pid, scope) {
        ElementLookup::Found(entry) => entry,
        ElementLookup::NotFound => {
            return action_error_outcome(
                "not_found",
                "Element reference was not found in the current accessibility snapshot; refresh and retry.",
                Some(&requested),
                Vec::new(),
            );
        }
        ElementLookup::Ambiguous { candidates } => {
            return action_error_outcome(
                "ambiguous_element",
                "Multiple accessibility elements share that label; use one of the candidate tokens.",
                Some(&requested),
                candidates,
            );
        }
        ElementLookup::Stale { reason, candidates } => {
            return action_error_outcome(
                "stale_element",
                format!("Element reference is stale ({reason}); refresh and use a candidate token."),
                Some(&requested),
                candidates,
            );
        }
    };
    let fresh_candidates = || store.candidates_for_scoped(Some(foreground), foreground_pid, scope);
    let host = match host_slot {
        Some(existing) => existing,
        None => match Win32AutomationHost::new() {
            Ok(created) => host_slot.insert(created),
            Err(error) => {
                return action_error_outcome(
                    "accessibility_unavailable",
                    format!("Win32 accessibility host unavailable: {error}"),
                    Some(&entry.token),
                    Vec::new(),
                );
            }
        },
    };
    if cancel.is_cancelled() {
        return cancelled_before_dispatch_outcome(&entry.token);
    }
    if root_window_of(entry.window_hwnd).is_none()
        || !hwnd_belongs_to_target(entry.window_hwnd, entry.pid, entry.window_hwnd)
        || current_foreground_hwnd() != Some(entry.window_hwnd)
    {
        return action_error_outcome(
            "stale_element",
            "Target window changed or closed since the snapshot; refresh and use a candidate token.",
            Some(&entry.token),
            fresh_candidates(),
        );
    }
    let target = UiaTarget {
        window_hwnd: entry.window_hwnd,
        pid: entry.pid,
        handle: entry.handle,
    };
    let bridge_target = bridge_target(&target);
    let live_identity = match host.bridge().live_identity_for(&bridge_target, entry.element_pid) {
        Ok(identity) => identity,
        Err(error) => {
            return map_action_bridge_error(error, &entry.token, fresh_candidates());
        }
    };
    if entry
        .identity
        .as_ref()
        .is_some_and(|expected| expected != &live_identity)
    {
        return action_error_outcome(
            "stale_element",
            "Element identity changed since the snapshot; refresh and use a candidate token.",
            Some(&entry.token),
            fresh_candidates(),
        );
    }
    if current_foreground_hwnd() != Some(entry.window_hwnd) {
        return action_error_outcome(
            "stale_element",
            "Foreground window changed before the action; refresh and use a candidate token.",
            Some(&entry.token),
            fresh_candidates(),
        );
    }
    let authorized = match AuthorizedTarget::authorize(target, TargetLanding::Original, None) {
        Ok(authorized) => authorized,
        Err(error) => {
            return action_error_from_action_error(error, &entry.token, fresh_candidates());
        }
    };
    let is_password = if matches!(action, A11yAction::Set { .. }) {
        if entry.is_password {
            true
        } else {
            match host.is_password_element(authorized.target()) {
                Ok(flag) => flag,
                Err(error) => {
                    return action_error_from_action_error(error, &entry.token, fresh_candidates());
                }
            }
        }
    } else {
        false
    };
    if cancel.is_cancelled() {
        return cancelled_before_dispatch_outcome(&entry.token);
    }
    let policy = InteractionPolicy::from_operation_mode(cua_contract::OperationMode::BackgroundStrict);
    let deadline = Deadline::after(std::time::Duration::from_secs(5));
    let guarded = CancellableUiaBackend {
        inner: host,
        cancel,
        dispatch_started,
    };
    match action {
        A11yAction::Press { .. } => match window_click::deliver_window_click(
            &guarded,
            authorized.target(),
            (0, 0),
            cua_contract::MouseButton::Left,
            policy,
            deadline,
        ) {
            Ok(steps) => {
                let label = steps
                    .last()
                    .map(|step| step.label())
                    .unwrap_or("semantic_action");
                press_success_outcome(&entry.token, label)
            }
            Err(error) => {
                action_error_from_action_error(error, &entry.token, fresh_candidates())
            }
        },
        A11yAction::Set { ref value, .. } => match value_write::set_value_steps(
            &guarded,
            authorized.target(),
            value,
            policy,
            deadline,
        ) {
            Ok(steps) => {
                let settled = steps
                    .last()
                    .map(|step| step.outcome())
                    .unwrap_or(DeliveryOutcome::NotDelivered);
                match settled {
                    DeliveryOutcome::NotDelivered => action_error_outcome(
                        "unsupported_action",
                        "Element does not expose a writable value pattern",
                        Some(&entry.token),
                        Vec::new(),
                    ),
                    DeliveryOutcome::DeliveredVerified => {
                        let readback = if is_password {
                            None
                        } else {
                            read_back_value(host, authorized.target(), value)
                        };
                        direct_outcome_for_set(
                            &entry.token,
                            is_password,
                            value,
                            true,
                            readback.as_deref(),
                        )
                    }
                    DeliveryOutcome::DeliveredUnverified => {
                        if is_password {
                            direct_outcome_for_set(&entry.token, true, value, true, None)
                        } else {
                            let readback = read_back_value(host, authorized.target(), value);
                            direct_outcome_for_set(
                                &entry.token,
                                false,
                                value,
                                true,
                                readback.as_deref(),
                            )
                        }
                    }
                    DeliveryOutcome::AlreadyInState => {
                        let readback = if is_password { None } else { Some(value.clone()) };
                        direct_outcome_for_set(
                            &entry.token,
                            is_password,
                            value,
                            true,
                            readback.as_deref(),
                        )
                    }
                }
            }
            Err(error) => {
                action_error_from_action_error(error, &entry.token, fresh_candidates())
            }
        },
        A11yAction::Focus { .. } => {
            if cancel.is_cancelled() {
                return cancelled_before_dispatch_outcome(&entry.token);
            }
            dispatch_started.store(true, Ordering::Release);
            match host.bridge().focus_element(&bridge_target) {
                Ok(confirmed) => direct_outcome_for_focus(&entry.token, confirmed),
                Err(error) => map_action_bridge_error(error, &entry.token, fresh_candidates()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_errors_map_to_action_error_codes_and_delivery() {
        let perm = bridge_mutation_error(BridgeError::PermissionDenied("uipi_elevated_window".into()), "invoke");
        assert_eq!(perm.code, ActionErrorCode::PermissionDenied);
        assert_eq!(perm.delivery, DeliveryDisposition::NotDelivered);
        let stale = bridge_action_error(BridgeError::Stale("gone".into()), "probe");
        assert_eq!(stale.code, ActionErrorCode::ActionFailed);
        assert_eq!(stale.delivery, DeliveryDisposition::NotDelivered);
        let mutation = bridge_mutation_error(BridgeError::Backend("timeout".into()), "ValuePattern.SetValue");
        assert_eq!(mutation.code, ActionErrorCode::Backend);
        assert_eq!(mutation.delivery, DeliveryDisposition::Unknown);
    }

    #[test]
    fn effective_a11y_budget_clamps_out_of_range_inputs() {
        use cua_contract::EffectiveA11yConfig;

        let (limit, options) = effective_a11y_budget(EffectiveA11yConfig {
            max_nodes: 0,
            ..EffectiveA11yConfig::default()
        });
        assert_eq!(limit, 1);
        assert_eq!(options.max_depth, Some(cua_contract::DEFAULT_A11Y_MAX_DEPTH as usize));
        assert_eq!(options.max_nodes, 1);
        assert_eq!(
            options.timeout,
            Some(std::time::Duration::from_millis(cua_contract::DEFAULT_A11Y_TIMEOUT_MS))
        );

        let (limit, options) = effective_a11y_budget(EffectiveA11yConfig {
            max_nodes: 64,
            ..EffectiveA11yConfig::default()
        });
        assert_eq!(limit, 64);
        assert_eq!(options.max_depth, Some(cua_contract::DEFAULT_A11Y_MAX_DEPTH as usize));
        assert_eq!(options.max_nodes, 64);

        let (limit, options) = effective_a11y_budget(EffectiveA11yConfig {
            max_depth: 0,
            max_nodes: 10_000,
            text_cap_chars: 7,
            timeout_ms: 420,
        });
        assert_eq!(limit, cua_contract::A11Y_MAX_NODES_CAP as usize);
        assert_eq!(options.max_depth, Some(1));
        assert_eq!(options.max_nodes, cua_contract::A11Y_MAX_NODES_CAP as usize);
        assert_eq!(options.timeout, Some(std::time::Duration::from_millis(420)));

        let (limit, options) = effective_a11y_budget(EffectiveA11yConfig {
            max_depth: 10_000,
            max_nodes: 10_000,
            ..EffectiveA11yConfig::default()
        });
        assert_eq!(limit, 256);
        assert_eq!(options.max_depth, Some(cua_contract::A11Y_MAX_DEPTH_CAP as usize));
        assert_eq!(options.max_nodes, 256);
    }

    #[cfg(feature = "byok")]
    #[test]
    fn summarize_visible_elements_filters_hidden_redacts_passwords_and_honors_limit() {
        use cua_a11y::Role;

        let mut hidden = ElementData::for_role(Role::Button);
        hidden.handle = 10;
        hidden.name = Some("Hidden".into());
        hidden.states.visible = false;

        let mut password = ElementData::for_role(Role::TextField);
        password.handle = 11;
        password.name = Some("Password".into());
        password.value = Some("super-secret-value".into());
        password.states.password = true;
        password.states.editable = true;
        password.stable_id = Some("pass-1".into());

        let text_cap = 8;
        let long_value = "x".repeat(text_cap + 25);
        let mut text_field = ElementData::for_role(Role::TextField);
        text_field.handle = 12;
        text_field.name = Some("Search".into());
        text_field.value = Some(long_value);
        text_field.states.focused = true;
        text_field.stable_id = Some("search-1".into());

        let mut extra = ElementData::for_role(Role::Button);
        extra.handle = 13;
        extra.name = Some("OverLimit".into());

        let mut store = SnapshotHandleStore::new();
        let seq = store.begin_snapshot(0x100, 42);
        let (nodes, summary_truncated) = summarize_visible_elements(
            vec![
                (hidden, None),
                (password, None),
                (text_field, None),
                (extra, None),
            ],
            2,
            text_cap,
            &mut store,
            seq,
            0x100,
            42,
        );
        assert_eq!(nodes.len(), 2);
        assert!(summary_truncated);

        assert_eq!(nodes[0].node_ref, format_snapshot_token(seq, 0));
        assert_eq!(nodes[0].role, "TextField");
        assert_eq!(nodes[0].label.as_deref(), Some("Password"));
        assert!(nodes[0].is_password);
        assert_eq!(nodes[0].value, None);
        assert!(nodes[0].states.contains(&"password".to_string()));
        assert!(nodes[0].states.contains(&"editable".to_string()));
        let serialized = serde_json::to_string(&nodes[0]).unwrap();
        assert!(!serialized.contains("super-secret-value"), "password value leaked: {serialized}");

        assert_eq!(nodes[1].node_ref, format_snapshot_token(seq, 1));
        assert!(!nodes[1].is_password);
        let truncated = nodes[1].value.as_deref().expect("non-password value kept");
        assert_eq!(truncated.chars().count(), text_cap + 1);
        assert!(truncated.ends_with('…'));
        assert!(nodes[1].states.contains(&"focused".to_string()));
    }

    #[ignore = "live desktop gui e2e"]
    #[tokio::test]
    async fn worker_summary_bounded_pushes_budget_on_real_worker() {
        let hwnd = current_foreground_hwnd().expect("a foreground window is required");
        let win_id = format!("{hwnd:#x}");
        let worker = Win32A11yWorker::spawn();

        let summary = worker.summary_bounded(Some(&win_id), 1, Some(10)).await;
        match summary.status {
            cua_contract::AxStatus::Ok => {
                assert_eq!(summary.window_id.as_deref(), Some(win_id.as_str()));
                assert!(
                    summary.nodes.len() <= 1,
                    "max_nodes=1 returned {} nodes",
                    summary.nodes.len()
                );
                assert!(
                    summary
                        .nodes
                        .iter()
                        .all(|node| !node.is_password || node.value.is_none()),
                    "password node must never expose a value"
                );
            }
            cua_contract::AxStatus::Denied | cua_contract::AxStatus::WindowChanged => {
                assert!(summary.nodes.is_empty());
            }
            other => panic!("unexpected foreground summary status: {other:?} ({summary:?})"),
        }

        let invalid = worker.summary_bounded(Some("not-a-hwnd"), 64, None).await;
        assert_eq!(invalid.status, cua_contract::AxStatus::Unavailable);
        assert!(invalid.nodes.is_empty());
    }

    #[ignore = "live desktop gui e2e"]
    #[tokio::test]
    async fn worker_summary_with_config_consumes_custom_text_cap_chars() {
        let hwnd = current_foreground_hwnd().expect("a foreground window is required");
        let win_id = format!("{hwnd:#x}");
        let worker = Win32A11yWorker::spawn();
        let text_cap = 3;

        let summary = worker
            .summary_with_config(
                Some(&win_id),
                cua_contract::EffectiveA11yConfig {
                    text_cap_chars: text_cap,
                    ..cua_contract::EffectiveA11yConfig::default()
                },
            )
            .await;
        match summary.status {
            cua_contract::AxStatus::Ok => {
                assert_eq!(summary.window_id.as_deref(), Some(win_id.as_str()));
                assert!(summary.nodes.len() <= cua_contract::DEFAULT_A11Y_MAX_NODES as usize);
                for node in &summary.nodes {
                    assert!(
                        !node.is_password || node.value.is_none(),
                        "password node must never expose a value"
                    );
                    for text in [node.label.as_deref(), node.value.as_deref()].into_iter().flatten() {
                        assert!(
                            text.chars().count() <= text_cap + 1,
                            "custom text cap {text_cap} not applied: {text:?}"
                        );
                    }
                }
                assert!(
                    summary.nodes.iter().any(|node| {
                        [node.label.as_deref(), node.value.as_deref()]
                            .into_iter()
                            .flatten()
                            .any(|text| text.ends_with('…'))
                    }),
                    "expected at least one field truncated to custom cap {text_cap}: {summary:?}"
                );
            }
            cua_contract::AxStatus::Denied | cua_contract::AxStatus::WindowChanged => {
                assert!(summary.nodes.is_empty());
            }
            other => panic!("unexpected foreground summary status: {other:?} ({summary:?})"),
        }
    }

    #[ignore = "live desktop gui e2e"]
    #[tokio::test]
    async fn worker_summary_with_config_consumes_custom_timeout_ms() {
        use std::ptr::{null, null_mut};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        };
        use windows_sys::core::w;

        let done = Arc::new(AtomicBool::new(false));
        let done_window = Arc::clone(&done);
        let (hwnd_tx, hwnd_rx) = std::sync::mpsc::channel::<isize>();
        let window_thread = std::thread::Builder::new()
            .name("a11y-timeout-probe-window".into())
            .spawn(move || {
                // SAFETY: creates an offscreen hidden popup owned by this thread.
                let hwnd = unsafe {
                    CreateWindowExW(
                        WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                        w!("STATIC"),
                        w!("a11y-timeout-probe"),
                        WS_POPUP,
                        -32_000,
                        -32_000,
                        64,
                        40,
                        null_mut(),
                        null_mut(),
                        null_mut(),
                        null(),
                    )
                };
                let _ = hwnd_tx.send(hwnd as isize);
                if hwnd.is_null() {
                    return;
                }
                // Stay message-less until released so the worker's UIA window probes block.
                while !done_window.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                // SAFETY: destroys the window created above on its owning thread.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            })
            .expect("spawn timeout probe window thread");
        let hwnd = hwnd_rx.recv().expect("probe window handle");
        if hwnd == 0 {
            done.store(true, Ordering::SeqCst);
            let _ = window_thread.join();
            panic!("CreateWindowExW failed: {}", std::io::Error::last_os_error());
        }

        let win_id = format!("{hwnd:#x}");
        let worker = Win32A11yWorker::spawn();
        let timeout_ms = 50;
        let started = std::time::Instant::now();
        let summary = worker
            .summary_with_config(
                Some(&win_id),
                cua_contract::EffectiveA11yConfig {
                    timeout_ms,
                    ..cua_contract::EffectiveA11yConfig::default()
                },
            )
            .await;
        let elapsed = started.elapsed();
        done.store(true, Ordering::SeqCst);
        let _ = window_thread.join();

        assert_eq!(summary.status, cua_contract::AxStatus::TimedOut, "{summary:?}");
        assert!(summary.nodes.is_empty());
        assert!(
            elapsed < std::time::Duration::from_millis(450),
            "did not honor configured {timeout_ms} ms timeout: {elapsed:?}"
        );
    }

    #[cfg(feature = "byok")]
    #[test]
    fn scoped_snapshot_tokens_reject_scope_drift() {
        let scope = ExecutionScope {
            session_id: "s1".into(),
            generation_id: 1,
            execution_epoch: cua_contract::ExecutionEpoch(1),
            observation_id: Some(10),
        };
        let mut store = SnapshotHandleStore::new();
        let seq = store.begin_snapshot_scoped(scope.clone(), 0x100, 42);
        let token = store
            .record_element(seq, 0, 0x100, 42, None, 0xABC, "Button", Some("OK"), false, None)
            .expect("token");
        assert!(matches!(
            store.resolve_element_scoped(&token, Some(0x100), Some(42), &scope),
            ElementLookup::Found(_)
        ));
        for (mutated, reason) in [
            (
                ExecutionScope {
                    generation_id: 2,
                    ..scope.clone()
                },
                "generation_changed",
            ),
            (
                ExecutionScope {
                    execution_epoch: cua_contract::ExecutionEpoch(2),
                    ..scope.clone()
                },
                "epoch_changed",
            ),
            (
                ExecutionScope {
                    session_id: "s2".into(),
                    ..scope.clone()
                },
                "session_changed",
            ),
            (
                ExecutionScope {
                    observation_id: Some(11),
                    ..scope.clone()
                },
                "observation_changed",
            ),
            (
                ExecutionScope {
                    observation_id: None,
                    ..scope.clone()
                },
                "observation_changed",
            ),
        ] {
            let lookup = store.resolve_element_scoped(&token, Some(0x100), Some(42), &mutated);
            assert!(
                matches!(lookup, ElementLookup::Stale { reason: actual, .. } if actual == reason),
                "expected stale {reason}, got {lookup:?}"
            );
        }
        let unscoped_seq = store.begin_snapshot(0x100, 42);
        let unscoped_token = store
            .record_element(unscoped_seq, 0, 0x100, 42, None, 0xDEF, "Button", Some("Cancel"), false, None)
            .expect("token");
        let lookup = store.resolve_element_scoped(&unscoped_token, Some(0x100), Some(42), &scope);
        assert!(matches!(
            lookup,
            ElementLookup::Stale { reason: "scope_unbound", .. }
        ));
    }

    #[cfg(feature = "byok")]
    #[test]
    fn cancelled_action_never_dispatches_on_dequeue() {
        let scope = ExecutionScope {
            session_id: "s1".into(),
            generation_id: 1,
            execution_epoch: cua_contract::ExecutionEpoch(1),
            observation_id: Some(7),
        };
        let mut store = SnapshotHandleStore::new();
        let seq = store.begin_snapshot_scoped(scope.clone(), 0x100, 42);
        let token = store
            .record_element(seq, 0, 0x100, 42, None, 0xABC, "Button", Some("OK"), false, None)
            .expect("token");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let started = AtomicBool::new(false);
        let mut host = None;
        let outcome = run_a11y_action(
            &mut host,
            &mut store,
            A11yAction::Press { element: token },
            &scope,
            &cancel,
            &started,
        );
        assert!(!started.load(Ordering::Acquire));
        assert!(host.is_none());
        assert_eq!(outcome.state, "not_executed");
        assert_eq!(outcome.executed, 0);
        assert_eq!(outcome.effect, "refused");
        assert_eq!(
            outcome.error.as_ref().map(|error| error.code.as_str()),
            Some("cancelled")
        );
    }

    #[cfg(feature = "byok")]
    #[test]
    fn unknown_delivery_reports_in_flight_unknown_with_executed_one() {
        let outcome = unknown_delivery_outcome("s00000001:0", "cancelled", "cancelled after dispatch");
        assert!(!outcome.ok);
        assert_eq!(outcome.state, "unknown");
        assert_eq!(outcome.executed, 1);
        assert_eq!(outcome.effect, "unknown");
        assert!(outcome.evidence.iter().any(|item| item.kind == "in_flight_unknown"));
    }

    #[cfg(feature = "byok")]
    #[test]
    fn d07_slow_probe_cancel_prevents_mutation_with_positive_control_and_unverified_focus() {
        struct SlowProbeUiaBackend {
            probe_delay: std::time::Duration,
            invokes: std::sync::atomic::AtomicUsize,
            value_writes: std::sync::atomic::AtomicUsize,
        }

        impl UiaClickBackend for SlowProbeUiaBackend {
            fn verify_target_uipi(&self, _target: &UiaTarget, _operation: &str) -> Result<(), ActionError> {
                Ok(())
            }
            fn native_button_handle(&self, _target: &UiaTarget) -> Result<Option<(isize, u32)>, ActionError> {
                std::thread::sleep(self.probe_delay);
                Ok(None)
            }
            fn invoke_pattern_available(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
                std::thread::sleep(self.probe_delay);
                Ok(true)
            }
            fn invoke(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
                self.invokes.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }
            fn legacy_default_action(&self, _target: &UiaTarget) -> Result<Option<String>, ActionError> {
                Ok(None)
            }
            fn perform_legacy_default_action(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
                self.invokes.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }
            fn hit_identity(&self, _x: i32, _y: i32) -> Result<HitIdentity, ActionError> {
                Ok(HitIdentity::default())
            }
            fn foreground_click(
                &self,
                _x: i32,
                _y: i32,
                _button: cua_contract::MouseButton,
                _deadline: Deadline,
            ) -> Result<(), ActionError> {
                self.invokes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        impl UiaValueBackend for SlowProbeUiaBackend {
            fn verify_target_uipi(&self, _target: &UiaTarget, _operation: &str) -> Result<(), ActionError> {
                Ok(())
            }
            fn native_edit_window(&self, _target: &UiaTarget) -> Result<Option<NativeEditWindow>, ActionError> {
                Ok(None)
            }
            fn class_name(&self, _target: &UiaTarget) -> Result<Option<String>, ActionError> {
                Ok(None)
            }
            fn is_password_element(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
                Ok(false)
            }
            fn value_pattern_writable(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
                std::thread::sleep(self.probe_delay);
                Ok(true)
            }
            fn range_value_pattern_writable(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
                std::thread::sleep(self.probe_delay);
                Ok(false)
            }
            fn set_value_pattern(&self, _target: &UiaTarget, _value: &str) -> Result<bool, ActionError> {
                self.value_writes.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }
            fn set_range_value_pattern(&self, _target: &UiaTarget, _value: f64) -> Result<bool, ActionError> {
                self.value_writes.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }
            fn set_legacy_value(&self, _target: &UiaTarget, _value: &str) -> Result<bool, ActionError> {
                self.value_writes.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }
            fn read_value_gated(&self, _target: &UiaTarget) -> Result<Option<String>, ActionError> {
                Ok(Some("ok".into()))
            }
            fn read_numeric_value(&self, _target: &UiaTarget) -> Result<Option<f64>, ActionError> {
                Ok(None)
            }
        }

        let target = UiaTarget {
            window_hwnd: 0x100,
            pid: 42,
            handle: 0xABC,
        };
        let policy = InteractionPolicy::from_operation_mode(cua_contract::OperationMode::BackgroundStrict);
        let deadline = Deadline::after(std::time::Duration::from_secs(5));

        // 1. Cancel during slow read probe on `deliver_window_click`: 0 invokes, not_executed.
        let click_backend = SlowProbeUiaBackend {
            probe_delay: std::time::Duration::from_millis(60),
            invokes: std::sync::atomic::AtomicUsize::new(0),
            value_writes: std::sync::atomic::AtomicUsize::new(0),
        };
        let cancel_click = CancellationToken::new();
        let cancel_click_bg = cancel_click.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(25));
            cancel_click_bg.cancel();
        });
        let started_click = AtomicBool::new(false);
        let guarded_click = CancellableUiaBackend {
            inner: &click_backend,
            cancel: &cancel_click,
            dispatch_started: &started_click,
        };
        let click_err = window_click::deliver_window_click(
            &guarded_click,
            &target,
            (0, 0),
            cua_contract::MouseButton::Left,
            policy,
            deadline,
        )
        .expect_err("slow-probe cancellation must abort before invoke");
        canceller.join().unwrap();
        let click_outcome = action_error_from_action_error(click_err, "s00000001:0", Vec::new());
        assert!(!started_click.load(Ordering::Acquire));
        assert_eq!(click_backend.invokes.load(Ordering::SeqCst), 0);
        assert_eq!(click_outcome.state, "not_executed");
        assert_eq!(click_outcome.executed, 0);
        assert_eq!(
            click_outcome.error.as_ref().map(|e| e.code.as_str()),
            Some("cancelled")
        );

        // 2. Positive control on identical click backend without cancel: delivers exactly 1 invoke.
        let cancel_ok = CancellationToken::new();
        let started_ok = AtomicBool::new(false);
        let guarded_ok = CancellableUiaBackend {
            inner: &click_backend,
            cancel: &cancel_ok,
            dispatch_started: &started_ok,
        };
        let steps = window_click::deliver_window_click(
            &guarded_ok,
            &target,
            (0, 0),
            cua_contract::MouseButton::Left,
            policy,
            deadline,
        )
        .expect("uncancelled click must deliver");
        assert!(!steps.is_empty());
        assert!(started_ok.load(Ordering::Acquire));
        assert_eq!(click_backend.invokes.load(Ordering::SeqCst), 1);

        // 3. Cancel during slow read probe on `set_value_steps`: 0 value writes, not_executed.
        let value_backend = SlowProbeUiaBackend {
            probe_delay: std::time::Duration::from_millis(60),
            invokes: std::sync::atomic::AtomicUsize::new(0),
            value_writes: std::sync::atomic::AtomicUsize::new(0),
        };
        let cancel_val = CancellationToken::new();
        let cancel_val_bg = cancel_val.clone();
        let val_canceller = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(25));
            cancel_val_bg.cancel();
        });
        let started_val = AtomicBool::new(false);
        let guarded_val = CancellableUiaBackend {
            inner: &value_backend,
            cancel: &cancel_val,
            dispatch_started: &started_val,
        };
        let val_err = value_write::set_value_steps(&guarded_val, &target, "ok", policy, deadline)
            .expect_err("slow-probe cancellation must abort before value write");
        val_canceller.join().unwrap();
        let val_outcome = action_error_from_action_error(val_err, "s00000001:1", Vec::new());
        assert!(!started_val.load(Ordering::Acquire));
        assert_eq!(value_backend.value_writes.load(Ordering::SeqCst), 0);
        assert_eq!(val_outcome.state, "not_executed");
        assert_eq!(val_outcome.executed, 0);

        // 4. Positive control for value write: delivers exactly once.
        let cancel_val_ok = CancellationToken::new();
        let started_val_ok = AtomicBool::new(false);
        let guarded_val_ok = CancellableUiaBackend {
            inner: &value_backend,
            cancel: &cancel_val_ok,
            dispatch_started: &started_val_ok,
        };
        value_write::set_value_steps(&guarded_val_ok, &target, "ok", policy, deadline)
            .expect("uncancelled value write must deliver");
        assert!(started_val_ok.load(Ordering::Acquire));
        assert_eq!(value_backend.value_writes.load(Ordering::SeqCst), 1);

        // 5. Delivered focus whose post-focus tree readback fails maps to `Ok(false)` ->
        //    `executed: 1, state: "executed", effect: "unverifiable"` (never `executed: 0`).
        let unverified_focus = direct_outcome_for_focus("s00000001:2", false);
        assert!(!unverified_focus.ok);
        assert_eq!(unverified_focus.state, "executed");
        assert_eq!(unverified_focus.executed, 1);
        assert_eq!(unverified_focus.effect, "unverifiable");
    }

    #[test]
    fn x01_win32_ax_truncation_marks_nodes_depth_and_summary_limit_but_not_complete_tree() {
        // 1. Complete tree produces no truncation detail.
        let complete = Win32AxTruncation::default();
        assert!(!complete.is_incomplete());
        assert_eq!(complete.format_detail(), None);

        // 2. Node/depth truncation from capture surfaces explicit truncated/incomplete detail.
        let t_nodes = Win32AxTruncation::from_flags(true, false, false, false, false, false);
        assert!(t_nodes.is_incomplete());
        let detail_nodes = t_nodes.format_detail().expect("by_nodes detail");
        assert!(detail_nodes.contains("truncated") && detail_nodes.contains("incomplete"));
        assert!(detail_nodes.contains("by_nodes"));

        let t_depth = Win32AxTruncation::from_flags(false, true, false, false, false, false);
        assert!(t_depth.is_incomplete());
        assert!(t_depth.format_detail().unwrap().contains("by_depth"));

        // 3. Summary limit cutting off a second visible element sets summary_truncated = true,
        //    whereas trailing invisible elements do NOT falsely mark truncation.
        let make_el = |name: &str, visible: bool, handle: u64| {
            let mut el = ElementData::for_role(cua_a11y::Role::Button);
            el.name = Some(name.to_owned());
            el.handle = handle;
            el.states.visible = visible;
            el.states.enabled = true;
            el
        };

        #[cfg(feature = "byok")]
        {
            let mut store = SnapshotHandleStore::new();
            let seq = store.begin_snapshot(0x10, 100);
            let (nodes, truncated) = summarize_visible_elements(
                vec![
                    (make_el("First", true, 1), None),
                    (make_el("SecondButtonStillPresent", true, 2), None),
                ],
                1,
                64,
                &mut store,
                seq,
                0x10,
                100,
            );
            assert_eq!(nodes.len(), 1);
            assert!(truncated, "second visible element dropped by summary limit must set truncated");
            let detail = Win32AxTruncation::from_flags(false, false, false, truncated, false, false)
                .format_detail()
                .expect("summary truncation detail");
            assert!(detail.contains("truncated") && detail.contains("by_summary_limit"));

            let seq2 = store.begin_snapshot(0x10, 100);
            let (nodes_ok, not_truncated) = summarize_visible_elements(
                vec![
                    (make_el("OnlyVisible", true, 1), None),
                    (make_el("HiddenTrailing", false, 2), None),
                ],
                1,
                64,
                &mut store,
                seq2,
                0x10,
                100,
            );
            assert_eq!(nodes_ok.len(), 1);
            assert!(!not_truncated, "trailing invisible element must not mark truncation");
        }
        #[cfg(not(feature = "byok"))]
        {
            let (nodes, truncated) = summarize_visible_elements(
                vec![
                    make_el("First", true, 1),
                    make_el("SecondButtonStillPresent", true, 2),
                ],
                1,
                64,
            );
            assert_eq!(nodes.len(), 1);
            assert!(truncated);
            let (nodes_ok, not_truncated) = summarize_visible_elements(
                vec![
                    make_el("OnlyVisible", true, 1),
                    make_el("HiddenTrailing", false, 2),
                ],
                1,
                64,
            );
            assert_eq!(nodes_ok.len(), 1);
            assert!(!not_truncated);
        }
    }
}
