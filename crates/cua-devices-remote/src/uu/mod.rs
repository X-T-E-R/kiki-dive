//! NetEase UU Remote (`uuyc-cli` + Win32 window topology, frame math,
//! anti-hijack binding, capture/input separation).

pub mod binding;
pub mod cli;
pub mod frame_math;
pub mod topology;
pub mod win32_bridge;

pub use binding::{
    BindingProof, BoundUuSession, ConnectAttribution, ExpiredBinding, LiveUuTopologyProvider,
    UuBindingCandidate, UuBindingEngine, UuConnectOutcome, UuDisconnectReport, UuTopologyProvider,
    required_write_domains,
};
pub use cli::{
    SystemUuycCliExecutor, UuycCliConfig, UuycCliDiscovery, UuycCliExecutor, UuycCommandOutput,
    UuycConnectionState, UuycDeviceRecord, UuycDeviceStatusSnapshot, connect_device,
    connect_device_with_config, connect_device_with_executor, connect_uuyc_device,
    connect_uuyc_device_with_executor, discover_uuyc_cli, discover_uuyc_cli_with_config,
    disconnect_device, disconnect_device_with_config, disconnect_device_with_executor,
    disconnect_uuyc_device, disconnect_uuyc_device_with_executor, extract_connect_official_hwnd,
    list_devices, list_devices_with_config, list_devices_with_executor, list_uuyc_devices,
    list_uuyc_devices_with_executor, parse_uuyc_json_output, query_status,
    query_status_with_config, query_status_with_executor, strip_utf8_bom, validate_uuyc_device_id,
};
pub use frame_math::{
    BlackBarOptions, Margins, RemoteAspectSpec, StreamContentRect, TrimAxis,
    compute_stream_content_rect, parse_aspect_ratio,
};
pub use topology::{
    ClassifiedLauncher, ClassifiedUuWindow, DEFAULT_UU_UI_PROCESS_NAMES, IgnoredWindow,
    IgnoredWindowReason, MonitorRect, RawChildWindow, RawUuWindow, UuTopologySnapshot,
    UuWindowState, WindowInstanceId, classify_uu_windows, compute_rescue_bounds,
    is_chrome_embed_class, is_qt_main_window_class, is_qt_popup_toolbar_class,
    is_uu_ui_process_name, is_window_offscreen, live_window_instance, select_inner_stage_child,
};
#[cfg(windows)]
pub use topology::{
    enumerate_live_monitors, enumerate_live_uu_windows, enumerate_live_uu_windows_for_processes,
};
pub use win32_bridge::{
    BACKGROUND_STRICT_UNSUPPORTED_MESSAGE, CaptureMode, CaptureSource, CoordinateMode,
    FrameGeometry, HWND_TOPMOST_SENTINEL, HeldInput, HeldInputTracker, InputMode, RescueWindowSpec,
    SAFE_RESCUE_FLAGS, SAFE_RESCUE_INSERT_AFTER, SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SW_RESTORE_SENTINEL, SW_SHOWNOACTIVATE, StageCoordinateMapper, SystemUuWindowOps,
    UuCapturedFrame, UuInputEvent, UuInputSession, UuInputStep, UuWindowOps,
    capture_uu_window, capture_uu_window_png, check_mid_batch_focus, crop_frame_to_stage,
    crop_rgba, desktop_key_name_to_supported_win32_vk, encode_rgba_png, execute_input_batch,
    execute_input_steps_preserving_held, is_occluded_capture, map_content_point_to_screen,
    release_held_inputs_via_ops,
    rescue_window_safe, rescue_window_with_ops, validate_captured_frame,
    validate_captured_frame_with_mode, verify_batch_step_focus, verify_write_preflight,
    win32_vk_to_desktop_key,
};
