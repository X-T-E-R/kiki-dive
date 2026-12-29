//! Falsifiable contract tests for the `uu` module:
//! 1. Old window A open when connecting B never binds A to B.
//! 2. Two identically-titled windows require explicit confirmation; hijacking an
//!    already-bound instance is rejected.
//! 3. HWND reuse (same numeric hwnd with different pid / start time /
//!    generation) immediately expires bindings and fails write preflight.
//! 4. Invalid `device_id` values on disconnect/connect/status are rejected with
//!    ZERO executor invocations.
//! 5. Disconnecting B disconnects only B while sibling A remains connected in
//!    status readback.
//! 6. Frame math: symmetric letterbox/pillarbox trimming, asymmetric rejection,
//!    4-sided margin rejection, all-black never collapses to 0x0.
//! 7. Topology: launchers excluded, popup toolbar ignored, GameViewer stage
//!    preferred, minimized/offscreen detection, rescue bounds inside work area.
//! 8. Win32 bridge: occluded screen capture rejected, BackgroundStrict
//!    unsupported, mid-batch focus loss releases held inputs, rescue stays
//!    non-topmost/non-activating with bounds readback, write domains contain both
//!    `remote:uu-device:<id>` and `local:desktop`.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use cua_contract::{MouseButton, NormPoint, Primitive, Rect};
use deskdive::desktop::FakeDesktop;
use cua_devices_remote::uu::binding::{
    BindingProof, LiveUuTopologyProvider, UuBindingCandidate, UuBindingEngine, UuConnectOutcome,
    UuTopologyProvider, required_write_domains,
};
use cua_devices_remote::uu::cli::{
    SystemUuycCliExecutor, UuycCliConfig, UuycCliExecutor, UuycCommandOutput,
    UuycConnectionState, connect_device_with_executor, discover_uuyc_cli,
    discover_uuyc_cli_with_config, disconnect_device_with_executor, extract_connect_official_hwnd,
    parse_uuyc_json_output, query_status_with_executor, strip_utf8_bom, validate_uuyc_device_id,
    DEFAULT_QUERY_TIMEOUT, DEFAULT_CONNECT_TIMEOUT, DEFAULT_DISCONNECT_TIMEOUT,
};
use cua_devices_remote::uu::frame_math::{
    BlackBarOptions, RemoteAspectSpec, TrimAxis, compute_stream_content_rect, parse_aspect_ratio,
};
use cua_devices_remote::uu::topology::{
    ClassifiedUuWindow, MonitorRect, RawChildWindow, RawUuWindow, UuTopologySnapshot,
    UuWindowState, WindowInstanceId, classify_uu_windows, compute_rescue_bounds,
    is_chrome_embed_class, is_qt_main_window_class, is_qt_popup_toolbar_class,
    is_window_offscreen, select_inner_stage_child,
};
use cua_devices_remote::uu::win32_bridge::{
    BACKGROUND_STRICT_UNSUPPORTED_MESSAGE, CaptureSource, CoordinateMode, FrameGeometry,
    HWND_TOPMOST_SENTINEL, HeldInput, HeldInputTracker, InputMode, RescueWindowSpec, SAFE_RESCUE_FLAGS,
    SAFE_RESCUE_INSERT_AFTER, SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE,
    SW_RESTORE_SENTINEL, StageCoordinateMapper, SystemUuWindowOps, UuInputEvent, UuInputStep,
    UuWindowOps, check_mid_batch_focus, crop_frame_to_stage, execute_input_batch,
    rescue_window_with_ops, validate_captured_frame, verify_batch_step_focus,
    verify_write_preflight, win32_vk_to_desktop_key,
};
use cua_devices_remote::RemoteDriverError;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Shared test helpers
// ---------------------------------------------------------------------------

fn inst(hwnd: isize, pid: u32, start: u64, generation: u64) -> WindowInstanceId {
    WindowInstanceId::new(hwnd, pid, start, generation)
}

fn full_hd_monitor() -> MonitorRect {
    MonitorRect::new(
        Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        Some(Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        }),
        true,
    )
}

fn raw_session_window(
    instance: WindowInstanceId,
    title: &str,
    stage_hwnd: isize,
) -> RawUuWindow {
    RawUuWindow {
        instance,
        class_name: "Qt5152QWindowIcon".to_owned(),
        title: title.to_owned(),
        visible: true,
        is_iconic: false,
        dpi: 96,
        outer_bounds: Rect {
            x: 100,
            y: 100,
            width: 1280,
            height: 800,
        },
        client_bounds: Some(Rect {
            x: 100,
            y: 100,
            width: 1280,
            height: 800,
        }),
        children: vec![RawChildWindow {
            hwnd: stage_hwnd,
            class_name: "Qt5152QWindowIcon".to_owned(),
            title: "GameViewer".to_owned(),
            visible: true,
            bounds: None,
            client_bounds: Some(Rect {
                x: 108,
                y: 140,
                width: 1264,
                height: 712,
            }),
        }],
        official_device_id: None,
        official_connected: None,
    }
}

fn classify_one(raw: RawUuWindow) -> ClassifiedUuWindow {
    let snap = classify_uu_windows(&[raw], &[full_hd_monitor()]);
    assert_eq!(snap.sessions.len(), 1, "expected exactly one session");
    snap.sessions.into_iter().next().expect("session")
}

fn session_window(instance: WindowInstanceId, title: &str) -> ClassifiedUuWindow {
    let stage_hwnd = instance.hwnd + 1;
    classify_one(raw_session_window(instance, title, stage_hwnd))
}

// ---------------------------------------------------------------------------
// Mock uuyc-cli executor
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MockExecState {
    connected: BTreeSet<String>,
    paired: BTreeSet<String>,
    explicit_disconnected: BTreeSet<String>,
    status_window_hwnds: HashMap<String, isize>,
    connect_official_hwnds: HashMap<String, isize>,
    status_raw: Option<String>,
    status_exit_code: Option<i32>,
    status_stderr: Option<String>,
    fail_status: bool,
    fail_status_on_connect: bool,
    fail_status_on_disconnect: bool,
    disconnect_after_connect: bool,
    calls: Vec<Vec<String>>,
}

struct MockExecutor {
    state: Mutex<MockExecState>,
}

impl MockExecutor {
    fn new(connected: &[&str]) -> Self {
        let mut state = MockExecState::default();
        for id in connected {
            state.connected.insert((*id).to_owned());
            state.paired.insert((*id).to_owned());
        }
        Self {
            state: Mutex::new(state),
        }
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.state.lock().expect("lock").calls.clone()
    }

    fn clear_calls(&self) {
        self.state.lock().expect("lock").calls.clear();
    }
}

impl UuycCliExecutor for MockExecutor {
    fn run_uuyc<'a>(
        &'a self,
        _cli_path: &'a Path,
        args: &'a [String],
        _timeout: Duration,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<UuycCommandOutput, RemoteDriverError>> {
        let args_owned = args.to_vec();
        Box::pin(async move {
            let mut state = self.state.lock().expect("lock");
            state.calls.push(args_owned.clone());
            let sub = args_owned.get(1).map(String::as_str).unwrap_or("");
            let out = match sub {
                "list" => {
                    let devices: Vec<Value> = state
                        .paired
                        .iter()
                        .map(|id| {
                            json!({
                                "device_id": id,
                                "name": format!("Device {id}"),
                                "online": true,
                                "connected": state.connected.contains(id),
                            })
                        })
                        .collect();
                    Ok(json!({ "devices": devices }).to_string())
                }
                "status" => {
                    if state.fail_status {
                        return Err(RemoteDriverError::Transport(
                            "simulated status probe failure".to_owned(),
                        ));
                    }
                    if let Some(raw) = state.status_raw.clone() {
                        return Ok(UuycCommandOutput {
                            status_code: state.status_exit_code.or(Some(0)),
                            stdout: raw,
                            stderr: state.status_stderr.clone().unwrap_or_default(),
                        });
                    }
                    let mut items = Vec::new();
                    for id in &state.connected {
                        let mut item = json!({
                            "device_id": id,
                            "status": "connected",
                            "connected": true,
                        });
                        if let Some(hwnd) = state.status_window_hwnds.get(id) {
                            item["window_hwnd"] = json!(hwnd);
                        }
                        items.push(item);
                    }
                    for id in &state.explicit_disconnected {
                        if !state.connected.contains(id) {
                            items.push(json!({
                                "device_id": id,
                                "status": "disconnected",
                                "connected": false,
                            }));
                        }
                    }
                    Ok(json!({ "connections": items }).to_string())
                }
                "connect" => {
                    let Some(id) = args_owned.get(2).cloned() else {
                        return Ok(UuycCommandOutput {
                            status_code: Some(1),
                            stdout: String::new(),
                            stderr: "missing device id".to_owned(),
                        });
                    };
                    state.connected.insert(id.clone());
                    state.explicit_disconnected.remove(&id);
                    if state.fail_status_on_connect {
                        state.fail_status = true;
                    }
                    if state.disconnect_after_connect {
                        state.connected.remove(&id);
                        state.explicit_disconnected.insert(id.clone());
                    }
                    let mut resp = json!({ "ok": true, "action": "connect", "device_id": id });
                    if let Some(hwnd) = state.connect_official_hwnds.get(&id) {
                        resp["window_hwnd"] = json!(hwnd);
                    }
                    Ok(resp.to_string())
                }
                "disconnect" => {
                    if args_owned.len() < 4 {
                        return Ok(UuycCommandOutput {
                            status_code: Some(1),
                            stdout: String::new(),
                            stderr: "refusing disconnect without explicit device_id".to_owned(),
                        });
                    }
                    let id = args_owned[2].clone();
                    state.connected.remove(&id);
                    state.explicit_disconnected.insert(id.clone());
                    if state.fail_status_on_disconnect {
                        state.fail_status = true;
                    }
                    Ok(json!({ "ok": true, "action": "disconnect", "device_id": id }).to_string())
                }
                _ => Ok("{}".to_owned()),
            };
            let stdout = match out {
                Ok(stdout) => stdout,
                Err(err) => return Err(err),
            };
            Ok(UuycCommandOutput {
                status_code: Some(0),
                stdout,
                stderr: String::new(),
            })
        })
    }
}

// ---------------------------------------------------------------------------
// Mock topology provider
// ---------------------------------------------------------------------------

struct ScriptedTopology {
    snapshots: Mutex<VecDeque<UuTopologySnapshot>>,
    calls: Mutex<usize>,
}

impl ScriptedTopology {
    fn new(snapshots: Vec<UuTopologySnapshot>) -> Self {
        Self {
            snapshots: Mutex::new(snapshots.into_iter().collect()),
            calls: Mutex::new(0),
        }
    }

    fn calls(&self) -> usize {
        *self.calls.lock().expect("lock")
    }
}

impl UuTopologyProvider for ScriptedTopology {
    fn snapshot(&self) -> Result<UuTopologySnapshot, RemoteDriverError> {
        *self.calls.lock().expect("lock") += 1;
        self.snapshots
            .lock()
            .expect("lock")
            .pop_front()
            .ok_or_else(|| RemoteDriverError::ExecutionFailed("no scripted topology left".to_owned()))
    }
}

fn topo_with(sessions: Vec<ClassifiedUuWindow>) -> UuTopologySnapshot {
    UuTopologySnapshot {
        sessions,
        launchers: Vec::new(),
        ignored: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Mock UuWindowOps
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MockOpsState {
    instances: HashMap<isize, Option<WindowInstanceId>>,
    foreground: isize,
    windows: HashSet<isize>,
    uipi_blocked: HashSet<isize>,
    release_calls: usize,
    rescue_specs: Vec<RescueWindowSpec>,
    readback_bounds: HashMap<isize, Rect>,
    bounds_calls: usize,
    change_foreground_on_rescue: Option<isize>,
    held: HeldInputTracker,
    delivered_events: Vec<UuInputEvent>,
    change_foreground_after_events: Option<(usize, isize)>,
    block_uipi_after_events: Option<(usize, isize)>,
    cancel_after_events: Option<(usize, CancellationToken)>,
}

#[derive(Default)]
struct MockOps {
    state: Mutex<MockOpsState>,
}

impl MockOps {
    fn with_window(instance: WindowInstanceId, stage_hwnd: isize, readback: Rect) -> Self {
        let ops = Self::default();
        {
            let mut state = ops.state.lock().expect("lock");
            state.instances.insert(instance.hwnd, Some(instance));
            state.foreground = instance.hwnd;
            state.windows.insert(instance.hwnd);
            if stage_hwnd != 0 && stage_hwnd != instance.hwnd {
                state.windows.insert(stage_hwnd);
            }
            state.readback_bounds.insert(instance.hwnd, readback);
        }
        ops
    }

    fn set_foreground(&self, hwnd: isize) {
        self.state.lock().expect("lock").foreground = hwnd;
    }

    fn set_instance(&self, hwnd: isize, instance: Option<WindowInstanceId>) {
        self.state.lock().expect("lock").instances.insert(hwnd, instance);
    }

    fn remove_window(&self, hwnd: isize) {
        self.state.lock().expect("lock").windows.remove(&hwnd);
    }

    fn add_window(&self, hwnd: isize) {
        self.state.lock().expect("lock").windows.insert(hwnd);
    }

    fn block_uipi(&self, hwnd: isize) {
        self.state.lock().expect("lock").uipi_blocked.insert(hwnd);
    }

    fn set_change_foreground_on_rescue(&self, hwnd: isize) {
        self.state
            .lock()
            .expect("lock")
            .change_foreground_on_rescue = Some(hwnd);
    }

    fn release_calls(&self) -> usize {
        self.state.lock().expect("lock").release_calls
    }

    fn rescue_specs(&self) -> Vec<RescueWindowSpec> {
        self.state.lock().expect("lock").rescue_specs.clone()
    }

    fn bounds_calls(&self) -> usize {
        self.state.lock().expect("lock").bounds_calls
    }

    fn foreground(&self) -> isize {
        self.state.lock().expect("lock").foreground
    }

    fn set_change_foreground_after_events(&self, after: usize, hwnd: isize) {
        self.state.lock().expect("lock").change_foreground_after_events = Some((after, hwnd));
    }

    fn set_block_uipi_after_events(&self, after: usize, hwnd: isize) {
        self.state.lock().expect("lock").block_uipi_after_events = Some((after, hwnd));
    }

    fn set_cancel_after_events(&self, after: usize, token: CancellationToken) {
        self.state.lock().expect("lock").cancel_after_events = Some((after, token));
    }

    fn delivered_events(&self) -> Vec<UuInputEvent> {
        self.state.lock().expect("lock").delivered_events.clone()
    }

    fn held_snapshot(&self) -> Vec<HeldInput> {
        self.state.lock().expect("lock").held.held().to_vec()
    }
}

impl UuWindowOps for MockOps {
    fn window_instance(&self, hwnd: isize) -> Option<WindowInstanceId> {
        self.state
            .lock()
            .expect("lock")
            .instances
            .get(&hwnd)
            .copied()
            .flatten()
    }

    fn foreground_hwnd(&self) -> isize {
        self.state.lock().expect("lock").foreground
    }

    fn is_window(&self, hwnd: isize) -> bool {
        self.state.lock().expect("lock").windows.contains(&hwnd)
    }

    fn check_uipi(&self, hwnd: isize) -> Result<(), RemoteDriverError> {
        if self.state.lock().expect("lock").uipi_blocked.contains(&hwnd) {
            return Err(RemoteDriverError::UipiBlocked {
                hwnd,
                reason: "simulated elevated target".to_owned(),
            });
        }
        Ok(())
    }

    fn release_held_inputs(&self) -> Result<Vec<HeldInput>, RemoteDriverError> {
        self.state.lock().expect("lock").release_calls += 1;
        cua_devices_remote::uu::win32_bridge::release_held_inputs_via_ops(self)
    }

    fn send_input(&self, event: UuInputEvent) -> Result<(), RemoteDriverError> {
        let mut state = self.state.lock().expect("lock");
        state.delivered_events.push(event);
        state.held.apply_event(&event);
        let count = state.delivered_events.len();
        let change_fg = state.change_foreground_after_events;
        let block_uipi = state.block_uipi_after_events;
        let cancel = state.cancel_after_events.clone();
        if let Some((n, hwnd)) = change_fg
            && count == n
        {
            state.foreground = hwnd;
        }
        if let Some((n, hwnd)) = block_uipi
            && count == n
        {
            state.uipi_blocked.insert(hwnd);
        }
        if let Some((n, token)) = cancel
            && count == n
        {
            token.cancel();
        }
        Ok(())
    }

    fn held_inputs(&self) -> Vec<HeldInput> {
        self.state.lock().expect("lock").held.held().to_vec()
    }

    fn apply_rescue_move(&self, spec: &RescueWindowSpec) -> Result<(), RemoteDriverError> {
        let mut state = self.state.lock().expect("lock");
        state.rescue_specs.push(*spec);
        if let Some(fg) = state.change_foreground_on_rescue {
            state.foreground = fg;
        }
        Ok(())
    }

    fn window_bounds(&self, hwnd: isize) -> Result<Rect, RemoteDriverError> {
        let mut state = self.state.lock().expect("lock");
        state.bounds_calls += 1;
        state
            .readback_bounds
            .get(&hwnd)
            .copied()
            .ok_or_else(|| RemoteDriverError::ExecutionFailed("no readback bounds".to_owned()))
    }
}

// ---------------------------------------------------------------------------
// 1. Old window A open when connecting B MUST NOT bind A to B
// ---------------------------------------------------------------------------

#[tokio::test]
async fn old_window_a_open_when_connecting_b_never_binds_a_to_b() {
    let a_inst = inst(0x100, 1000, 555, 1);
    let b_inst = inst(0x200, 1000, 555, 2);
    let win_a = session_window(a_inst, "Old A");
    let win_b = session_window(b_inst, "New B");
    let topo_before = topo_with(vec![win_a.clone()]);
    let topo_with_b = topo_with(vec![win_a.clone(), win_b.clone()]);

    let engine = UuBindingEngine::new();
    // Pre-bind old window A to device A so we can prove it stays untouched.
    engine
        .confirm_bind("dev-A", a_inst, &topo_before)
        .expect("bind A");

    // Case 1a: Connecting B spawns a new window B while old A remains open.
    // Timing produced exactly 1 new window, but there is NO authoritative
    // official device<->window association -> MUST return Candidate, NEVER Bound.
    let exec = MockExecutor::new(&["dev-A"]);
    let topo = ScriptedTopology::new(vec![
        topo_before.clone(),
        topo_before.clone(),
        topo_with_b.clone(),
    ]);
    let outcome = engine
        .connect_and_bind(
            &exec,
            Path::new("uuyc-cli.exe"),
            "dev-B",
            &topo,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect_and_bind");
    match &outcome {
        UuConnectOutcome::Candidate {
            device_id,
            candidates,
            reason,
        } => {
            assert_eq!(device_id, "dev-B");
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].instance, b_inst);
            assert_eq!(candidates[0].label, "New B");
            assert_ne!(candidates[0].instance, a_inst);
            assert!(
                reason.contains("without authoritative official"),
                "unexpected reason: {reason}"
            );
        }
        other => panic!("expected Candidate, got {other:?}"),
    }
    assert!(engine.binding("dev-B").is_none(), "timing alone must not bind B");
    assert_eq!(
        engine.binding("dev-A").map(|b| b.instance),
        Some(a_inst),
        "existing binding for A must remain intact"
    );
    assert_eq!(topo.calls(), 3);
    let calls = exec.calls();
    assert!(calls.iter().any(|c| c == &vec!["device", "connect", "dev-B", "--json"]));
    assert!(
        engine
            .recent_connect_attributions()
            .iter()
            .any(|a| a.device_id == "dev-B" && a.finished_at_ms.is_some()),
        "connect attribution must be tracked and closed"
    );

    // Case 1b: Old A open and connecting B produces NO new window -> PendingWindow.
    let exec = MockExecutor::new(&["dev-A"]);
    let topo = ScriptedTopology::new(vec![
        topo_before.clone(),
        topo_before.clone(),
        topo_before.clone(),
    ]);
    let outcome = engine
        .connect_and_bind(
            &exec,
            Path::new("uuyc-cli.exe"),
            "dev-B",
            &topo,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect_and_bind");
    match &outcome {
        UuConnectOutcome::PendingWindow { device_id, reason } => {
            assert_eq!(device_id, "dev-B");
            assert!(
                reason.contains("no new UU window"),
                "unexpected reason: {reason}"
            );
        }
        other => panic!("expected PendingWindow, got {other:?}"),
    }
    assert!(engine.binding("dev-B").is_none());

    // Case 1c: Status unavailable after connect -> PendingWindow, never Bound.
    let engine_unavail = UuBindingEngine::new();
    let exec = MockExecutor::new(&[]);
    exec.state
        .lock()
        .expect("lock")
        .fail_status_on_connect = true;
    let topo = ScriptedTopology::new(vec![
        UuTopologySnapshot::default(),
        UuTopologySnapshot::default(),
        topo_with_b.clone(),
    ]);
    let outcome = engine_unavail
        .connect_and_bind(
            &exec,
            Path::new("uuyc-cli.exe"),
            "dev-B",
            &topo,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect_and_bind");
    match outcome {
        UuConnectOutcome::PendingWindow { device_id, reason } => {
            assert_eq!(device_id, "dev-B");
            assert!(reason.contains("status_unavailable"), "reason: {reason}");
        }
        other => panic!("expected PendingWindow(status_unavailable), got {other:?}"),
    }
    assert!(engine_unavail.binding("dev-B").is_none());

    // Case 1d: Explicitly disconnected after connect -> PendingWindow, never Bound.
    let engine_disc = UuBindingEngine::new();
    let exec = MockExecutor::new(&[]);
    exec.state
        .lock()
        .expect("lock")
        .disconnect_after_connect = true;
    let topo = ScriptedTopology::new(vec![
        UuTopologySnapshot::default(),
        UuTopologySnapshot::default(),
        topo_with_b.clone(),
    ]);
    let outcome = engine_disc
        .connect_and_bind(
            &exec,
            Path::new("uuyc-cli.exe"),
            "dev-B",
            &topo,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect_and_bind");
    match outcome {
        UuConnectOutcome::PendingWindow { device_id, reason } => {
            assert_eq!(device_id, "dev-B");
            assert!(
                reason.contains("explicitly disconnected"),
                "reason: {reason}"
            );
        }
        other => panic!("expected PendingWindow(disconnected), got {other:?}"),
    }
    assert!(engine_disc.binding("dev-B").is_none());

    // Case 1e: Positive authoritative official association on the new window
    // metadata DOES allow automatic binding (proves the positive path works and
    // gating is on the official field, not timing).
    let engine_official = UuBindingEngine::new();
    let mut raw_b = raw_session_window(b_inst, "New B", b_inst.hwnd + 1);
    raw_b.official_device_id = Some("dev-B".to_owned());
    let win_b_official = classify_one(raw_b);
    let topo_official_after = topo_with(vec![win_b_official]);
    let exec = MockExecutor::new(&[]);
    let topo = ScriptedTopology::new(vec![
        UuTopologySnapshot::default(),
        UuTopologySnapshot::default(),
        topo_official_after,
    ]);
    let outcome = engine_official
        .connect_and_bind(
            &exec,
            Path::new("uuyc-cli.exe"),
            "dev-B",
            &topo,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect_and_bind official");
    match outcome {
        UuConnectOutcome::Bound {
            session,
            reused_existing,
        } => {
            assert!(!reused_existing);
            assert_eq!(session.device_id, "dev-B");
            assert_eq!(session.instance, b_inst);
            assert!(session.binding_proof.is_official());
            assert_eq!(session.binding_proof.device_id(), "dev-B");
        }
        other => panic!("expected Bound via official metadata, got {other:?}"),
    }

    // Case 1f: Authoritative official CLI status window_hwnd matching new window B.
    let engine_cli_official = UuBindingEngine::new();
    let exec = MockExecutor::new(&[]);
    exec.state
        .lock()
        .expect("lock")
        .status_window_hwnds
        .insert("dev-B".to_owned(), b_inst.hwnd);
    let topo = ScriptedTopology::new(vec![
        UuTopologySnapshot::default(),
        UuTopologySnapshot::default(),
        topo_with_b,
    ]);
    let outcome = engine_cli_official
        .connect_and_bind(
            &exec,
            Path::new("uuyc-cli.exe"),
            "dev-B",
            &topo,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect_and_bind official status hwnd");
    match outcome {
        UuConnectOutcome::Bound { session, .. } => {
            assert_eq!(session.instance, b_inst);
            match &session.binding_proof {
                BindingProof::OfficialDeviceAssociation { source, field, .. } => {
                    assert_eq!(source, "uuyc_cli_status");
                    assert_eq!(field, "window_hwnd");
                }
                other => panic!("unexpected proof: {other:?}"),
            }
        }
        other => panic!("expected Bound via official status hwnd, got {other:?}"),
    }

    // Case 1g: Official status hwnd points at old window A whose own official
    // metadata names a DIFFERENT device (dev-A). Must NOT hijack A for dev-B.
    let engine_conflict = UuBindingEngine::new();
    let mut raw_a_meta = raw_session_window(a_inst, "Old A", a_inst.hwnd + 1);
    raw_a_meta.official_device_id = Some("dev-A".to_owned());
    let win_a_meta = classify_one(raw_a_meta);
    let topo_a_meta = topo_with(vec![win_a_meta]);
    engine_conflict
        .confirm_bind("dev-A", a_inst, &topo_a_meta)
        .expect("bind A");
    let exec = MockExecutor::new(&["dev-A"]);
    exec.state
        .lock()
        .expect("lock")
        .status_window_hwnds
        .insert("dev-B".to_owned(), a_inst.hwnd);
    let topo = ScriptedTopology::new(vec![
        topo_a_meta.clone(),
        topo_a_meta.clone(),
        topo_a_meta.clone(),
    ]);
    let outcome = engine_conflict
        .connect_and_bind(
            &exec,
            Path::new("uuyc-cli.exe"),
            "dev-B",
            &topo,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect_and_bind conflicting metadata");
    match outcome {
        UuConnectOutcome::PendingWindow { device_id, .. } => assert_eq!(device_id, "dev-B"),
        other => panic!("conflicting metadata must not bind A to B, got {other:?}"),
    }
    assert!(engine_conflict.binding("dev-B").is_none());
    assert_eq!(
        engine_conflict.binding("dev-A").map(|b| b.instance),
        Some(a_inst)
    );
}

// ---------------------------------------------------------------------------
// 2. Two identically-titled windows -> Candidate with both; confirm_bind exact
//    and anti-hijack rejection; reuse live binding without re-running connect
// ---------------------------------------------------------------------------

#[tokio::test]
async fn two_identical_title_windows_require_explicit_confirm_and_reject_hijack() {
    let w1_inst = inst(0x301, 4000, 900, 1);
    let w2_inst = inst(0x302, 4000, 900, 2);
    let w1 = session_window(w1_inst, "办公室电脑");
    let w2 = session_window(w2_inst, "办公室电脑");
    let after_topo = topo_with(vec![w1.clone(), w2.clone()]);

    let engine = UuBindingEngine::new();
    let exec = MockExecutor::new(&[]);
    let topo = ScriptedTopology::new(vec![
        UuTopologySnapshot::default(),
        UuTopologySnapshot::default(),
        after_topo.clone(),
    ]);
    let outcome = engine
        .connect_and_bind(
            &exec,
            Path::new("uuyc-cli.exe"),
            "dev-B",
            &topo,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect_and_bind");
    match &outcome {
        UuConnectOutcome::Candidate {
            device_id,
            candidates,
            reason,
        } => {
            assert_eq!(device_id, "dev-B");
            assert_eq!(candidates.len(), 2, "must surface both identical-title windows");
            let instances: HashSet<WindowInstanceId> =
                candidates.iter().map(|c| c.instance).collect();
            assert!(instances.contains(&w1_inst));
            assert!(instances.contains(&w2_inst));
            assert!(candidates.iter().all(|c| c.label == "办公室电脑"));
            assert!(candidates.iter().all(|c| c.thumbnail_png.is_none()));
            assert!(reason.contains("explicit confirmation"), "reason: {reason}");
        }
        other => panic!("expected Candidate with both windows, got {other:?}"),
    }
    assert!(
        engine.binding("dev-B").is_none(),
        "must never silently pick the first identical-title window"
    );

    // Explicit confirmation binds the EXACT chosen instance.
    let bound = engine
        .confirm_bind("dev-B", w2_inst, &after_topo)
        .expect("confirm_bind dev-B to second window");
    assert_eq!(bound.device_id, "dev-B");
    assert_eq!(bound.instance, w2_inst);
    assert_eq!(bound.stage_hwnd, w2.stage_hwnd);
    assert_eq!(bound.label, "办公室电脑");
    assert!(bound.binding_proof.is_explicit());
    assert_eq!(engine.binding("dev-B").map(|b| b.instance), Some(w2_inst));

    // Hijacking an already-bound instance for another device MUST fail.
    let hijack = engine
        .confirm_bind("dev-C", w2_inst, &after_topo)
        .expect_err("hijack must be rejected");
    assert!(
        matches!(hijack, RemoteDriverError::InvalidArguments(_)),
        "unexpected error: {hijack:?}"
    );
    assert!(engine.binding("dev-C").is_none());
    assert_eq!(engine.binding("dev-B").map(|b| b.instance), Some(w2_inst));

    // Confirming a non-live / stale instance fails.
    let stale = inst(0x999, 4000, 900, 99);
    let stale_err = engine
        .confirm_bind("dev-C", stale, &after_topo)
        .expect_err("stale instance must fail");
    assert!(matches!(stale_err, RemoteDriverError::TargetStopped { .. }));

    // Existing live binding is reused WITHOUT re-running `device connect` once
    // CLI status confirms dev-B is connected and no other device claims its hwnd.
    let exec_reuse = MockExecutor::new(&["dev-B"]);
    let topo_reuse = ScriptedTopology::new(vec![after_topo.clone()]);
    let reused = engine
        .connect_and_bind(
            &exec_reuse,
            Path::new("uuyc-cli.exe"),
            "dev-B",
            &topo_reuse,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("reuse existing binding");
    match reused {
        UuConnectOutcome::Bound {
            session,
            reused_existing,
        } => {
            assert!(reused_existing);
            assert_eq!(session.device_id, "dev-B");
            assert_eq!(session.instance, w2_inst);
        }
        other => panic!("expected Bound(reused_existing=true), got {other:?}"),
    }
    let reuse_calls = exec_reuse.calls();
    assert!(
        !reuse_calls
            .iter()
            .any(|call| call.get(1).map(String::as_str) == Some("connect")),
        "reusing a live binding must not invoke device connect: {reuse_calls:?}"
    );
    assert_eq!(
        reuse_calls,
        vec![vec!["device".to_owned(), "status".to_owned(), "--json".to_owned()]],
        "reuse boundary must verify CLI status exactly once"
    );
    assert_eq!(topo_reuse.calls(), 1);
}

// ---------------------------------------------------------------------------
// 3. HWND reuse expires bindings immediately and fails write preflight
// ---------------------------------------------------------------------------

#[test]
fn hwnd_reuse_expires_bindings_and_fails_preflight_write_check() {
    let old = inst(0x100, 1000, 555, 1);
    let old_win = session_window(old, "Target");
    let old_topo = topo_with(vec![old_win.clone()]);

    let assert_reuse_expires = |new_instance: WindowInstanceId| {
        let engine = UuBindingEngine::new();
        let bound = engine
            .confirm_bind("dev-A", old, &old_topo)
            .expect("bind old instance");
        assert_eq!(bound.instance, old);

        // Control: same exact instance in topology keeps binding.
        let same_expired = engine.verify_or_expire_bindings(&old_topo);
        assert!(same_expired.is_empty());
        assert_eq!(engine.binding("dev-A").map(|b| b.instance), Some(old));

        // Same numeric hwnd, different pid / start / generation -> HUGE red flag.
        let new_win = session_window(new_instance, "Target");
        let reused_topo = topo_with(vec![new_win]);
        let expired = engine.verify_or_expire_bindings(&reused_topo);
        assert_eq!(expired.len(), 1, "reused HWND must expire immediately");
        assert_eq!(expired[0].device_id, "dev-A");
        assert_eq!(expired[0].reason, "hwnd_reused");
        assert_eq!(expired[0].replacement_instance, Some(new_instance));
        assert!(
            engine.binding("dev-A").is_none(),
            "expired binding must be removed"
        );

        // Write preflight must fail against the reused window instance.
        let ops = MockOps::with_window(
            new_instance,
            new_instance.hwnd + 1,
            Rect {
                x: 10,
                y: 10,
                width: 1000,
                height: 700,
            },
        );
        // Set foreground to the same numeric hwnd so only identity mismatch fails.
        ops.set_foreground(old.hwnd);
        let preflight_err = verify_write_preflight(
            &ops,
            &old,
            new_instance.hwnd + 1,
            InputMode::Foreground,
        )
        .expect_err("preflight must reject HWND reuse");
        assert!(
            matches!(preflight_err, RemoteDriverError::TargetStopped { .. }),
            "unexpected preflight error: {preflight_err:?}"
        );
        assert_eq!(
            ops.release_calls(),
            0,
            "pre-dispatch preflight failure must not trigger mid-batch release"
        );

        // Mid-batch identity change also fails with FocusFailed + releases held inputs.
        let mid_err = verify_batch_step_focus(&ops, &old, new_instance.hwnd + 1)
            .expect_err("mid-batch HWND reuse must abort");
        assert!(matches!(mid_err, RemoteDriverError::FocusFailed { .. }));
        assert_eq!(ops.release_calls(), 1);
    };

    // Different PID (process restarted and Windows recycled HWND).
    assert_reuse_expires(inst(0x100, 2000, 555, 1));
    // Same PID, different process start time (100ns FILETIME).
    assert_reuse_expires(inst(0x100, 1000, 999, 1));
    // Same PID/start, different instance generation.
    assert_reuse_expires(inst(0x100, 1000, 555, 2));

    // Window disappeared entirely -> window_instance_gone.
    let engine = UuBindingEngine::new();
    engine
        .confirm_bind("dev-A", old, &old_topo)
        .expect("bind old");
    let expired = engine.verify_or_expire_bindings(&UuTopologySnapshot::default());
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].reason, "window_instance_gone");
    assert!(engine.binding("dev-A").is_none());
}

// ---------------------------------------------------------------------------
// 4. Invalid device_id values -> ZERO executor invocations
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invalid_device_ids_are_rejected_with_zero_executor_calls() {
    let invalid_ids = [
        "",
        "   ",
        "-f",
        "--all",
        "dev-1\nrm",
        "dev-1\0bad",
        "dev-1\r\n",
        "dev\u{001b}[31m",
        "dev\u{007f}",
        "dev\u{0085}bad",
    ];
    for bad in invalid_ids {
        let err = validate_uuyc_device_id(bad).expect_err("invalid id must fail");
        assert!(
            matches!(err, RemoteDriverError::InvalidArguments(_)),
            "unexpected error for {bad:?}: {err:?}"
        );
    }
    assert_eq!(
        validate_uuyc_device_id("  dev-100  ").expect("trimmed valid id"),
        "dev-100"
    );
    assert_eq!(validate_uuyc_device_id("dev-100").expect("valid id"), "dev-100");

    let exec = MockExecutor::new(&["dev-A"]);
    let engine = UuBindingEngine::new();
    let cli = Path::new("uuyc-cli.exe");

    for bad in invalid_ids {
        // disconnect CLI wrapper
        let res = disconnect_device_with_executor(
            &exec,
            cli,
            bad,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await;
        assert!(res.is_err(), "disconnect_device_with_executor must reject {bad:?}");

        // disconnect_device_safe binding wrapper (must not even read status)
        let res = engine
            .disconnect_device_safe(
                &exec,
                cli,
                bad,
                None::<&UuTopologySnapshot>,
                Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await;
        assert!(res.is_err(), "disconnect_device_safe must reject {bad:?}");

        // connect / status guards
        assert!(
            connect_device_with_executor(
                &exec,
                cli,
                bad,
                Duration::from_secs(2),
                CancellationToken::new()
            )
            .await
            .is_err()
        );
        assert!(
            query_status_with_executor(
                &exec,
                cli,
                bad,
                Duration::from_secs(2),
                CancellationToken::new()
            )
            .await
            .is_err()
        );
    }

    assert!(
        exec.calls().is_empty(),
        "invalid IDs must produce ZERO executor invocations, got {:?}",
        exec.calls()
    );
}

// ---------------------------------------------------------------------------
// 5. Valid disconnect for B disconnects only B while sibling A stays connected
// ---------------------------------------------------------------------------

#[tokio::test]
async fn valid_disconnect_for_b_leaves_sibling_a_connected_and_distinguishes_status() {
    let a_inst = inst(0xA0, 1000, 555, 1);
    let b_inst = inst(0xB0, 1000, 555, 2);
    let win_a = session_window(a_inst, "Sibling A");
    let win_b = session_window(b_inst, "Sibling B");
    let topo = topo_with(vec![win_a.clone(), win_b.clone()]);

    let engine = UuBindingEngine::new();
    engine
        .confirm_bind("dev-A", a_inst, &topo)
        .expect("bind A");
    engine
        .confirm_bind("dev-B", b_inst, &topo)
        .expect("bind B");

    let exec = MockExecutor::new(&["dev-A", "dev-B"]);
    let cli = Path::new("uuyc-cli.exe");

    // First prove status_unavailable is strictly distinct from explicit disconnected.
    exec.state.lock().expect("lock").fail_status = true;
    let unavailable = query_status_with_executor(
        &exec,
        cli,
        "dev-B",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("status query returns snapshot even on transport failure");
    assert!(unavailable.is_status_unavailable());
    assert!(!unavailable.is_explicitly_disconnected());
    assert!(!unavailable.is_connected());
    assert_eq!(unavailable.state(), UuycConnectionState::StatusUnavailable);
    assert!(unavailable.error.is_some());
    exec.state.lock().expect("lock").fail_status = false;
    exec.clear_calls();

    // Valid disconnect for B only.
    let report = engine
        .disconnect_device_safe(
            &exec,
            cli,
            "dev-B",
            Some(&topo),
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect B");
    assert_eq!(report.device_id, "dev-B");
    assert!(report.target_gone, "B must be verified gone in status readback");
    assert!(!report.status_snapshot.is_status_unavailable());
    assert!(!report.status_snapshot.is_connected());
    assert!(report.status_snapshot.is_explicitly_disconnected());
    assert_eq!(report.status_snapshot.state(), UuycConnectionState::Disconnected);
    assert_eq!(
        report.sibling_connected_ids,
        vec!["dev-A".to_owned()],
        "sibling A must remain connected"
    );
    assert!(report.lost_sibling_ids.is_empty());
    assert_eq!(
        report.binding_expired.as_ref().map(|b| b.instance),
        Some(b_inst)
    );
    assert!(engine.binding("dev-B").is_none(), "B binding must expire");
    assert_eq!(
        engine.binding("dev-A").map(|b| b.instance),
        Some(a_inst),
        "A binding must stay intact"
    );
    // B's window still exists in topology -> reported as lingering, never force-killed.
    assert!(report.residual_windows_observed);
    assert_eq!(report.lingering_windows, Some(vec![b_inst]));
    assert!(
        report.warnings.iter().any(|w| w.contains("remain open")),
        "warnings: {:?}",
        report.warnings
    );

    // Exact CLI call sequence: status(before) -> disconnect B -> status(after).
    let calls = exec.calls();
    assert_eq!(calls.len(), 3, "unexpected calls: {calls:?}");
    assert_eq!(calls[0], vec!["device", "status", "--json"]);
    assert_eq!(
        calls[1],
        vec!["device", "disconnect", "dev-B", "--json"],
        "disconnect must carry explicit device_id positional arg"
    );
    assert_eq!(calls[2], vec!["device", "status", "--json"]);
    for call in &calls {
        if call.get(1).map(String::as_str) == Some("disconnect") {
            assert!(
                call.len() >= 4 && call[2] == "dev-B",
                "unsafe disconnect invocation: {call:?}"
            );
        }
    }

    // Direct explicit-disconnected status snapshot (B listed as disconnected).
    let snap = query_status_with_executor(
        &exec,
        cli,
        "dev-B",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("status after disconnect");
    assert!(!snap.is_status_unavailable());
    assert!(snap.is_explicitly_disconnected());
    assert!(snap.listed_explicitly);
    assert_eq!(snap.connected_device_ids, vec!["dev-A".to_owned()]);

    // If status becomes unavailable AFTER the disconnect command, target_gone
    // must be false and a warning recorded (never pretend verification).
    let engine_unavail = UuBindingEngine::new();
    engine_unavail
        .confirm_bind("dev-A", a_inst, &topo)
        .expect("bind A");
    engine_unavail
        .confirm_bind("dev-B", b_inst, &topo)
        .expect("bind B");
    let exec_unavail = MockExecutor::new(&["dev-A", "dev-B"]);
    exec_unavail
        .state
        .lock()
        .expect("lock")
        .fail_status_on_disconnect = true;
    let report_unavail = engine_unavail
        .disconnect_device_safe(
            &exec_unavail,
            cli,
            "dev-B",
            None::<&UuTopologySnapshot>,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect with unavailable post-status");
    assert!(!report_unavail.target_gone);
    assert!(report_unavail.status_snapshot.is_status_unavailable());
    assert!(!report_unavail.residual_windows_observed);
    assert_eq!(report_unavail.lingering_windows, None);
    assert!(
        report_unavail
            .warnings
            .iter()
            .any(|w| w.contains("status_unavailable")),
        "warnings: {:?}",
        report_unavail.warnings
    );
    assert!(engine_unavail.binding("dev-B").is_none());
    // Sibling A binding remains intact even when status readback failed.
    assert_eq!(
        engine_unavail.binding("dev-A").map(|b| b.instance),
        Some(a_inst)
    );
}

// ---------------------------------------------------------------------------
// 6. Frame math tests
// ---------------------------------------------------------------------------

fn make_rgba(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
    let mut out = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for y in 0..height {
        for x in 0..width {
            let [r, g, b] = pixel(x, y);
            out.extend_from_slice(&[r, g, b, 255]);
        }
    }
    out
}

#[test]
fn frame_math_letterbox_pillarbox_asymmetry_four_sided_and_all_black() {
    let opts = BlackBarOptions::default();

    // Symmetric letterbox: top 20 + bottom 20 black bars on 100x100.
    let letterbox = make_rgba(100, 100, |_x, y| {
        if !(20..80).contains(&y) {
            [0, 0, 0]
        } else {
            [200, 100, 50]
        }
    });
    let res = compute_stream_content_rect(&letterbox, 100, 100, &opts);
    assert!(res.trimmed);
    assert_eq!(res.axis, TrimAxis::Letterbox);
    assert_eq!(res.reason, None);
    assert_eq!(
        res.rect,
        Rect {
            x: 0,
            y: 20,
            width: 100,
            height: 60
        }
    );
    let margins = res.margins.expect("margins");
    assert_eq!((margins.top, margins.bottom, margins.left, margins.right), (20, 20, 0, 0));

    // Symmetric pillarbox: left 15 + right 15 black bars on 100x100.
    let pillarbox = make_rgba(100, 100, |x, _y| {
        if !(15..85).contains(&x) {
            [0, 0, 0]
        } else {
            [40, 180, 220]
        }
    });
    let res = compute_stream_content_rect(&pillarbox, 100, 100, &opts);
    assert!(res.trimmed);
    assert_eq!(res.axis, TrimAxis::Pillarbox);
    assert_eq!(res.reason, None);
    assert_eq!(
        res.rect,
        Rect {
            x: 15,
            y: 0,
            width: 70,
            height: 100
        }
    );
    let margins = res.margins.expect("margins");
    assert_eq!((margins.top, margins.bottom, margins.left, margins.right), (0, 0, 15, 15));

    // Symmetry tolerance boundary: top 10, bottom 13 (diff 3 <= default 3) trims.
    let sym_edge = make_rgba(100, 100, |_x, y| {
        if !(10..87).contains(&y) {
            [0, 0, 0]
        } else {
            [120, 120, 120]
        }
    });
    let res = compute_stream_content_rect(&sym_edge, 100, 100, &opts);
    assert!(res.trimmed);
    assert_eq!(res.axis, TrimAxis::Letterbox);
    assert_eq!(
        res.rect,
        Rect {
            x: 0,
            y: 10,
            width: 100,
            height: 77
        }
    );

    // Asymmetric bars rejected: top 10, bottom 30 (diff 20 > 3).
    let asym = make_rgba(100, 100, |_x, y| {
        if !(10..70).contains(&y) {
            [0, 0, 0]
        } else {
            [210, 40, 40]
        }
    });
    let res = compute_stream_content_rect(&asym, 100, 100, &opts);
    assert!(!res.trimmed);
    assert_eq!(res.axis, TrimAxis::None);
    assert_eq!(res.reason, None);
    assert_eq!(
        res.rect,
        Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 100
        }
    );
    let margins = res.margins.expect("margins");
    assert_eq!((margins.top, margins.bottom), (10, 30));

    // 4-sided thick margins rejected by mutual exclusivity guard.
    let four_sided = make_rgba(100, 100, |x, y| {
        if !(10..90).contains(&x) || !(10..90).contains(&y) {
            [0, 0, 0]
        } else {
            [30, 200, 90]
        }
    });
    let res = compute_stream_content_rect(&four_sided, 100, 100, &opts);
    assert!(!res.trimmed);
    assert_eq!(res.axis, TrimAxis::None);
    assert_eq!(res.reason.as_deref(), Some("four_sided_margin_rejected"));
    assert_eq!(
        res.rect,
        Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 100
        }
    );
    let margins = res.margins.expect("margins");
    assert_eq!((margins.top, margins.bottom, margins.left, margins.right), (10, 10, 10, 10));

    // Insufficient content: 40 top + 40 bottom leaves 20 rows < 25% min ratio.
    let too_thin = make_rgba(100, 100, |_x, y| {
        if !(40..60).contains(&y) {
            [0, 0, 0]
        } else {
            [10, 10, 200]
        }
    });
    let res = compute_stream_content_rect(&too_thin, 100, 100, &opts);
    assert!(!res.trimmed);
    assert_eq!(res.reason.as_deref(), Some("insufficient_content"));
    assert_eq!(res.rect.width, 100);
    assert_eq!(res.rect.height, 100);

    // All-black image NEVER collapses to 0x0; keeps full dimensions with reason.
    let all_black = vec![0u8; 128 * 72 * 4];
    let res = compute_stream_content_rect(&all_black, 128, 72, &opts);
    assert!(!res.trimmed);
    assert_eq!(res.axis, TrimAxis::None);
    assert_eq!(res.reason.as_deref(), Some("all_black"));
    assert_eq!(res.rect.width, 128);
    assert_eq!(res.rect.height, 72);
    assert_ne!(res.rect.width, 0);
    assert_ne!(res.rect.height, 0);

    // 1x1 all-black also keeps 1x1, never 0x0.
    let tiny_black = vec![0u8; 4];
    let res = compute_stream_content_rect(&tiny_black, 1, 1, &opts);
    assert_eq!(res.rect.width, 1);
    assert_eq!(res.rect.height, 1);
    assert_eq!(res.reason.as_deref(), Some("all_black"));

    // Missing/short pixel data reports no_pixel_data and keeps full rect.
    let res = compute_stream_content_rect(&[0u8; 10], 100, 100, &opts);
    assert_eq!(res.reason.as_deref(), Some("no_pixel_data"));
    assert_eq!((res.rect.width, res.rect.height), (100, 100));

    // Disabled auto-trim keeps full rect.
    let disabled = BlackBarOptions {
        auto_trim_black_bars: false,
        ..BlackBarOptions::default()
    };
    let res = compute_stream_content_rect(&letterbox, 100, 100, &disabled);
    assert!(!res.trimmed);
    assert_eq!(res.axis, TrimAxis::None);
    assert_eq!(res.reason, None);
    assert_eq!((res.rect.width, res.rect.height), (100, 100));
}

#[test]
fn frame_math_explicit_aspect_override_and_parser() {
    assert_eq!(parse_aspect_ratio(&RemoteAspectSpec::Text("16:9".into())), Some(16.0 / 9.0));
    assert_eq!(parse_aspect_ratio(&RemoteAspectSpec::Text("16/9".into())), Some(16.0 / 9.0));
    assert_eq!(parse_aspect_ratio(&RemoteAspectSpec::Text("16x9".into())), Some(16.0 / 9.0));
    assert_eq!(parse_aspect_ratio(&RemoteAspectSpec::Text("16X9".into())), Some(16.0 / 9.0));
    assert_eq!(parse_aspect_ratio(&RemoteAspectSpec::Text(" 4 : 3 ".into())), Some(4.0 / 3.0));
    assert!((parse_aspect_ratio(&RemoteAspectSpec::Text("1.7777778".into())).unwrap_or(0.0) - 1.7777778).abs() < 1e-9);
    assert_eq!(parse_aspect_ratio(&RemoteAspectSpec::Number(1.5)), Some(1.5));
    for bad in ["", "abc", "0:1", "1:0", "-16:9", "100:1", "1:100", "16:", ":9", "16.9.9"] {
        assert_eq!(
            parse_aspect_ratio(&RemoteAspectSpec::Text(bad.into())),
            None,
            "expected invalid aspect {bad:?}"
        );
    }
    assert_eq!(parse_aspect_ratio(&RemoteAspectSpec::Number(0.05)), None);
    assert_eq!(parse_aspect_ratio(&RemoteAspectSpec::Number(12.0)), None);
    assert_eq!(parse_aspect_ratio(&RemoteAspectSpec::Number(f64::NAN)), None);

    // 200x100 (2.0) with 1:1 aspect -> pillarbox-inscribed 100x100 centered at x=50.
    let opts = BlackBarOptions::default().with_aspect("1:1");
    let frame = make_rgba(200, 100, |_x, _y| [200, 200, 200]);
    let res = compute_stream_content_rect(&frame, 200, 100, &opts);
    assert!(res.trimmed);
    assert_eq!(res.axis, TrimAxis::Pillarbox);
    assert_eq!(res.reason, None);
    assert_eq!(
        res.rect,
        Rect {
            x: 50,
            y: 0,
            width: 100,
            height: 100
        }
    );

    // 100x100 (1.0) with 16:9 aspect -> letterbox-inscribed 100x56 centered at y=22.
    let opts = BlackBarOptions::default().with_aspect("16:9");
    let frame = make_rgba(100, 100, |_x, _y| [200, 200, 200]);
    let res = compute_stream_content_rect(&frame, 100, 100, &opts);
    assert!(res.trimmed);
    assert_eq!(res.axis, TrimAxis::Letterbox);
    assert_eq!(
        res.rect,
        Rect {
            x: 0,
            y: 22,
            width: 100,
            height: 56
        }
    );

    // 16:9 canvas with 16:9 override -> within 0.004 tolerance, no trim.
    let opts = BlackBarOptions::default().with_aspect("16:9");
    let frame = make_rgba(160, 90, |_x, _y| [200, 200, 200]);
    let res = compute_stream_content_rect(&frame, 160, 90, &opts);
    assert!(!res.trimmed);
    assert_eq!(res.axis, TrimAxis::None);
    assert_eq!((res.rect.width, res.rect.height), (160, 90));

    // Explicit aspect override takes priority over auto black-bar scan.
    let letterboxed = make_rgba(100, 100, |_x, y| {
        if !(20..80).contains(&y) { [0, 0, 0] } else { [180, 80, 20] }
    });
    let opts = BlackBarOptions::default().with_aspect("1:1");
    let res = compute_stream_content_rect(&letterboxed, 100, 100, &opts);
    assert!(!res.trimmed);
    assert_eq!(res.axis, TrimAxis::None);
    assert_eq!((res.rect.width, res.rect.height), (100, 100));
}

// ---------------------------------------------------------------------------
// 7. Topology tests
// ---------------------------------------------------------------------------

#[test]
fn topology_classification_stage_priority_launchers_and_offscreen() {
    // Class regex helpers mirror donor JS regexes.
    assert!(is_qt_main_window_class("Qt5152QWindowIcon"));
    assert!(is_qt_main_window_class("qt6qwindowicon"));
    assert!(!is_qt_main_window_class("QtQWindowIcon"));
    assert!(!is_qt_main_window_class("Qt5152QWindowIconExtra"));
    assert!(is_qt_popup_toolbar_class("Qt5152QWindowToolSaveBits"));
    assert!(!is_qt_popup_toolbar_class("Qt5152QWindowIcon"));
    assert!(is_chrome_embed_class("Chrome_WidgetWin_1"));
    assert!(is_chrome_embed_class("chrome_widgetwin_0"));
    assert!(is_chrome_embed_class("Chrome_RenderWidgetHostHWND"));
    assert!(!is_chrome_embed_class("Chrome_WidgetWin_"));
    assert!(!is_chrome_embed_class("Chrome_WidgetWin_abc"));

    let monitors = vec![full_hd_monitor()];

    // Session window with visible inner stages: GameViewer-titled child wins
    // even though another visible Qt child has larger area; hidden GameViewer
    // child with huge area is ignored.
    let s_inst = inst(0x500, 777, 123456, 1);
    let mut session_raw = raw_session_window(s_inst, "Studio PC", 0x502);
    session_raw.children = vec![
        RawChildWindow {
            hwnd: 0x501,
            class_name: "Qt5152QWindowIcon".to_owned(),
            title: "Other Stage".to_owned(),
            visible: true,
            bounds: None,
            client_bounds: Some(Rect {
                x: 110,
                y: 110,
                width: 1000,
                height: 700,
            }),
        },
        RawChildWindow {
            hwnd: 0x502,
            class_name: "Qt5152QWindowIcon".to_owned(),
            title: "GameViewer".to_owned(),
            visible: true,
            bounds: None,
            client_bounds: Some(Rect {
                x: 120,
                y: 130,
                width: 800,
                height: 500,
            }),
        },
        RawChildWindow {
            hwnd: 0x503,
            class_name: "Qt5152QWindowIcon".to_owned(),
            title: "GameViewer".to_owned(),
            visible: false,
            bounds: None,
            client_bounds: Some(Rect {
                x: 0,
                y: 0,
                width: 1900,
                height: 1000,
            }),
        },
    ];

    // Launcher by title "UU远程".
    let launcher_title = RawUuWindow {
        instance: inst(0x601, 777, 123456, 2),
        class_name: "Qt5152QWindowIcon".to_owned(),
        title: "UU远程".to_owned(),
        visible: true,
        is_iconic: false,
        dpi: 96,
        outer_bounds: Rect { x: 50, y: 50, width: 900, height: 600 },
        client_bounds: Some(Rect { x: 50, y: 50, width: 900, height: 600 }),
        children: Vec::new(),
        official_device_id: None,
        official_connected: None,
    };

    // Launcher by embedded Chromium child (even with a session-looking title).
    let launcher_chromium = RawUuWindow {
        instance: inst(0x602, 777, 123456, 3),
        class_name: "Qt5152QWindowIcon".to_owned(),
        title: "Some Device Title".to_owned(),
        visible: true,
        is_iconic: false,
        dpi: 96,
        outer_bounds: Rect { x: 50, y: 50, width: 900, height: 600 },
        client_bounds: Some(Rect { x: 50, y: 50, width: 900, height: 600 }),
        children: vec![RawChildWindow {
            hwnd: 0x603,
            class_name: "Chrome_WidgetWin_1".to_owned(),
            title: String::new(),
            visible: true,
            bounds: None,
            client_bounds: Some(Rect { x: 60, y: 60, width: 800, height: 500 }),
        }],
        official_device_id: None,
        official_connected: None,
    };

    // Launcher with empty title gets default label "UU Remote".
    let launcher_empty_title = RawUuWindow {
        instance: inst(0x604, 777, 123456, 4),
        class_name: "Qt5152QWindowIcon".to_owned(),
        title: "   ".to_owned(),
        visible: true,
        is_iconic: false,
        dpi: 96,
        outer_bounds: Rect { x: 50, y: 50, width: 900, height: 600 },
        client_bounds: None,
        children: Vec::new(),
        official_device_id: None,
        official_connected: None,
    };

    // Popup toolbar -> ignored with ToolbarPopup.
    let popup = RawUuWindow {
        instance: inst(0x701, 777, 123456, 5),
        class_name: "Qt5152QWindowToolSaveBits".to_owned(),
        title: "toolbar".to_owned(),
        visible: true,
        is_iconic: false,
        dpi: 96,
        outer_bounds: Rect { x: 200, y: 200, width: 200, height: 60 },
        client_bounds: None,
        children: Vec::new(),
        official_device_id: None,
        official_connected: None,
    };

    // Non-Qt window -> ignored with NonQtWindow.
    let non_qt = RawUuWindow {
        instance: inst(0x702, 888, 123456, 6),
        class_name: "Notepad".to_owned(),
        title: "notes".to_owned(),
        visible: true,
        is_iconic: false,
        dpi: 96,
        outer_bounds: Rect { x: 300, y: 300, width: 600, height: 400 },
        client_bounds: None,
        children: Vec::new(),
        official_device_id: None,
        official_connected: None,
    };

    // Hidden non-iconic window -> omitted from every bucket.
    let hidden = RawUuWindow {
        instance: inst(0x703, 777, 123456, 7),
        class_name: "Qt5152QWindowIcon".to_owned(),
        title: "Hidden Session".to_owned(),
        visible: false,
        is_iconic: false,
        dpi: 96,
        outer_bounds: Rect { x: 100, y: 100, width: 800, height: 600 },
        client_bounds: None,
        children: Vec::new(),
        official_device_id: None,
        official_connected: None,
    };

    // Minimized by iconic flag (and Windows -32000 trick coordinates).
    let minimized = RawUuWindow {
        instance: inst(0x704, 777, 123456, 8),
        class_name: "Qt5152QWindowIcon".to_owned(),
        title: "Minimized Session".to_owned(),
        visible: true,
        is_iconic: true,
        dpi: 0,
        outer_bounds: Rect { x: -32000, y: -32000, width: 1200, height: 800 },
        client_bounds: None,
        children: Vec::new(),
        official_device_id: None,
        official_connected: None,
    };

    // Minimized detected solely from -32000/-32000 coordinates.
    let minimized_coords = RawUuWindow {
        instance: inst(0x705, 777, 123456, 9),
        class_name: "Qt5152QWindowIcon".to_owned(),
        title: "Minimized Coords".to_owned(),
        visible: true,
        is_iconic: false,
        dpi: 144,
        outer_bounds: Rect { x: -32000, y: -32000, width: 1200, height: 800 },
        client_bounds: None,
        children: Vec::new(),
        official_device_id: None,
        official_connected: None,
    };

    // Offscreen: on screen among monitors list but <8% overlap and header <96px.
    let offscreen = RawUuWindow {
        instance: inst(0x706, 777, 123456, 10),
        class_name: "Qt5152QWindowIcon".to_owned(),
        title: "Offscreen Session".to_owned(),
        visible: true,
        is_iconic: false,
        dpi: 96,
        outer_bounds: Rect { x: 1910, y: 100, width: 800, height: 600 },
        client_bounds: Some(Rect { x: 1910, y: 100, width: 800, height: 600 }),
        children: Vec::new(),
        official_device_id: None,
        official_connected: None,
    };

    let raw = vec![
        session_raw,
        launcher_title,
        launcher_chromium,
        launcher_empty_title,
        popup,
        non_qt,
        hidden,
        minimized,
        minimized_coords,
        offscreen,
    ];
    let snap = classify_uu_windows(&raw, &monitors);

    assert_eq!(snap.sessions.len(), 4, "sessions: {:?}", snap.sessions);
    assert_eq!(snap.launchers.len(), 3, "launchers: {:?}", snap.launchers);
    assert_eq!(snap.ignored.len(), 2, "ignored: {:?}", snap.ignored);

    // Main session prefers visible GameViewer stage child over larger child / outer.
    let studio = snap
        .sessions
        .iter()
        .find(|s| s.hwnd == 0x500)
        .expect("studio session");
    assert_eq!(studio.id, "uu:1280");
    assert_eq!(studio.instance, s_inst);
    assert_eq!(studio.pid, 777);
    assert_eq!(studio.process_start_time_100ns, 123456);
    assert!(studio.has_inner_stage);
    assert_eq!(studio.stage_hwnd, 0x502);
    assert_eq!(
        studio.canvas_bounds,
        Rect {
            x: 120,
            y: 130,
            width: 800,
            height: 500
        }
    );
    assert_eq!(
        studio.outer_bounds,
        Rect {
            x: 100,
            y: 100,
            width: 1280,
            height: 800
        }
    );
    assert_eq!(studio.state, UuWindowState::Active);
    assert_eq!(studio.scale_factor, 1.0);

    // Launchers excluded from sessions and preserve title/instance.
    assert!(snap.sessions.iter().all(|s| s.instance != inst(0x601, 777, 123456, 2)));
    let l_title = snap
        .launchers
        .iter()
        .find(|l| l.hwnd == 0x601)
        .expect("title launcher");
    assert_eq!(l_title.title, "UU远程");
    let l_chrome = snap
        .launchers
        .iter()
        .find(|l| l.hwnd == 0x602)
        .expect("chromium launcher");
    assert_eq!(l_chrome.title, "Some Device Title");
    let l_empty = snap
        .launchers
        .iter()
        .find(|l| l.hwnd == 0x604)
        .expect("empty title launcher");
    assert_eq!(l_empty.title, "UU Remote");

    // Popup toolbar + non-Qt ignored with expected reasons.
    assert!(snap.ignored.iter().any(|i| i.hwnd == 0x701
        && i.reason == cua_devices_remote::uu::topology::IgnoredWindowReason::ToolbarPopup));
    assert!(snap.ignored.iter().any(|i| i.hwnd == 0x702
        && i.reason == cua_devices_remote::uu::topology::IgnoredWindowReason::NonQtWindow));

    // Minimized states (flag and -32000 coords) + zero-DPI fallback to 96.
    let min_flag = snap
        .sessions
        .iter()
        .find(|s| s.hwnd == 0x704)
        .expect("minimized flag session");
    assert_eq!(min_flag.state, UuWindowState::Minimized);
    assert_eq!(min_flag.dpi, 96);
    assert_eq!(min_flag.scale_factor, 1.0);
    let min_coords = snap
        .sessions
        .iter()
        .find(|s| s.hwnd == 0x705)
        .expect("minimized coords session");
    assert_eq!(min_coords.state, UuWindowState::Minimized);
    assert_eq!(min_coords.dpi, 144);
    assert_eq!(min_coords.scale_factor, 1.5);

    // Offscreen state.
    let off = snap
        .sessions
        .iter()
        .find(|s| s.hwnd == 0x706)
        .expect("offscreen session");
    assert_eq!(off.state, UuWindowState::Offscreen);

    // Hidden window never appears anywhere.
    for s in &snap.sessions {
        assert_ne!(s.hwnd, 0x703);
    }
    for l in &snap.launchers {
        assert_ne!(l.hwnd, 0x703);
    }
    for i in &snap.ignored {
        assert_ne!(i.hwnd, 0x703);
    }

    // select_inner_stage_child returns the GameViewer-titled stage directly.
    let picked = select_inner_stage_child(&raw[0].children).expect("stage child");
    assert_eq!(picked.hwnd, 0x502);
}

#[test]
fn topology_offscreen_overlap_rules_and_rescue_bounds_stay_inside_work_area() {
    let monitors = vec![full_hd_monitor()];

    // Zero/empty inputs are never considered offscreen.
    assert!(!is_window_offscreen(
        Rect { x: 0, y: 0, width: 0, height: 0 },
        &monitors
    ));
    assert!(!is_window_offscreen(
        Rect { x: 0, y: 0, width: 100, height: 100 },
        &[]
    ));

    // Completely outside monitor -> offscreen.
    assert!(is_window_offscreen(
        Rect { x: 3000, y: 0, width: 800, height: 600 },
        &monitors
    ));

    // 10px overlap on right edge, 10/800 width, 600/600 height -> ratio 0.0125 < 0.08, header 10 < 96 -> offscreen.
    assert!(is_window_offscreen(
        Rect { x: 1910, y: 100, width: 800, height: 600 },
        &monitors
    ));

    // Overlap ratio 70*600/(800*600) = 0.0875 >= 0.08 -> NOT offscreen even
    // though header overlap width 70 < 96.
    assert!(!is_window_offscreen(
        Rect { x: 1850, y: 100, width: 800, height: 600 },
        &monitors
    ));

    // Tiny ratio (<0.08) but header overlap width 96 >= 96 -> NOT offscreen.
    // Width 1960 spanning x=1824..3784, height 2000: overlap 96*1080=103680 / (1960*2000=3920000) = 0.0264.
    assert!(!is_window_offscreen(
        Rect { x: 1824, y: 0, width: 1960, height: 2000 },
        &monitors
    ));

    // compute_rescue_bounds for Windows minimized -32000 window stays inside primary work area.
    let work = Rect { x: 0, y: 0, width: 1920, height: 1040 };
    let stranded = Rect { x: -32000, y: -32000, width: 1200, height: 800 };
    let rescued = compute_rescue_bounds(stranded, work, 0);
    assert_eq!(
        rescued,
        Rect {
            x: 360,
            y: 120,
            width: 1200,
            height: 800
        }
    );
    assert!(rescued.x >= work.x && rescued.y >= work.y);
    assert!(rescued.x + rescued.width as i32 <= work.x + work.width as i32);
    assert!(rescued.y + rescued.height as i32 <= work.y + work.height as i32);

    // Cascade index offsets placement, clamped to the work-area edge (y would
    // be 120 + 140 = 260 but max y offset is 1040 - 800 = 240).
    let cascaded = compute_rescue_bounds(stranded, work, 5);
    assert_eq!(cascaded.x, 360 + 5 * 28);
    assert_eq!(cascaded.y, 240);
    assert!(cascaded.x + cascaded.width as i32 <= work.x + work.width as i32);
    assert!(cascaded.y + cascaded.height as i32 <= work.y + work.height as i32);

    // Oversized window is clamped to work_area minus 32px margin and placed at 16px.
    let oversized = Rect { x: -500, y: -500, width: 4000, height: 3000 };
    let rescued = compute_rescue_bounds(oversized, work, 0);
    assert_eq!(rescued.width, 1888);
    assert_eq!(rescued.height, 1008);
    assert_eq!(rescued.x, 16);
    assert_eq!(rescued.y, 16);
    assert!(rescued.x + rescued.width as i32 <= 1920);
    assert!(rescued.y + rescued.height as i32 <= 1040);

    // Tiny outer bounds fall back to 1280x800 base size.
    let tiny = Rect { x: 0, y: 0, width: 50, height: 40 };
    let rescued = compute_rescue_bounds(tiny, work, 0);
    assert_eq!((rescued.width, rescued.height), (1280, 800));

    // Negative-origin work area (left-of-primary monitor) stays inside that monitor.
    let left_work = Rect { x: -1920, y: 0, width: 1920, height: 1040 };
    let rescued = compute_rescue_bounds(stranded, left_work, 0);
    assert_eq!(rescued.x, -1920 + 360);
    assert!(rescued.x >= left_work.x);
    assert!(rescued.x + rescued.width as i32 <= left_work.x + left_work.width as i32);

    // Zero work area falls back to 1920x1080.
    let zero = Rect { x: 0, y: 0, width: 0, height: 0 };
    let rescued = compute_rescue_bounds(stranded, zero, 0);
    assert_eq!(rescued.x, 360);
    assert_eq!(rescued.y, 140);
}

// ---------------------------------------------------------------------------
// 8. Win32 bridge tests
// ---------------------------------------------------------------------------

#[test]
fn win32_bridge_occluded_capture_and_background_strict_are_rejected() {
    let opts = BlackBarOptions::default();
    let rgba = make_rgba(100, 100, |_x, y| {
        if !(10..90).contains(&y) { [0, 0, 0] } else { [180, 90, 40] }
    });

    // Occluded screen-composite capture is ALWAYS rejected.
    let err = validate_captured_frame(
        CaptureSource::Screen { occluded: true },
        100,
        100,
        &rgba,
        &opts,
    )
    .expect_err("occluded capture must be rejected");
    assert!(
        matches!(err, RemoteDriverError::OccludedCapture(_)),
        "unexpected error: {err:?}"
    );

    // Positive controls: window-surface capture and unoccluded screen capture pass.
    let ok_window = validate_captured_frame(CaptureSource::Window, 100, 100, &rgba, &opts)
        .expect("window capture valid");
    assert_eq!(ok_window.width, 100);
    assert_eq!(ok_window.height, 100);
    assert!(ok_window.content.trimmed);
    assert_eq!(ok_window.content.axis, TrimAxis::Letterbox);
    assert_eq!(ok_window.content.rect.height, 80);

    let ok_screen = validate_captured_frame(
        CaptureSource::Screen { occluded: false },
        100,
        100,
        &rgba,
        &opts,
    )
    .expect("unoccluded screen capture valid");
    assert_eq!(ok_screen.source, CaptureSource::Screen { occluded: false });

    // Truncated buffer / empty dimensions fail loudly.
    let short_err = validate_captured_frame(CaptureSource::Window, 100, 100, &rgba[..16], &opts)
        .expect_err("truncated buffer must fail");
    assert!(matches!(short_err, RemoteDriverError::ExecutionFailed(_)));
    let empty_err = validate_captured_frame(CaptureSource::Window, 0, 100, &rgba, &opts)
        .expect_err("empty width must fail");
    assert!(matches!(empty_err, RemoteDriverError::ExecutionFailed(_)));

    // BackgroundStrict is explicitly unsupported with exact message.
    let expected_inst = inst(0x900, 1234, 999, 1);
    let ops = MockOps::with_window(
        expected_inst,
        0x901,
        Rect { x: 0, y: 0, width: 1000, height: 700 },
    );
    let bg_err = verify_write_preflight(
        &ops,
        &expected_inst,
        0x901,
        InputMode::BackgroundStrict,
    )
    .expect_err("background strict must fail");
    match bg_err {
        RemoteDriverError::Unsupported(msg) => {
            assert_eq!(msg, BACKGROUND_STRICT_UNSUPPORTED_MESSAGE);
            assert!(msg.contains("strict background input"));
            assert!(msg.contains("will not steal focus silently"));
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

#[test]
fn win32_bridge_preflight_mid_batch_focus_loss_and_rescue_safety() {
    let expected = inst(0x900, 1234, 999, 1);
    let stage = 0x901;
    let readback = Rect {
        x: 20,
        y: 24,
        width: 1180,
        height: 760,
    };
    let ops = MockOps::with_window(expected, stage, readback);

    // Happy path preflight succeeds for foreground mode.
    verify_write_preflight(&ops, &expected, stage, InputMode::Foreground)
        .expect("valid foreground preflight");

    // Foreground mismatch fails with FocusFailed carrying the actual foreground.
    ops.set_foreground(0xDEAD);
    let fg_err = verify_write_preflight(&ops, &expected, stage, InputMode::Foreground)
        .expect_err("non-foreground preflight must fail");
    match fg_err {
        RemoteDriverError::FocusFailed {
            hwnd,
            foreground_hwnd,
            ..
        } => {
            assert_eq!(hwnd, expected.hwnd);
            assert_eq!(foreground_hwnd, 0xDEAD);
        }
        other => panic!("expected FocusFailed, got {other:?}"),
    }
    assert_eq!(
        ops.release_calls(),
        0,
        "pre-dispatch preflight mismatch must not claim mid-batch release"
    );
    ops.set_foreground(expected.hwnd);

    // Missing/invalid stage child fails preflight.
    ops.remove_window(stage);
    let stage_err = verify_write_preflight(&ops, &expected, stage, InputMode::Foreground)
        .expect_err("missing stage child must fail");
    assert!(matches!(stage_err, RemoteDriverError::TargetStopped { .. }));

    // UIPI block on the stage child propagates as UipiBlocked.
    ops.add_window(stage);
    ops.block_uipi(stage);
    let uipi_err = verify_write_preflight(&ops, &expected, stage, InputMode::Foreground)
        .expect_err("UIPI block must fail");
    assert!(matches!(uipi_err, RemoteDriverError::UipiBlocked { .. }));

    // UIPI block on the top-level window also propagates as UipiBlocked.
    let ops_top_blocked = MockOps::with_window(
        expected,
        stage,
        Rect { x: 0, y: 0, width: 1000, height: 700 },
    );
    ops_top_blocked.block_uipi(expected.hwnd);
    let top_err = verify_write_preflight(&ops_top_blocked, &expected, stage, InputMode::Foreground)
        .expect_err("top-level UIPI block must fail");
    assert!(matches!(top_err, RemoteDriverError::UipiBlocked { .. }));
}

#[test]
fn win32_bridge_mid_batch_focus_loss_releases_held_inputs() {
    let expected = inst(0x900, 1234, 999, 1);
    let stage = 0x901;
    let ops = MockOps::with_window(
        expected,
        stage,
        Rect { x: 0, y: 0, width: 1000, height: 700 },
    );

    // Happy path mid-batch step: focus preserved, no release.
    verify_batch_step_focus(&ops, &expected, stage).expect("focus steady");
    assert_eq!(ops.release_calls(), 0);

    // Focus loss mid-batch -> FocusFailed + release_held_inputs invoked.
    ops.set_foreground(0xBEEF);
    let err = check_mid_batch_focus(&ops, &expected, stage).expect_err("focus lost mid-batch");
    match err {
        RemoteDriverError::FocusFailed {
            hwnd,
            foreground_hwnd,
            reason,
        } => {
            assert_eq!(hwnd, expected.hwnd);
            assert_eq!(foreground_hwnd, 0xBEEF);
            assert!(reason.contains("lost foreground focus mid-batch"), "reason: {reason}");
        }
        other => panic!("expected FocusFailed, got {other:?}"),
    }
    assert_eq!(ops.release_calls(), 1);

    // Restore focus, then reuse HWND mid-batch -> FocusFailed + release.
    ops.set_foreground(expected.hwnd);
    let reused = inst(expected.hwnd, 9999, 999, 1);
    ops.set_instance(expected.hwnd, Some(reused));
    let err = verify_batch_step_focus(&ops, &expected, stage).expect_err("instance changed");
    assert!(matches!(err, RemoteDriverError::FocusFailed { .. }));
    assert_eq!(ops.release_calls(), 2);

    // Restore instance, then stage vanishes mid-batch -> FocusFailed + release.
    ops.set_instance(expected.hwnd, Some(expected));
    ops.remove_window(stage);
    let err = verify_batch_step_focus(&ops, &expected, stage).expect_err("stage vanished");
    assert!(matches!(err, RemoteDriverError::FocusFailed { .. }));
    assert_eq!(ops.release_calls(), 3);
}

#[test]
fn win32_bridge_rescue_non_topmost_non_activating_with_bounds_readback() {
    let expected = inst(0x900, 1234, 999, 1);
    let target = Rect {
        x: 360,
        y: 120,
        width: 1200,
        height: 800,
    };
    let actual_readback = Rect {
        x: 372,
        y: 132,
        width: 1184,
        height: 784,
    };
    let ops = MockOps::with_window(expected, 0x901, actual_readback);
    ops.set_foreground(0x1234);

    let returned = rescue_window_with_ops(&ops, expected.hwnd, target).expect("rescue succeeds");

    // Always returns actual GetWindowRect readback, never the target request.
    assert_eq!(returned, actual_readback);
    assert_ne!(returned, target);
    assert_eq!(ops.bounds_calls(), 1);
    assert_eq!(ops.foreground(), 0x1234, "rescue must not change foreground");

    let specs = ops.rescue_specs();
    assert_eq!(specs.len(), 1);
    let spec = specs[0];
    assert_eq!(spec.hwnd, expected.hwnd);
    assert_eq!(spec.target_bounds, target);
    assert!(
        spec.restore_if_iconic,
        "rescue must restore iconic windows first"
    );
    assert_eq!(spec.iconic_restore_cmd, SW_SHOWNOACTIVATE);
    assert_eq!(spec.iconic_restore_cmd, 4);
    assert_ne!(spec.iconic_restore_cmd, SW_RESTORE_SENTINEL);
    // Never topmost: insert_after must be 0, never HWND_TOPMOST (-1).
    assert_eq!(spec.insert_after, SAFE_RESCUE_INSERT_AFTER);
    assert_eq!(spec.insert_after, 0);
    assert_ne!(spec.insert_after, HWND_TOPMOST_SENTINEL);
    // Non-activating / non-reordering / show flags.
    assert_eq!(spec.flags, SAFE_RESCUE_FLAGS);
    assert_ne!(spec.flags & SWP_NOZORDER, 0);
    assert_ne!(spec.flags & SWP_NOACTIVATE, 0);
    assert_ne!(spec.flags & SWP_SHOWWINDOW, 0);

    // If a move illegally changes foreground, rescue fails closed.
    let ops2 = MockOps::with_window(
        expected,
        0x901,
        Rect { x: 0, y: 0, width: 1000, height: 700 },
    );
    ops2.set_foreground(0x1234);
    ops2.set_change_foreground_on_rescue(0x5678);
    let err = rescue_window_with_ops(&ops2, expected.hwnd, target)
        .expect_err("rescue activating foreground must fail");
    assert!(matches!(err, RemoteDriverError::FocusFailed { .. }));
    assert_eq!(
        ops2.bounds_calls(),
        1,
        "GetWindowRect readback must ALWAYS happen after a rescue move, even if focus check fails"
    );

    // Invalid target bounds fail before invoking OS move.
    let zero_err = rescue_window_with_ops(
        &ops,
        expected.hwnd,
        Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 100,
        },
    )
    .expect_err("zero-size rescue target must fail");
    assert!(matches!(zero_err, RemoteDriverError::InvalidArguments(_)));
}

#[test]
fn win32_bridge_required_write_domains_include_remote_and_local_desktop() {
    let req = required_write_domains("dev-B");
    assert!(req.requires_local_desktop);
    let domains: Vec<&str> = req.domains.iter().map(|d| d.as_str()).collect();
    assert!(
        domains.contains(&"remote:uu-device:dev-B"),
        "missing remote domain: {domains:?}"
    );
    assert!(
        domains.contains(&"local:desktop"),
        "missing local desktop domain: {domains:?}"
    );
    assert_eq!(domains.len(), 2);

    let engine = UuBindingEngine::new();
    let method_req = engine.required_write_domains("dev-B");
    assert_eq!(method_req, req);
}

// ---------------------------------------------------------------------------
// CLI helper tests (BOM parsing, discovery, executor types)
// ---------------------------------------------------------------------------

#[test]
fn uuyc_cli_helpers_parse_bom_and_discover_explicit_paths() {
    assert_eq!(strip_utf8_bom("\u{feff}hello"), "hello");
    assert_eq!(strip_utf8_bom("hello"), "hello");

    let parsed = parse_uuyc_json_output("\u{feff}INFO boot\n{\"ok\":true}").expect("parse");
    assert_eq!(parsed["ok"], true);
    assert!(parse_uuyc_json_output("   ").is_err());
    assert!(parse_uuyc_json_output("not json at all").is_err());

    let tmp = tempfile::tempdir().expect("tempdir");
    let fake_cli = tmp.path().join("uuyc-cli.exe");
    std::fs::write(&fake_cli, b"fake").expect("write fake cli");

    let found = discover_uuyc_cli(Some(&fake_cli), None);
    assert!(found.available);
    assert_eq!(found.path, Some(fake_cli.clone()));
    assert_eq!(found.source, "settings.cliPath");

    let missing = tmp.path().join("missing.exe");
    let not_found = discover_uuyc_cli(Some(&missing), None);
    assert!(!not_found.available);
    assert_eq!(not_found.path, None);
    assert_eq!(not_found.source, "settings.cliPath_missing");

    // Sibling of explicit executable path is discovered.
    let found_sibling = discover_uuyc_cli(None, Some(&fake_cli));
    // On Windows, exe_dir join uuyc-cli.exe resolves to the same file in tmp.
    #[cfg(windows)]
    {
        assert!(found_sibling.available);
        assert_eq!(found_sibling.source, "executablePath_dir");
        assert_eq!(found_sibling.path, Some(fake_cli.clone()));
    }
    #[cfg(not(windows))]
    {
        let _ = found_sibling;
    }

    // System executor type is usable as a concrete executor.
    let _sys = SystemUuycCliExecutor;

    // Live topology provider is constructible without side effects.
    let _live = LiveUuTopologyProvider;

    // Candidate helper populates state/label/stage/thumbnail fields.
    let win = session_window(inst(0x42, 7, 9, 1), "Label");
    let cand = UuBindingCandidate::from_session(&win, Some(vec![1, 2, 3]));
    assert_eq!(cand.instance, win.instance);
    assert_eq!(cand.stage_hwnd, win.stage_hwnd);
    assert_eq!(cand.label, "Label");
    assert_eq!(cand.state, win.state);
    assert_eq!(cand.thumbnail_png, Some(vec![1, 2, 3]));

    // Keep PathBuf import used on all targets for tempdir path type.
    let _path: PathBuf = fake_cli;
}

#[cfg(windows)]
#[tokio::test]
async fn system_executor_cancels_before_spawn_and_times_out_bounded_process() {
    let exec = SystemUuycCliExecutor;
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    // Pre-cancelled call returns Cancelled BEFORE attempting to spawn the missing binary.
    let err = exec
        .run_uuyc(
            Path::new("definitely-not-a-real-uuyc-cli-binary.exe"),
            &[],
            Duration::from_secs(1),
            cancelled,
        )
        .await
        .expect_err("pre-cancelled must return Cancelled");
    assert!(matches!(err, RemoteDriverError::Cancelled { .. }));

    // Real single child process is killed on timeout; no grandchild is spawned
    // so no orphan process can inherit the test pipes and delay exit.
    let args = vec!["-n".to_owned(), "20".to_owned(), "127.0.0.1".to_owned()];
    let started = std::time::Instant::now();
    let err = exec
        .run_uuyc(
            Path::new("ping.exe"),
            &args,
            Duration::from_millis(120),
            CancellationToken::new(),
        )
        .await
        .expect_err("slow child must time out");
    assert!(
        matches!(err, RemoteDriverError::Timeout { .. }),
        "unexpected error: {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "timeout + kill must be bounded, took {:?}",
        started.elapsed()
    );
}

#[test]
fn uu_ui_process_filter_includes_gameviewer_and_excludes_other_qt_apps_and_services() {
    use cua_devices_remote::uu::topology::is_uu_ui_process_name;

    assert!(is_uu_ui_process_name(
        r"C:\Program Files\NetEase\GameViewer\GameViewer.exe",
        &[]
    ));
    assert!(is_uu_ui_process_name("GameViewer", &[]));
    assert!(is_uu_ui_process_name("gameviewerlauncher.EXE", &[]));
    assert!(is_uu_ui_process_name("CustomClient.exe", &["CustomClient"]));

    // Background daemon/service executables must never enter UI window enumeration.
    assert!(!is_uu_ui_process_name(
        r"C:\Program Files\NetEase\GameViewer\GameViewerService.exe",
        &[]
    ));
    assert!(!is_uu_ui_process_name("GameViewerServer.exe", &[]));
    assert!(!is_uu_ui_process_name(
        "GameViewerService.exe",
        &["GameViewerService"]
    ));

    // Other Qt5 desktop apps that share Qt5*QWindowIcon class names must be excluded.
    assert!(!is_uu_ui_process_name(r"C:\Program Files\Tencent\WeChat\WeChat.exe", &[]));
    assert!(!is_uu_ui_process_name(r"C:\Program Files (x86)\DingDing\DingTalk.exe", &[]));
    assert!(!is_uu_ui_process_name(r"C:\Tools\PixPin\PixPin.exe", &[]));
    assert!(!is_uu_ui_process_name("", &[]));
}

#[tokio::test]
async fn uuyc_cli_parses_live_camel_case_device_list_and_connection_state() {
    use cua_devices_remote::uu::cli::{
        UuycCommandOutput, UuycConnectionState, list_uuyc_devices_with_executor,
        query_status_with_executor,
    };

    struct LiveSchemaExecutor;
    impl UuycCliExecutor for LiveSchemaExecutor {
        fn run_uuyc<'a>(
            &'a self,
            _cli_path: &'a Path,
            args: &'a [String],
            _timeout: Duration,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<UuycCommandOutput, RemoteDriverError>> {
            let subcmd = args.get(1).map(String::as_str).unwrap_or("");
            let stdout = match subcmd {
                "list" => r#"{
                    "success": true,
                    "data": {
                        "items": [
                            {"deviceId": "dev1", "deviceName": "Demo MacBook Air", "platform": "macOS", "isOnline": true, "lastSeen": null},
                            {"deviceId": "dev2", "deviceName": "XXOY", "platform": "Windows", "isOnline": false, "lastSeen": null}
                        ],
                        "total": 2
                    },
                    "error": null
                }"#,
                "status" => r#"{
                    "success": true,
                    "data": {
                        "hasActiveConnections": true,
                        "connections": [
                            {"deviceId": "dev1", "deviceName": "Demo MacBook Air", "platform": "macOS", "connectionState": "connected", "isControlling": true},
                            {"deviceId": "dev2", "deviceName": "XXOY", "platform": "Windows", "connectionState": "disconnected", "isControlling": false}
                        ],
                        "total": 2
                    },
                    "error": null
                }"#,
                _ => "{}",
            };
            Box::pin(async move {
                Ok(UuycCommandOutput {
                    status_code: Some(0),
                    stdout: stdout.to_owned(),
                    stderr: String::new(),
                })
            })
        }
    }

    let exec = LiveSchemaExecutor;
    let devices = list_uuyc_devices_with_executor(
        &exec,
        Path::new("uuyc-cli.exe"),
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("list_uuyc_devices_with_executor");
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0].device_id, "dev1");
    assert_eq!(devices[0].name, "Demo MacBook Air");
    assert!(devices[0].online);
    assert!(devices[0].connected);
    assert_eq!(devices[0].os.as_deref(), Some("macOS"));

    assert_eq!(devices[1].device_id, "dev2");
    assert_eq!(devices[1].name, "XXOY");
    assert!(!devices[1].online);
    assert!(!devices[1].connected);

    let st_conn = query_status_with_executor(
        &exec,
        Path::new("uuyc-cli.exe"),
        "dev1",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("status dev1");
    assert_eq!(st_conn.state(), UuycConnectionState::Connected);

    // Crucial falsifying check: an entry with camelCase `connectionState: "disconnected"`
    // MUST be classified as Disconnected (never falsely defaulting to Connected).
    let st_disc = query_status_with_executor(
        &exec,
        Path::new("uuyc-cli.exe"),
        "dev2",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("status dev2");
    assert_eq!(st_disc.state(), UuycConnectionState::Disconnected);
    assert!(st_disc.listed_explicitly);
    assert!(!st_disc.connected);
}

// ---------------------------------------------------------------------------
// R1 remediation regressions: U1, U2, U3, U4, V3
// ---------------------------------------------------------------------------

#[tokio::test]
async fn u1_stage_or_official_conflict_expires_and_never_inherits_binding() {
    let a_inst = inst(0x410, 7000, 1234, 1);
    let a_stage = a_inst.hwnd + 1;
    let win_a = session_window(a_inst, "Device A");
    let topo_a = topo_with(vec![win_a.clone()]);

    // Stage change only -> expires with stage_changed, never writes new stage.
    let engine = UuBindingEngine::new();
    engine.confirm_bind("dev-A", a_inst, &topo_a).expect("bind A");
    let changed_stage = classify_one(raw_session_window(a_inst, "Device A", 0x778));
    let topo_stage = topo_with(vec![changed_stage]);
    let expired = engine.verify_or_expire_bindings(&topo_stage);
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].reason, "stage_changed");
    assert!(engine.binding("dev-A").is_none(), "must expire instead of inheriting new stage");
    assert_ne!(a_stage, 0x778);

    // Official device conflict only -> expires with official_device_conflict.
    let engine = UuBindingEngine::new();
    engine.confirm_bind("dev-A", a_inst, &topo_a).expect("bind A");
    let mut conflict_raw = raw_session_window(a_inst, "Device A", a_stage);
    conflict_raw.official_device_id = Some("dev-B".to_owned());
    let topo_conflict = topo_with(vec![classify_one(conflict_raw)]);
    let expired = engine.verify_or_expire_bindings(&topo_conflict);
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].reason, "official_device_conflict");
    assert!(engine.binding("dev-A").is_none());

    // Combined R1 U-1: same outer instance, new stage + device metadata B + label B.
    let engine = UuBindingEngine::new();
    engine.confirm_bind("dev-A", a_inst, &topo_a).expect("bind A");
    let mut stolen_raw = raw_session_window(a_inst, "Device B", 0x778);
    stolen_raw.official_device_id = Some("dev-B".to_owned());
    stolen_raw.official_connected = Some(true);
    let topo_stolen = topo_with(vec![classify_one(stolen_raw)]);
    let expired = engine.verify_or_expire_bindings(&topo_stolen);
    assert_eq!(expired.len(), 1, "conflicting reused instance must expire A");
    assert!(
        expired[0].reason == "official_device_conflict" || expired[0].reason == "stage_changed",
        "reason: {}",
        expired[0].reason
    );
    assert!(engine.binding("dev-A").is_none(), "A must not inherit B's stage/label");

    // Reuse path: after expiry, connect_and_bind for A with same outer instance and
    // no authoritative evidence must NOT return Bound or bind stage 778.
    // Here dev-A's status is connected (stale) while official metadata names dev-B,
    // and only window A instance exists -> PendingWindow (never Bound).
    let exec = MockExecutor::new(&["dev-A"]);
    let topo = ScriptedTopology::new(vec![
        topo_stolen.clone(),
        topo_stolen.clone(),
        topo_stolen.clone(),
    ]);
    let outcome = engine
        .connect_and_bind(
            &exec,
            Path::new("uuyc-cli.exe"),
            "dev-A",
            &topo,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect_and_bind");
    assert!(
        matches!(
            outcome,
            UuConnectOutcome::Candidate { .. } | UuConnectOutcome::PendingWindow { .. }
        ),
        "insufficient evidence must return Candidate/PendingWindow, got {outcome:?}"
    );
    assert!(engine.binding("dev-A").is_none());
    assert!(
        engine.binding("dev-B").is_none(),
        "never auto-bind dev-A's conflicting window to dev-B without connecting dev-B"
    );
    // Explicit re-attribution to the officially reported device B is allowed.
    let bound_b = engine
        .confirm_bind("dev-B", a_inst, &topo_stolen)
        .expect("official metadata names dev-B, explicit bind allowed");
    assert_eq!(bound_b.device_id, "dev-B");
    assert_eq!(bound_b.stage_hwnd, 0x778);
    assert_eq!(bound_b.label, "Device B");

    // Official inactive flag expires binding instead of reusing it.
    let engine = UuBindingEngine::new();
    engine.confirm_bind("dev-A", a_inst, &topo_a).expect("bind A");
    let mut inactive_raw = raw_session_window(a_inst, "Device A", a_stage);
    inactive_raw.official_device_id = Some("dev-A".to_owned());
    inactive_raw.official_connected = Some(false);
    let topo_inactive = topo_with(vec![classify_one(inactive_raw)]);
    let expired = engine.verify_or_expire_bindings(&topo_inactive);
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].reason, "official_device_inactive");
    assert!(engine.binding("dev-A").is_none());

    // extract_connect_official_hwnd must reject conflicting device_id / error structures.
    assert_eq!(
        extract_connect_official_hwnd(
            &json!({"ok": true, "device_id": "dev-B", "window_hwnd": 123}),
            "dev-B"
        ),
        Some(123)
    );
    assert_eq!(
        extract_connect_official_hwnd(
            &json!({"ok": true, "device_id": "dev-A", "window_hwnd": 123}),
            "dev-B"
        ),
        None
    );
    assert_eq!(
        extract_connect_official_hwnd(&json!({"window_hwnd": 123}), "dev-B"),
        Some(123)
    );
    assert_eq!(
        extract_connect_official_hwnd(
            &json!({"data": {"device_id": "dev-X", "window_hwnd": 123}}),
            "dev-B"
        ),
        None
    );
    assert_eq!(
        extract_connect_official_hwnd(
            &json!({"ok": false, "error": "busy", "window_hwnd": 123}),
            "dev-B"
        ),
        None
    );

    // Candidate thumbnail hook populates thumbnail_png on real candidate outcome.
    let engine_hook = UuBindingEngine::new().with_thumbnail_hook(|session| {
        Some(format!("thumb:{:#x}", session.hwnd).into_bytes())
    });
    let new_inst = inst(0x411, 7000, 1234, 2);
    let win_new = session_window(new_inst, "New Window");
    let exec = MockExecutor::new(&[]);
    let topo = ScriptedTopology::new(vec![
        UuTopologySnapshot::default(),
        UuTopologySnapshot::default(),
        topo_with(vec![win_new]),
    ]);
    let outcome = engine_hook
        .connect_and_bind(
            &exec,
            Path::new("uuyc-cli.exe"),
            "dev-B",
            &topo,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("candidate with thumbnail");
    match outcome {
        UuConnectOutcome::Candidate { candidates, .. } => {
            assert_eq!(candidates.len(), 1);
            assert_eq!(
                candidates[0].thumbnail_png.as_deref(),
                Some(format!("thumb:{:#x}", new_inst.hwnd).as_bytes())
            );
        }
        other => panic!("expected Candidate, got {other:?}"),
    }
}

#[tokio::test]
async fn r2_u1_reuse_requires_live_cli_confirmation_and_invalidates_a_when_b_claims_hwnd() {
    let a_inst = inst(0x777, 9000, 4321, 1);
    let win_a = session_window(a_inst, "Device A");
    assert_eq!(
        win_a.official_device_id, None,
        "real Win32 topology windows carry no official_device_id"
    );
    let topo_a = topo_with(vec![win_a]);
    let cli = Path::new("uuyc-cli.exe");

    // Scenario 1: CLI explicitly reports dev-A disconnected and dev-B connected
    // while dev-B claims dev-A's previously bound hwnd.
    let engine = UuBindingEngine::new();
    engine
        .confirm_bind("dev-A", a_inst, &topo_a)
        .expect("bind A");
    let exec = MockExecutor::new(&["dev-B"]);
    exec.state
        .lock()
        .expect("lock")
        .status_window_hwnds
        .insert("dev-B".to_owned(), a_inst.hwnd);

    // Independently verify the exact status readback that triggers invalidation.
    let pre_status = query_status_with_executor(
        &exec,
        cli,
        "dev-A",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("status snapshot");
    assert!(
        pre_status.is_explicitly_disconnected(),
        "status: {pre_status:?}"
    );
    assert_eq!(pre_status.connected_device_ids, vec!["dev-B".to_owned()]);
    assert_eq!(
        pre_status.connected_window_hwnds.get("dev-B"),
        Some(&a_inst.hwnd)
    );
    exec.clear_calls();

    // Exact raw camelCase `windowHwnd` connection row shape from R2.
    let exec_raw = MockExecutor::new(&[]);
    exec_raw.state.lock().expect("lock").status_raw = Some(
        json!({
            "success": true,
            "data": {
                "connections": [{
                    "deviceId": "dev-B",
                    "windowHwnd": a_inst.hwnd,
                    "connectionState": "connected"
                }]
            }
        })
        .to_string(),
    );
    let raw_status = query_status_with_executor(
        &exec_raw,
        cli,
        "dev-A",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("raw camelCase status snapshot");
    assert!(
        raw_status.is_explicitly_disconnected(),
        "raw_status: {raw_status:?}"
    );
    assert_eq!(
        raw_status.connected_window_hwnds.get("dev-B"),
        Some(&a_inst.hwnd)
    );

    // Topology snapshots: initial -> before connect -> after connect; old A
    // window remains open throughout.
    let topology = ScriptedTopology::new(vec![topo_a.clone(), topo_a.clone(), topo_a.clone()]);
    let outcome = engine
        .connect_and_bind(
            &exec,
            cli,
            "dev-A",
            &topology,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect_and_bind A");
    assert!(
        !matches!(
            outcome,
            UuConnectOutcome::Bound {
                reused_existing: true,
                ..
            }
        ),
        "must never return reused_existing=true for stale A: {outcome:?}"
    );
    assert!(
        matches!(outcome, UuConnectOutcome::PendingWindow { .. }),
        "expected PendingWindow without official association, got {outcome:?}"
    );
    assert!(
        engine.binding("dev-A").is_none(),
        "stale/conflicting A binding must be invalidated, never reused"
    );
    let calls = exec.calls();
    assert!(
        calls.iter().any(|call| {
            call == &vec![
                "device".to_owned(),
                "connect".to_owned(),
                "dev-A".to_owned(),
                "--json".to_owned()
            ]
        }),
        "normal connect flow must run after invalidation: {calls:?}"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.get(1).map(String::as_str) == Some("status"))
            .count(),
        2,
        "status checked at reuse boundary + after connect (no polling): {calls:?}"
    );

    // Scenario 2: CLI reports dev-A connected but dev-B claims A's bound hwnd ->
    // official hwnd conflict must still invalidate the old binding.
    let engine_conflict = UuBindingEngine::new();
    engine_conflict
        .confirm_bind("dev-A", a_inst, &topo_a)
        .expect("bind A");
    let exec_conflict = MockExecutor::new(&["dev-A", "dev-B"]);
    exec_conflict
        .state
        .lock()
        .expect("lock")
        .status_window_hwnds
        .insert("dev-B".to_owned(), a_inst.hwnd);
    let topology_conflict =
        ScriptedTopology::new(vec![topo_a.clone(), topo_a.clone(), topo_a.clone()]);
    let outcome_conflict = engine_conflict
        .connect_and_bind(
            &exec_conflict,
            cli,
            "dev-A",
            &topology_conflict,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect_and_bind conflicting hwnd claim");
    assert!(
        !matches!(
            outcome_conflict,
            UuConnectOutcome::Bound {
                reused_existing: true,
                ..
            }
        ),
        "conflict must never reuse old binding: {outcome_conflict:?}"
    );
    assert!(
        engine_conflict.binding("dev-A").is_none(),
        "conflicting binding must be invalidated"
    );
}

#[test]
fn u2_held_input_tracker_precise_release_only_owned_inputs() {
    let expected = inst(0x520, 8000, 999, 1);
    let stage = 0x521;
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 1000,
        height: 700,
    };

    // (a) Empty held set + focus loss -> 0 UP events emitted to receiver.
    let ops = MockOps::with_window(expected, stage, bounds);
    ops.set_foreground(0xBEEF);
    let err = verify_batch_step_focus(&ops, &expected, stage).expect_err("focus lost");
    assert!(matches!(err, RemoteDriverError::FocusFailed { .. }));
    assert!(
        ops.delivered_events().is_empty(),
        "empty held set must emit 0 UP events: {:?}",
        ops.delivered_events()
    );
    assert!(ops.held_snapshot().is_empty());

    // Direct tracker sanity: only recorded inputs are released in LIFO order.
    let mut tracker = HeldInputTracker::new();
    tracker.apply_event(&UuInputEvent::KeyDown { vk: 0x11 });
    tracker.apply_event(&UuInputEvent::KeyDown { vk: 0x10 });
    assert_eq!(
        tracker.release_order(),
        vec![
            HeldInput::VirtualKey { vk: 0x10 },
            HeldInput::VirtualKey { vk: 0x11 }
        ]
    );

    // (b) Only modifiers Ctrl+Shift held + focus loss -> only those keys released
    // in LIFO order, 0 mouse UP.
    let ops = MockOps::with_window(expected, stage, bounds);
    ops.set_change_foreground_after_events(2, 0xBEEF);
    let err = execute_input_batch(
        &ops,
        &expected,
        stage,
        InputMode::Foreground,
        None,
        &[
            UuInputStep::KeyDown { vk: 0x11 }, // Ctrl
            UuInputStep::KeyDown { vk: 0x10 }, // Shift
            UuInputStep::KeyDown { vk: 0x41 }, // A (never sent after focus loss)
        ],
        None,
    )
    .expect_err("focus loss mid-batch");
    assert!(matches!(err, RemoteDriverError::FocusFailed { .. }));
    assert_eq!(
        ops.delivered_events(),
        vec![
            UuInputEvent::KeyDown { vk: 0x11 },
            UuInputEvent::KeyDown { vk: 0x10 },
            UuInputEvent::KeyUp { vk: 0x10 },
            UuInputEvent::KeyUp { vk: 0x11 },
        ]
    );
    assert!(ops.held_snapshot().is_empty());

    // (c) Only Left mouse button held + focus loss -> only Left UP, 0
    // Right/Middle/keyboard UP.
    let ops = MockOps::with_window(expected, stage, bounds);
    ops.set_change_foreground_after_events(1, 0xBEEF);
    let err = execute_input_batch(
        &ops,
        &expected,
        stage,
        InputMode::Foreground,
        None,
        &[
            UuInputStep::MouseDown {
                button: MouseButton::Left,
            },
            UuInputStep::MouseDown {
                button: MouseButton::Right,
            },
        ],
        None,
    )
    .expect_err("focus loss");
    assert!(matches!(err, RemoteDriverError::FocusFailed { .. }));
    assert_eq!(
        ops.delivered_events(),
        vec![
            UuInputEvent::MouseDown {
                button: MouseButton::Left
            },
            UuInputEvent::MouseUp {
                button: MouseButton::Left
            },
        ]
    );
    assert!(ops.held_snapshot().is_empty());

    // UIPI rejection mid-batch releases only own held input.
    let ops = MockOps::with_window(expected, stage, bounds);
    ops.set_block_uipi_after_events(1, expected.hwnd);
    let err = execute_input_batch(
        &ops,
        &expected,
        stage,
        InputMode::Foreground,
        None,
        &[
            UuInputStep::KeyDown { vk: 0x11 },
            UuInputStep::KeyDown { vk: 0x10 },
        ],
        None,
    )
    .expect_err("UIPI mid-batch");
    assert!(matches!(err, RemoteDriverError::UipiBlocked { .. }));
    assert_eq!(
        ops.delivered_events(),
        vec![
            UuInputEvent::KeyDown { vk: 0x11 },
            UuInputEvent::KeyUp { vk: 0x11 },
        ]
    );

    // Cancellation/revocation mid-batch releases only own held inputs LIFO.
    let token = CancellationToken::new();
    let ops = MockOps::with_window(expected, stage, bounds);
    ops.set_cancel_after_events(2, token.clone());
    let err = execute_input_batch(
        &ops,
        &expected,
        stage,
        InputMode::Foreground,
        None,
        &[
            UuInputStep::KeyDown { vk: 0x11 },
            UuInputStep::KeyDown { vk: 0x10 },
            UuInputStep::KeyDown { vk: 0x41 },
        ],
        Some(&token),
    )
    .expect_err("revoked mid-batch");
    assert!(matches!(err, RemoteDriverError::Cancelled { .. }));
    assert_eq!(
        ops.delivered_events(),
        vec![
            UuInputEvent::KeyDown { vk: 0x11 },
            UuInputEvent::KeyDown { vk: 0x10 },
            UuInputEvent::KeyUp { vk: 0x10 },
            UuInputEvent::KeyUp { vk: 0x11 },
        ]
    );
    assert!(ops.held_snapshot().is_empty());

    // Normal completion releases remaining own held inputs LIFO.
    let ops = MockOps::with_window(expected, stage, bounds);
    execute_input_batch(
        &ops,
        &expected,
        stage,
        InputMode::Foreground,
        None,
        &[
            UuInputStep::KeyDown { vk: 0x11 },
            UuInputStep::KeyDown { vk: 0x10 },
        ],
        None,
    )
    .expect("batch completes");
    assert_eq!(
        ops.delivered_events(),
        vec![
            UuInputEvent::KeyDown { vk: 0x11 },
            UuInputEvent::KeyDown { vk: 0x10 },
            UuInputEvent::KeyUp { vk: 0x10 },
            UuInputEvent::KeyUp { vk: 0x11 },
        ]
    );
    assert!(ops.held_snapshot().is_empty());

    // Frame math / stage coordinate mapping -> click screen coords.
    let letterbox = make_rgba(100, 100, |_x, y| {
        if !(20..80).contains(&y) {
            [0, 0, 0]
        } else {
            [200, 100, 50]
        }
    });
    let opts = BlackBarOptions::default();
    let mut frame = validate_captured_frame(CaptureSource::Window, 100, 100, &letterbox, &opts)
        .expect("frame");
    frame.geometry = Some(FrameGeometry {
        left: 100,
        top: 200,
        width: 100,
        height: 100,
    });
    let mapper = StageCoordinateMapper::from_captured_frame(&frame, CoordinateMode::Normalized1000)
        .expect("mapper");
    let ops = MockOps::with_window(expected, stage, bounds);
    execute_input_batch(
        &ops,
        &expected,
        stage,
        InputMode::Foreground,
        Some(&mapper),
        &[UuInputStep::Click {
            x: 500,
            y: 500,
            button: MouseButton::Left,
        }],
        None,
    )
    .expect("mapped click");
    assert_eq!(
        ops.delivered_events(),
        vec![
            UuInputEvent::MouseMove { x: 150, y: 250 },
            UuInputEvent::MouseDown {
                button: MouseButton::Left
            },
            UuInputEvent::MouseUp {
                button: MouseButton::Left
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// R2 U2: same-source `DesktopBackend` (`deskdive::desktop::FakeDesktop`) input
// dispatch through `SystemUuWindowOps`, no hand-rolled injection stack.
// ---------------------------------------------------------------------------

/// Test adapter combining the existing mock Win32 window state (foreground,
/// stage, UIPI) with the real production [`SystemUuWindowOps`] input path
/// backed by `deskdive::desktop::FakeDesktop` — no GUI windows are created.
struct DesktopBackedOps {
    window: MockOps,
    input: SystemUuWindowOps,
    focus_loss_after: Option<(usize, isize)>,
    sent_count: Mutex<usize>,
}

impl DesktopBackedOps {
    fn new(
        expected: WindowInstanceId,
        stage_hwnd: isize,
        readback: Rect,
        desktop: std::sync::Arc<dyn deskdive::desktop::DesktopBackend>,
        focus_loss_after: Option<(usize, isize)>,
    ) -> Self {
        Self {
            window: MockOps::with_window(expected, stage_hwnd, readback),
            input: SystemUuWindowOps::with_desktop_backend(desktop),
            focus_loss_after,
            sent_count: Mutex::new(0),
        }
    }
}

impl UuWindowOps for DesktopBackedOps {
    fn window_instance(&self, hwnd: isize) -> Option<WindowInstanceId> {
        self.window.window_instance(hwnd)
    }
    fn foreground_hwnd(&self) -> isize {
        self.window.foreground_hwnd()
    }
    fn is_window(&self, hwnd: isize) -> bool {
        self.window.is_window(hwnd)
    }
    fn check_uipi(&self, hwnd: isize) -> Result<(), RemoteDriverError> {
        self.window.check_uipi(hwnd)
    }
    fn apply_rescue_move(&self, spec: &RescueWindowSpec) -> Result<(), RemoteDriverError> {
        self.window.apply_rescue_move(spec)
    }
    fn window_bounds(&self, hwnd: isize) -> Result<Rect, RemoteDriverError> {
        self.window.window_bounds(hwnd)
    }
    fn send_input(&self, event: UuInputEvent) -> Result<(), RemoteDriverError> {
        self.input.send_input(event)?;
        let mut count = self.sent_count.lock().expect("lock");
        *count += 1;
        if let Some((after, hwnd)) = self.focus_loss_after
            && *count == after
        {
            self.window.state.lock().expect("lock").foreground = hwnd;
        }
        Ok(())
    }
    fn held_inputs(&self) -> Vec<HeldInput> {
        self.input.held_inputs()
    }
    fn release_held_inputs(&self) -> Result<Vec<HeldInput>, RemoteDriverError> {
        self.input.release_held_inputs()
    }
}

#[test]
fn r2_u2_vk_mapping_matches_desktop_backend_keys() {
    assert_eq!(win32_vk_to_desktop_key(0x11).expect("ctrl"), "Ctrl");
    assert_eq!(win32_vk_to_desktop_key(0xA2).expect("lctrl"), "Ctrl");
    assert_eq!(win32_vk_to_desktop_key(0xA3).expect("rctrl"), "RCtrl");
    assert_eq!(win32_vk_to_desktop_key(0x10).expect("shift"), "Shift");
    assert_eq!(win32_vk_to_desktop_key(0x0D).expect("enter"), "Enter");
    assert_eq!(win32_vk_to_desktop_key(0x1B).expect("escape"), "Escape");
    assert_eq!(win32_vk_to_desktop_key(0x41).expect("A"), "A");
    assert_eq!(win32_vk_to_desktop_key(0x35).expect("5"), "5");
    assert_eq!(win32_vk_to_desktop_key(0x7B).expect("F12"), "F12");
    assert_eq!(win32_vk_to_desktop_key(0x87).expect("F24"), "F24");
    assert_eq!(win32_vk_to_desktop_key(0xBD).expect("minus"), "-");
    // Keys with no same-source desktop key name mapping fail closed rather
    // than injecting a different character.
    assert!(matches!(
        win32_vk_to_desktop_key(0x2C), // VK_SNAPSHOT
        Err(RemoteDriverError::Unsupported(_))
    ));
}

#[test]
fn r2_u2_win32_bridge_contains_no_handrolled_input_injection() {
    let source = include_str!("../src/uu/win32_bridge.rs");
    let forbidden_send_input = ["Send", "Input"].concat();
    let forbidden_set_cursor = ["SetCursor", "Pos"].concat();
    assert!(
        !source.contains(&forbidden_send_input),
        "win32_bridge.rs must delegate input to deskdive DesktopBackend, not hand-rolled {forbidden_send_input}"
    );
    assert!(
        !source.contains(&forbidden_set_cursor),
        "win32_bridge.rs must delegate cursor movement to deskdive DesktopBackend, not {forbidden_set_cursor}"
    );
}

#[tokio::test]
async fn r2_u2_system_ops_dispatches_through_fake_desktop_and_releases_only_owned_lifo() {
    let expected = inst(0x700, 9000, 123, 1);
    let stage = 0x701;
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 1000,
        height: 700,
    };
    let fake = std::sync::Arc::new(FakeDesktop::new());
    let ops = DesktopBackedOps::new(
        expected,
        stage,
        bounds,
        fake.clone(),
        Some((5, 0xBEEF)),
    );

    // Frame geometry 1280x720 matches FakeDesktop's virtual desktop.
    let frame_geometry = FrameGeometry {
        left: 0,
        top: 0,
        width: 1280,
        height: 720,
    };
    let mapper = StageCoordinateMapper::new(
        frame_geometry,
        Rect {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        },
        CoordinateMode::Normalized1000,
    );
    let (screen_x, screen_y) = mapper.to_screen(500, 500).expect("mapped move");
    assert_eq!((screen_x, screen_y), (640, 360));
    let expected_point = NormPoint::from_pixel(
        Rect {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        },
        screen_x,
        screen_y,
    )
    .expect("norm point");

    let err = execute_input_batch(
        &ops,
        &expected,
        stage,
        InputMode::Foreground,
        Some(&mapper),
        &[
            UuInputStep::Move { x: 500, y: 500 },
            UuInputStep::MouseDown {
                button: MouseButton::Left,
            },
            UuInputStep::MouseDown {
                button: MouseButton::Right,
            },
            UuInputStep::KeyDown { vk: 0x11 }, // Ctrl
            UuInputStep::KeyDown { vk: 0x10 }, // Shift
            UuInputStep::KeyDown { vk: 0x41 }, // A (never sent after focus loss)
        ],
        None,
    )
    .expect_err("focus loss after 5th event");
    assert!(matches!(err, RemoteDriverError::FocusFailed { .. }));

    let expected_primitives = vec![
        Primitive::Move {
            point: expected_point,
        },
        Primitive::Press {
            button: MouseButton::Left,
        },
        Primitive::Press {
            button: MouseButton::Right,
        },
        Primitive::KeyDown {
            key: "Ctrl".to_owned(),
        },
        Primitive::KeyDown {
            key: "Shift".to_owned(),
        },
        Primitive::KeyUp {
            key: "Shift".to_owned(),
        },
        Primitive::KeyUp {
            key: "Ctrl".to_owned(),
        },
        Primitive::Release {
            button: MouseButton::Right,
        },
        Primitive::Release {
            button: MouseButton::Left,
        },
    ];
    assert_eq!(
        fake.recorded(),
        expected_primitives,
        "FakeDesktop must receive exact same-source Primitive sequence with own LIFO release"
    );
    assert!(
        fake.held_buttons().is_empty(),
        "FakeDesktop must have no lingering held buttons: {:?}",
        fake.held_buttons()
    );
    assert!(
        fake.held_keys().is_empty(),
        "FakeDesktop must have no lingering held keys: {:?}",
        fake.held_keys()
    );
    assert!(
        ops.held_inputs().is_empty(),
        "SystemUuWindowOps own held tracker must be empty after precise release"
    );
}

#[tokio::test]
async fn u3_status_error_unknown_states_redaction_and_post_disconnect_sampling() {
    let cli = Path::new("uuyc-cli.exe");
    let cases = [
        (r#"{"ok":false,"error":"busy"}"#, true),
        (r#"{"success":false,"data":{}}"#, true),
        (r#"{"success":true}"#, true),
        (r#"{"success":true,"data":{}}"#, true),
        (
            r#"{"success":true,"data":{"devices":[{"deviceId":"dev-B"}]}}"#,
            true,
        ),
        (
            r#"{"success":true,"data":{"items":[{"deviceId":"dev-B","status":"weird"}]}}"#,
            true,
        ),
        (r#"{"success":true,"data":{"connections":[]}}"#, false),
    ];
    for (raw, expect_unavailable) in cases {
        let exec = MockExecutor::new(&[]);
        exec.state.lock().expect("lock").status_raw = Some(raw.to_owned());
        let snap = query_status_with_executor(
            &exec,
            cli,
            "dev-B",
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("snapshot");
        assert_eq!(
            snap.is_status_unavailable(),
            expect_unavailable,
            "raw={raw} snap={snap:?}"
        );
        assert!(!snap.connected, "raw={raw}");
        if expect_unavailable {
            assert!(
                !snap.is_explicitly_disconnected(),
                "unavailable must not be explicit disconnected: {raw}"
            );
        } else {
            assert!(
                snap.is_explicitly_disconnected(),
                "empty connections list is explicit disconnected"
            );
        }
    }

    // Explicit list semantics: `connections` entry with no per-item state means connected.
    let exec = MockExecutor::new(&[]);
    exec.state.lock().expect("lock").status_raw =
        Some(r#"{"success":true,"data":{"connections":[{"deviceId":"dev-B"}]}}"#.to_owned());
    let snap = query_status_with_executor(
        &exec,
        cli,
        "dev-B",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("snapshot");
    assert!(!snap.is_status_unavailable());
    assert!(snap.is_connected(), "explicit connections list semantics");

    // Redaction of secrets in status error before storing in serializable snapshot.
    let exec = MockExecutor::new(&[]);
    // Local CLI diagnostics pass through verbatim when no explicit runtime secret is supplied.
    exec.state.lock().expect("lock").status_raw =
        Some(r#"{"ok":false,"error":"busy status_code=429 detail=queue_full"}"#.to_owned());
    let snap = query_status_with_executor(
        &exec,
        cli,
        "dev-B",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("snapshot");
    assert!(snap.is_status_unavailable());
    let err_text = snap.error.as_deref().unwrap_or("");
    assert!(
        err_text.contains("status_code=429") && err_text.contains("queue_full"),
        "local CLI diagnostic should be preserved verbatim: {err_text}"
    );

    // Failed CLI stderr surfaces verbatim in ExecutionFailed for direct local troubleshooting.
    struct VerboseStderrExec;
    impl UuycCliExecutor for VerboseStderrExec {
        fn run_uuyc<'a>(
            &'a self,
            _cli_path: &'a Path,
            _args: &'a [String],
            _timeout: Duration,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<UuycCommandOutput, RemoteDriverError>> {
            Box::pin(async move {
                Ok(UuycCommandOutput {
                    status_code: Some(1),
                    stdout: String::new(),
                    stderr: "fatal: peer refused connection (errno=111)".to_owned(),
                })
            })
        }
    }
    let connect_err = connect_device_with_executor(
        &VerboseStderrExec,
        cli,
        "dev-B",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect_err("non-zero exit");
    let msg = connect_err.to_string();
    assert!(
        msg.contains("peer refused connection (errno=111)"),
        "expected verbatim CLI stderr in error: {msg}"
    );

    // Error status structure after disconnect -> target_gone=false (no fake disconnected).
    let engine = UuBindingEngine::new();
    let a_inst = inst(0x610, 1000, 555, 1);
    let b_inst = inst(0x611, 1000, 555, 2);
    let topo = topo_with(vec![session_window(a_inst, "A"), session_window(b_inst, "B")]);
    engine.confirm_bind("dev-B", b_inst, &topo).expect("bind B");
    let exec = MockExecutor::new(&["dev-A", "dev-B"]);
    exec.state.lock().expect("lock").status_raw =
        Some(r#"{"ok":false,"error":"busy"}"#.to_owned());
    let report = engine
        .disconnect_device_safe(
            &exec,
            cli,
            "dev-B",
            None::<&UuTopologySnapshot>,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect");
    assert!(!report.target_gone, "unavailable status must not report targetGone");
    assert!(report.status_snapshot.is_status_unavailable());
    assert!(
        report.warnings.iter().any(|w| w.contains("status_unavailable")),
        "warnings: {:?}",
        report.warnings
    );
    assert!(!report.residual_windows_observed);
    assert_eq!(report.lingering_windows, None);

    // Post-disconnect topology sampled strictly AFTER disconnect command executes.
    let engine = UuBindingEngine::new();
    engine.confirm_bind("dev-B", b_inst, &topo).expect("bind B");
    let log: std::sync::Arc<Mutex<Vec<&'static str>>> =
        std::sync::Arc::new(Mutex::new(Vec::new()));
    struct LogExec {
        inner: MockExecutor,
        log: std::sync::Arc<Mutex<Vec<&'static str>>>,
    }
    impl UuycCliExecutor for LogExec {
        fn run_uuyc<'a>(
            &'a self,
            cli_path: &'a Path,
            args: &'a [String],
            timeout: Duration,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<UuycCommandOutput, RemoteDriverError>> {
            if args.get(1).map(String::as_str) == Some("disconnect") {
                self.log.lock().expect("lock").push("disconnect");
            } else if args.get(1).map(String::as_str) == Some("status") {
                self.log.lock().expect("lock").push("status");
            }
            self.inner.run_uuyc(cli_path, args, timeout, cancel)
        }
    }
    let log_exec = LogExec {
        inner: MockExecutor::new(&["dev-A"]),
        log: log.clone(),
    };
    let topo_for_provider = topo.clone();
    let log_for_provider = log.clone();
    let provider = move || -> Result<UuTopologySnapshot, RemoteDriverError> {
        log_for_provider.lock().expect("lock").push("snapshot_after");
        Ok(topo_for_provider.clone())
    };
    let report = engine
        .disconnect_device_safe(
            &log_exec,
            cli,
            "dev-B",
            Some(&provider),
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect");
    let events = log.lock().expect("lock").clone();
    let disc_pos = events
        .iter()
        .position(|e| *e == "disconnect")
        .expect("disconnect logged");
    let snap_pos = events
        .iter()
        .position(|e| *e == "snapshot_after")
        .expect("snapshot logged");
    assert!(
        disc_pos < snap_pos,
        "topology snapshot must be sampled AFTER disconnect: {events:?}"
    );
    assert!(report.residual_windows_observed);
    assert_eq!(report.lingering_windows, Some(vec![b_inst]));

    // Snapshot failure after disconnect -> unobserved/unknown (never fake 0).
    let failing_provider = || -> Result<UuTopologySnapshot, RemoteDriverError> {
        Err(RemoteDriverError::ExecutionFailed(
            "simulated snapshot failure".to_owned(),
        ))
    };
    let engine2 = UuBindingEngine::new();
    engine2.confirm_bind("dev-B", b_inst, &topo).expect("bind B");
    let log_exec2 = LogExec {
        inner: MockExecutor::new(&["dev-A"]),
        log: std::sync::Arc::new(Mutex::new(Vec::new())),
    };
    let report = engine2
        .disconnect_device_safe(
            &log_exec2,
            cli,
            "dev-B",
            Some(&failing_provider),
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect");
    assert!(!report.residual_windows_observed);
    assert_eq!(report.lingering_windows, None);
    assert!(
        report.warnings.iter().any(|w| w.contains("unobserved")),
        "warnings: {:?}",
        report.warnings
    );
}

#[tokio::test]
async fn r2_u3_unattributable_active_connection_is_status_unavailable_not_disconnected() {
    let cli = Path::new("uuyc-cli.exe");

    // Direct status query with an active connection row missing deviceId ->
    // status_unavailable (never silently empty / disconnected).
    let exec_active = MockExecutor::new(&[]);
    exec_active.state.lock().expect("lock").status_raw = Some(
        r#"{"success":true,"data":{"connections":[{"connectionState":"connected"}]}}"#.to_owned(),
    );
    let snap = query_status_with_executor(
        &exec_active,
        cli,
        "dev-A",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("snapshot");
    assert!(snap.is_status_unavailable(), "snap: {snap:?}");
    assert!(!snap.is_connected());
    assert!(!snap.is_explicitly_disconnected());
    assert!(
        snap.error
            .as_deref()
            .unwrap_or("")
            .contains("without an attributable device_id"),
        "redacted reason expected: {:?}",
        snap.error
    );

    // Non-object rows, unknown-state rows, and default-active rows lacking a
    // deviceId are all unattributable active connections -> status_unavailable.
    for raw in [
        r#"{"success":true,"data":{"connections":["dev-A"]}}"#,
        r#"{"success":true,"data":{"connections":[{"status":"weird"}]}}"#,
        r#"{"success":true,"data":{"connections":[{}]}}"#,
    ] {
        let exec = MockExecutor::new(&[]);
        exec.state.lock().expect("lock").status_raw = Some(raw.to_owned());
        let snap = query_status_with_executor(
            &exec,
            cli,
            "dev-A",
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("snapshot");
        assert!(snap.is_status_unavailable(), "raw={raw} snap={snap:?}");
        assert!(!snap.is_explicitly_disconnected(), "raw={raw}");
    }

    // A disconnected row without deviceId is harmless; status stays available
    // and explicitly disconnected.
    let exec_disc = MockExecutor::new(&[]);
    exec_disc.state.lock().expect("lock").status_raw = Some(
        r#"{"success":true,"data":{"connections":[{"connectionState":"disconnected"}]}}"#.to_owned(),
    );
    let snap_disc = query_status_with_executor(
        &exec_disc,
        cli,
        "dev-A",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("snapshot");
    assert!(!snap_disc.is_status_unavailable());
    assert!(snap_disc.is_explicitly_disconnected());

    // disconnect_device_safe with missing-deviceId active row -> target_gone
    // false and status_unavailable true (never declares target gone from an
    // unattributable active list).
    let engine = UuBindingEngine::new();
    let a_inst = inst(0x780, 1000, 555, 1);
    let topo = topo_with(vec![session_window(a_inst, "A")]);
    engine
        .confirm_bind("dev-A", a_inst, &topo)
        .expect("bind A");
    let exec_unattributable = MockExecutor::new(&["dev-A"]);
    exec_unattributable.state.lock().expect("lock").status_raw = Some(
        r#"{"success":true,"data":{"connections":[{"connectionState":"connected"}]}}"#.to_owned(),
    );
    let report = engine
        .disconnect_device_safe(
            &exec_unattributable,
            cli,
            "dev-A",
            None::<&UuTopologySnapshot>,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect");
    assert!(
        !report.target_gone,
        "unattributable active row must not report targetGone"
    );
    assert!(report.status_snapshot.is_status_unavailable());
    assert!(!report.status_snapshot.is_explicitly_disconnected());

    // Symmetric control: explicit empty connections[] -> target_gone true,
    // status_unavailable false.
    let engine_empty = UuBindingEngine::new();
    engine_empty
        .confirm_bind("dev-A", a_inst, &topo)
        .expect("bind A");
    let exec_empty = MockExecutor::new(&["dev-A"]);
    exec_empty.state.lock().expect("lock").status_raw =
        Some(r#"{"success":true,"data":{"connections":[]}}"#.to_owned());
    let report_empty = engine_empty
        .disconnect_device_safe(
            &exec_empty,
            cli,
            "dev-A",
            None::<&UuTopologySnapshot>,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect");
    assert!(
        report_empty.target_gone,
        "empty connections list is explicit disconnected"
    );
    assert!(!report_empty.status_snapshot.is_status_unavailable());
    assert!(report_empty.status_snapshot.is_explicitly_disconnected());
}

#[test]
fn u4_stage_crop_geometry_and_non_activating_rescue() {
    let (w, h) = (400u32, 300u32);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            rgba.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 7, 255]);
        }
    }
    let geometry = FrameGeometry {
        left: 100,
        top: 100,
        width: 400,
        height: 300,
    };
    let stage_rect = Rect {
        x: 150,
        y: 120,
        width: 200,
        height: 100,
    };
    let (cropped, cw, ch, new_geom) =
        crop_frame_to_stage(&rgba, w, h, geometry, stage_rect).expect("crop");
    assert_eq!((cw, ch), (200, 100));
    assert_eq!(
        new_geom,
        FrameGeometry {
            left: 150,
            top: 120,
            width: 200,
            height: 100
        }
    );
    assert_eq!(
        &cropped[0..4],
        &[50, 20, 7, 255],
        "crop must start at stage-local (50,20)"
    );
    let last_px = ((99 * 200 + 199) * 4) as usize;
    assert_eq!(&cropped[last_px..last_px + 4], &[249, 119, 7, 255]);

    // Partial overlap uses exact intersection.
    let (_, cw, ch, new_geom) = crop_frame_to_stage(
        &rgba,
        w,
        h,
        geometry,
        Rect {
            x: 450,
            y: 350,
            width: 100,
            height: 100,
        },
    )
    .expect("partial crop");
    assert_eq!((cw, ch), (50, 50));
    assert_eq!(
        new_geom,
        FrameGeometry {
            left: 450,
            top: 350,
            width: 50,
            height: 50
        }
    );

    // No intersection (stale/moved stage) MUST error and require re-observation.
    let err = crop_frame_to_stage(
        &rgba,
        w,
        h,
        geometry,
        Rect {
            x: 600,
            y: 600,
            width: 100,
            height: 100,
        },
    )
    .expect_err("no intersection must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("re-observe"),
        "error must demand re-observation: {msg}"
    );
    assert!(
        msg.contains("no intersection"),
        "error should identify no intersection: {msg}"
    );

    // Empty stage / pixel-geometry mismatch fail closed.
    assert!(
        crop_frame_to_stage(
            &rgba,
            w,
            h,
            geometry,
            Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 10
            }
        )
        .is_err()
    );
    assert!(
        crop_frame_to_stage(
            &rgba,
            10,
            10,
            geometry,
            Rect {
                x: 100,
                y: 100,
                width: 10,
                height: 10
            }
        )
        .is_err()
    );

    // Rescue action uses non-activating SW_SHOWNOACTIVATE (never SW_RESTORE) and
    // always executes bounds readback even when foreground changes.
    let expected = inst(0x720, 1234, 999, 1);
    let ops = MockOps::with_window(
        expected,
        0x721,
        Rect {
            x: 10,
            y: 10,
            width: 1000,
            height: 700,
        },
    );
    ops.set_foreground(0x1234);
    ops.set_change_foreground_on_rescue(0x5678);
    let err = rescue_window_with_ops(
        &ops,
        expected.hwnd,
        Rect {
            x: 100,
            y: 100,
            width: 800,
            height: 600,
        },
    )
    .expect_err("foreground change");
    assert!(matches!(err, RemoteDriverError::FocusFailed { .. }));
    assert_eq!(
        ops.bounds_calls(),
        1,
        "GetWindowRect readback must execute even when foreground changed"
    );
    let specs = ops.rescue_specs();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].iconic_restore_cmd, SW_SHOWNOACTIVATE);
    assert_ne!(specs[0].iconic_restore_cmd, SW_RESTORE_SENTINEL);
}

#[cfg(windows)]
#[tokio::test]
async fn v3_cli_config_zero_timeout_not_clamped_and_discovery_config() {
    let cfg = UuycCliConfig::default();
    assert_eq!(cfg.query_timeout, DEFAULT_QUERY_TIMEOUT);
    assert_eq!(cfg.connect_timeout, DEFAULT_CONNECT_TIMEOUT);
    assert_eq!(cfg.disconnect_timeout, DEFAULT_DISCONNECT_TIMEOUT);
    let tmp = tempfile::tempdir().expect("tempdir");
    let fake_cli = tmp.path().join("uuyc-cli.exe");
    std::fs::write(&fake_cli, b"fake").expect("write");
    let mut custom = UuycCliConfig::default();
    custom.probe_windows_registry = false;
    let found = discover_uuyc_cli_with_config(Some(&fake_cli), None, &custom);
    assert!(found.available);
    assert_eq!(found.path, Some(fake_cli));

    // Duration::ZERO disables the timeout instead of clamping to 1 ms.
    let exec = SystemUuycCliExecutor;
    let out = exec
        .run_uuyc(
            Path::new("ping.exe"),
            &["-n".to_owned(), "2".to_owned(), "127.0.0.1".to_owned()],
            Duration::ZERO,
            CancellationToken::new(),
        )
        .await
        .expect("zero timeout must not clamp to 1ms");
    assert_eq!(out.status_code, Some(0));
}

#[tokio::test]
async fn r2_delta_u2_inflight_cancel_aborts_desktop_glide_and_releases_left_button() {
    use deskdive::desktop::{DesktopBackend, InputKind};
    use futures::StreamExt;
    use std::sync::Arc;

    let expected = inst(0x790, 9100, 456, 1);
    let stage = 0x791;
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 1280,
        height: 720,
    };
    let fake = Arc::new(FakeDesktop::new());
    let mut events = fake.events();
    let ops = Arc::new(DesktopBackedOps::new(
        expected,
        stage,
        bounds,
        Arc::clone(&fake) as Arc<dyn DesktopBackend>,
        None,
    ));
    let frame_geometry = FrameGeometry {
        left: 0,
        top: 0,
        width: 1280,
        height: 720,
    };
    let mapper = StageCoordinateMapper::new(frame_geometry, bounds, CoordinateMode::TargetPixels);
    let cancel = CancellationToken::new();
    let cancel_for_observer = cancel.clone();

    let observer = tokio::spawn(async move {
        let mut cancel_at: Option<tokio::time::Instant> = None;
        let mut moves_after_cancel: usize = 0;
        let mut max_post_cancel_move_ms: u128 = 0;
        let mut saw_release = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining.min(Duration::from_millis(80)), events.next())
                .await
            {
                Ok(Some(Ok(ev))) => match ev.kind {
                    InputKind::Motion { .. } => {
                        if let Some(ts) = cancel_at {
                            // Broadcast may already contain motion produced before cancellation.
                            // Judge dispatch time, not when this observer drained the queue.
                            if ev.at >= ts {
                                moves_after_cancel += 1;
                                max_post_cancel_move_ms = max_post_cancel_move_ms
                                    .max(ev.at.duration_since(ts).as_millis());
                            }
                        } else {
                            cancel_at = Some(tokio::time::Instant::now());
                            cancel_for_observer.cancel();
                        }
                    }
                    InputKind::Button {
                        button: MouseButton::Left,
                        pressed: false,
                        ..
                    } => {
                        saw_release = true;
                        if cancel_at.is_some() {
                            break;
                        }
                    }
                    _ => {}
                },
                Ok(None) => break,
                _ => {
                    if cancel_at.is_some() && saw_release {
                        break;
                    }
                }
            }
        }
        (
            cancel_at.is_some(),
            moves_after_cancel,
            max_post_cancel_move_ms,
            saw_release,
        )
    });

    let ops_for_batch = Arc::clone(&ops);
    let cancel_for_batch = cancel.clone();
    let batch_res = tokio::task::spawn_blocking(move || {
        execute_input_batch(
            ops_for_batch.as_ref(),
            &expected,
            stage,
            InputMode::Foreground,
            Some(&mapper),
            &[
                UuInputStep::MouseDown {
                    button: MouseButton::Left,
                },
                UuInputStep::Move { x: 900, y: 650 },
                UuInputStep::KeyTap { vk: 0x41 }, // A must never run
            ],
            Some(&cancel_for_batch),
        )
    })
    .await
    .expect("join batch");

    let err = batch_res.expect_err("in-flight cancellation must abort move and return Cancelled");
    assert!(
        matches!(err, RemoteDriverError::Cancelled { .. }),
        "expected Cancelled, got {err:?}"
    );
    let (cancelled, moves_after_cancel, max_post_cancel_move_ms, saw_release) =
        observer.await.expect("observer");
    assert!(cancelled, "observer must have seen first motion and triggered cancel");
    assert!(
        moves_after_cancel == 0,
        "expected 0 motion events after cancel, got {moves_after_cancel} (max delay {max_post_cancel_move_ms}ms)"
    );
    assert!(
        saw_release,
        "left mouse button must be released in place after cancellation"
    );
    let recorded = fake.recorded();
    assert!(
        !recorded.iter().any(|p| matches!(p, Primitive::Move { .. })),
        "cancelled glide must not complete endpoint Move: {recorded:?}"
    );
    assert!(
        !recorded
            .iter()
            .any(|p| matches!(p, Primitive::KeyDown { .. })),
        "trailing KeyTap(A) must not run after cancel: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|p| matches!(p, Primitive::Release { button: MouseButton::Left })),
        "explicit in-place Release(Left) must succeed even though batch token was cancelled: {recorded:?}"
    );
    assert!(
        ops.held_inputs().is_empty(),
        "held inputs ledger must be empty after cancellation cleanup: {:?}",
        ops.held_inputs()
    );
    assert!(
        fake.held_buttons().is_empty(),
        "FakeDesktop held buttons must be empty: {:?}",
        fake.held_buttons()
    );
}

#[tokio::test]
async fn r2_delta_u1_u3_mixed_unattributable_and_other_owner_invalidates_reuse() {
    let engine = UuBindingEngine::new();
    let cli = Path::new("uuyc-cli.exe");
    let shared_inst = inst(777, 1000, 9001, 1);
    // Real-style UU window with official_device_id: None, originally confirmed to A.
    let topo = topo_with(vec![session_window(shared_inst, "Shared UU Session")]);
    engine
        .confirm_bind("dev-A", shared_inst, &topo)
        .expect("initial bind A -> 777");

    // Mixed `connections`: one row positively attributes hwnd 777 to dev-B, while
    // another active row omits deviceId.
    let mixed_status = r#"{"success":true,"data":{"connections":[{"deviceId":"dev-B","connected":true,"windowHwnd":777},{"connected":true}]}}"#;
    let exec = MockExecutor::new(&["dev-B"]);
    exec.state.lock().expect("lock").status_raw = Some(mixed_status.to_owned());

    // 1) Status query marks status_unavailable = true (preserving U3) YET still
    //    preserves the positive attribution `dev-B -> 777`.
    let snap = query_status_with_executor(
        &exec,
        cli,
        "dev-A",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("mixed status query");
    assert!(snap.is_status_unavailable());
    assert!(!snap.is_explicitly_disconnected());
    assert_eq!(snap.connected_window_hwnds.get("dev-B"), Some(&777));

    // 2) U3 preserved: disconnect_device_safe must NOT claim target_gone when an
    //    unattributable active row is present.
    let disc_engine = UuBindingEngine::new();
    disc_engine
        .confirm_bind("dev-A", shared_inst, &topo)
        .expect("bind A for disconnect check");
    let disc_exec = MockExecutor::new(&["dev-A", "dev-B"]);
    disc_exec.state.lock().expect("lock").status_raw = Some(mixed_status.to_owned());
    let report = disc_engine
        .disconnect_device_safe(
            &disc_exec,
            cli,
            "dev-A",
            None::<&UuTopologySnapshot>,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect_device_safe");
    assert!(!report.target_gone);
    assert!(report.status_snapshot.is_status_unavailable());

    // 3) U1 × U3 closure: connect_and_bind("dev-A") MUST invalidate old A -> 777
    //    because positive evidence in the same response proves dev-B owns 777,
    //    and MUST NOT return Bound(A, 777, reused_existing: true).
    let outcome = engine
        .connect_and_bind(
            &exec,
            cli,
            "dev-A",
            &topo,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect_and_bind");
    assert!(
        !matches!(
            outcome,
            UuConnectOutcome::Bound {
                reused_existing: true,
                ..
            }
        ),
        "must NEVER reuse stale A -> 777 when mixed status proves dev-B owns 777: {outcome:?}"
    );
    assert!(
        engine.binding("dev-A").is_none(),
        "stale A binding must be invalidated rather than kept on B's window"
    );
}
