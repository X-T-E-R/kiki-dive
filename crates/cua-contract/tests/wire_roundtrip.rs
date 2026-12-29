use std::fmt::Debug;
use std::time::Duration;

use cua_contract::authority::{
    ClientIdentity, ExecutionEpoch, GrantId, GrantOwner, InputDomain, LeaseToken, ProposalOrigin,
};
use cua_contract::browser::{
    BROWSER_DEFAULT_TIMEOUT_MS, BROWSER_MAX_TIMEOUT_MS, BROWSER_MIN_TIMEOUT_MS, BrowserCall, BrowserReceipt,
    BrowserRequest, EGO_CAPABILITY_V1, ServiceCapabilities,
};
use cua_contract::desktop::{
    Capabilities, CaptureRequest, InterventionCapability, InterventionSource, MonitorInfo, MouseButton, NormPoint,
    PointerState, Primitive, Rect, Target, WindowInfo,
};
use cua_contract::error::IpcErrorCode;
use cua_contract::ipc::{
    Assessment, CommandOutcome, ControlStatus, CoreAction, CoreIpcRequest, CoreIpcResponse, Envelope, ExecutionReceipt,
    InstanceMetadata, IpcWireEnvelope, Plan, Rejection, ReviewId, SessionResetOutcome, SessionResetReason,
    SessionState, StopReport, Verdict,
};
use cua_contract::policy::{ActionPacing, CoexistencePolicy, ExecutionMode, OperationMode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use uuid::Uuid;

fn assert_json_roundtrip<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let encoded = serde_json::to_string(value).expect("serialize json");
    let decoded: T = serde_json::from_str(&encoded).expect("deserialize json");
    assert_eq!(&decoded, value);
}

fn assert_msgpack_roundtrip<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    // DeskDive IPC encodes every frame with `rmp_serde::to_vec_named`, so structs
    // carry field names and `skip_serializing_if` fields stay decodable.
    let encoded = rmp_serde::to_vec_named(value).expect("serialize msgpack");
    let decoded: T = rmp_serde::from_slice(&encoded).expect("deserialize msgpack");
    assert_eq!(&decoded, value);
}

fn assert_roundtrip<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    assert_json_roundtrip(value);
    assert_msgpack_roundtrip(value);
}

fn sample_lease(ttl_ms: Option<u64>) -> LeaseToken {
    LeaseToken {
        lease_id: GrantId(7),
        holder: ClientIdentity::new("cua-cli:pid-4242", GrantOwner::Cli, Some(4242)),
        domain: InputDomain::local_desktop(),
        service_instance_id: Uuid::from_u128(0x1234_5678_9abc_def0_1122_3344_5566_7788),
        epoch: ExecutionEpoch(3),
        ttl_ms,
    }
}

fn sample_envelope() -> Envelope {
    Envelope {
        session_id: "sess-1".to_owned(),
        generation_id: 2,
        seq: 17,
        command_id: "cmd-9".to_owned(),
        observation_id: Some(42),
        scene_revision: 5,
    }
}

fn sample_action() -> CoreAction {
    CoreAction::Click {
        target: Target::Point(NormPoint { x: 0.25, y: 0.75 }),
        button: MouseButton::Left,
        count: 2,
    }
}

fn sample_status() -> ControlStatus {
    ControlStatus {
        state: SessionState::Running,
        session_id: "sess-1".to_owned(),
        generation_id: 2,
        scene_revision: 5,
        observation_id: Some(42),
        next_seq: 18,
        review_id: Some(9),
        execution_epoch: ExecutionEpoch(4),
        grant_owner: Some(GrantOwner::Cli),
    }
}

fn sample_instance() -> InstanceMetadata {
    InstanceMetadata {
        pid: 4242,
        nonce: Uuid::from_u128(0xabcd_ef01_2345_6789_abcd_ef01_2345_6789),
        protocol_version: 2,
    }
}

#[test]
fn capture_request_roundtrips_json_and_msgpack() {
    let virtual_desktop = CaptureRequest::default();
    assert_roundtrip(&virtual_desktop);
    assert_eq!(
        serde_json::to_string(&virtual_desktop).expect("serialize capture"),
        r#"{"monitor_id":null,"max_size":null}"#
    );
    assert_eq!(
        serde_json::from_str::<CaptureRequest>("{}").expect("defaults"),
        virtual_desktop
    );

    let monitor = CaptureRequest {
        monitor_id: Some("monitor-0".to_owned()),
        max_size: Some((1280, 720)),
    };
    assert_roundtrip(&monitor);
    assert_eq!(
        serde_json::to_string(&monitor).expect("serialize capture"),
        r#"{"monitor_id":"monitor-0","max_size":[1280,720]}"#
    );
}

#[test]
fn desktop_infos_roundtrip_json_and_msgpack() {
    let monitor = MonitorInfo {
        id: "monitor-1".to_owned(),
        bounds: Rect {
            x: -2560,
            y: -200,
            width: 2560,
            height: 1440,
        },
        scale_factor: 1.5,
        primary: false,
        work_area: Some(Rect {
            x: -2560,
            y: -200,
            width: 2560,
            height: 1400,
        }),
    };
    assert_roundtrip(&monitor);
    let omitted = MonitorInfo {
        work_area: None,
        ..monitor.clone()
    };
    let encoded = serde_json::to_string(&omitted).expect("serialize monitor");
    assert!(!encoded.contains("work_area"));
    assert_roundtrip(&omitted);

    let window = WindowInfo {
        id: "0x1A2B".to_owned(),
        title: "Untitled - Notepad".to_owned(),
        app: Some("notepad.exe".to_owned()),
        editable: Some(true),
        bounds: Some(Rect {
            x: 10,
            y: 20,
            width: 800,
            height: 600,
        }),
    };
    assert_roundtrip(&window);
    let bare_window = WindowInfo {
        app: None,
        editable: None,
        bounds: None,
        ..window
    };
    let encoded = serde_json::to_string(&bare_window).expect("serialize window");
    assert!(!encoded.contains("editable"));
    assert_roundtrip(&bare_window);

    let pointer = PointerState {
        point: NormPoint { x: 0.5, y: 0.25 },
        left: true,
        right: false,
        scroll: -3,
    };
    assert_roundtrip(&pointer);

    let capabilities = Capabilities {
        capture: true,
        capture_exclusion: true,
        input_injection: true,
        physical_input_monitoring: true,
        keyboard_confirmation: true,
        intervention: Some(InterventionCapability {
            source: InterventionSource::QuartzEventTap,
            relinquishment_bound: Duration::from_millis(350),
        }),
    };
    assert_roundtrip(&capabilities);
}

#[test]
fn primitives_roundtrip_all_variants() {
    let origin = NormPoint { x: 0.0, y: 0.0 };
    let end = NormPoint { x: 1.0, y: 1.0 };
    let variants = [
        Primitive::Move { point: origin },
        Primitive::Click {
            point: NormPoint { x: 0.5, y: 0.5 },
            button: MouseButton::Left,
            count: 1,
        },
        Primitive::Click {
            point: NormPoint { x: 0.25, y: 0.75 },
            button: MouseButton::Right,
            count: 2,
        },
        Primitive::Press {
            button: MouseButton::Middle,
        },
        Primitive::Release {
            button: MouseButton::Left,
        },
        Primitive::Drag {
            from: origin,
            to: end,
            button: MouseButton::Left,
        },
        Primitive::Scroll {
            target: NormPoint { x: 0.25, y: 0.5 },
            delta: -120,
        },
        Primitive::Key {
            chord: vec!["ctrl".to_owned(), "s".to_owned()],
        },
        Primitive::Text("hello 世界".to_owned()),
    ];
    for primitive in &variants {
        assert_roundtrip(primitive);
    }
    assert_eq!(
        serde_json::to_string(&Primitive::Click {
            point: origin,
            button: MouseButton::Right,
            count: 2,
        })
        .expect("serialize click"),
        r#"{"click":{"point":{"x":0.0,"y":0.0},"button":"right","count":2}}"#
    );
    assert_eq!(
        serde_json::to_string(&Primitive::Drag {
            from: origin,
            to: end,
            button: MouseButton::Middle,
        })
        .expect("serialize drag"),
        r#"{"drag":{"from":{"x":0.0,"y":0.0},"to":{"x":1.0,"y":1.0},"button":"middle"}}"#
    );
    assert_eq!(
        serde_json::to_string(&Primitive::Text("hi".to_owned())).expect("serialize text"),
        r#"{"text":"hi"}"#
    );
    assert_eq!(
        serde_json::to_string(&Primitive::Key {
            chord: vec!["alt".to_owned(), "f4".to_owned()],
        })
        .expect("serialize key"),
        r#"{"key":{"chord":["alt","f4"]}}"#
    );
}

#[test]
fn target_roundtrips_both_variants() {
    let point = Target::Point(NormPoint { x: 0.5, y: 0.25 });
    let query = Target::Query("Save button".to_owned());
    assert_roundtrip(&point);
    assert_roundtrip(&query);
    assert_eq!(
        serde_json::to_string(&point).expect("serialize point"),
        r#"{"point":{"x":0.5,"y":0.25}}"#
    );
    assert_eq!(
        serde_json::to_string(&query).expect("serialize query"),
        r#"{"query":"Save button"}"#
    );
}

#[test]
fn coexistence_policy_roundtrips_json_and_msgpack() {
    assert_roundtrip(&CoexistencePolicy::default());
    let custom = CoexistencePolicy {
        operation_mode: OperationMode::BackgroundStrict,
        auto_yield: true,
        deadband_px: 24,
    };
    assert_roundtrip(&custom);
    assert_json_roundtrip(&OperationMode::Isolated);
    assert_json_roundtrip(&OperationMode::Foreground);
}

#[test]
fn policy_aux_enums_roundtrip() {
    for mode in [
        ExecutionMode::Standard,
        ExecutionMode::StepConfirm,
        ExecutionMode::DryRun,
        ExecutionMode::Guide,
    ] {
        assert_roundtrip(&mode);
    }
    for pacing in [ActionPacing::Calm, ActionPacing::Standard, ActionPacing::Fast] {
        assert_roundtrip(&pacing);
    }
}

#[test]
fn lease_token_roundtrips_json_and_msgpack() {
    let without_ttl = sample_lease(None);
    assert_roundtrip(&without_ttl);
    let with_ttl = sample_lease(Some(5_000));
    assert_roundtrip(&with_ttl);
    let custom_domain = LeaseToken {
        domain: InputDomain::new("seat:child-0"),
        ..with_ttl
    };
    assert_roundtrip(&custom_domain);
}

#[test]
fn proposal_origin_roundtrips_with_and_without_lease() {
    let origin = ProposalOrigin {
        session_id: "sess-1".to_owned(),
        epoch: ExecutionEpoch(3),
        generation_id: 2,
        turn_id: 9,
        lease: None,
    };
    assert_roundtrip(&origin);
    let with_lease = ProposalOrigin {
        lease: Some(sample_lease(Some(1_500))),
        ..origin
    };
    assert_roundtrip(&with_lease);
}

#[test]
fn core_action_roundtrips_all_variants() {
    let point = Target::Point(NormPoint { x: 0.25, y: 0.75 });
    let query = Target::Query("Save".to_owned());
    let actions = [
        CoreAction::Move { target: point.clone() },
        CoreAction::Click {
            target: point.clone(),
            button: MouseButton::Left,
            count: 2,
        },
        CoreAction::Drag {
            from: point.clone(),
            to: query.clone(),
        },
        CoreAction::Scroll {
            target: query.clone(),
            delta: 240,
        },
        CoreAction::Key {
            chord: vec!["ctrl".to_owned(), "shift".to_owned(), "esc".to_owned()],
        },
        CoreAction::Text("hello".to_owned()),
        CoreAction::Inspect { target: None },
        CoreAction::Inspect {
            target: Some(point.clone()),
        },
        CoreAction::WaitMs(500),
        CoreAction::Stop,
    ];
    for action in &actions {
        assert_roundtrip(action);
    }
    assert_eq!(
        serde_json::to_string(&CoreAction::WaitMs(500)).expect("serialize wait"),
        r#"{"wait_ms":500}"#
    );
    assert_eq!(
        serde_json::to_string(&CoreAction::Stop).expect("serialize stop"),
        r#""stop""#
    );
    assert_eq!(
        serde_json::to_string(&CoreAction::Move {
            target: Target::Point(NormPoint { x: 0.25, y: 0.5 }),
        })
        .expect("serialize move"),
        r#"{"move":{"target":{"point":{"x":0.25,"y":0.5}}}}"#
    );
}

fn all_core_requests() -> Vec<CoreIpcRequest> {
    vec![
        CoreIpcRequest::Status,
        CoreIpcRequest::Observe(CaptureRequest {
            monitor_id: Some("monitor-0".to_owned()),
            max_size: Some((1024, 768)),
        }),
        CoreIpcRequest::ObservePassive(CaptureRequest {
            monitor_id: Some("monitor-0".to_owned()),
            max_size: Some((640, 480)),
        }),
        CoreIpcRequest::AcquireLease {
            holder: ClientIdentity::new("cua-cli:pid-4242", GrantOwner::Cli, Some(4242)),
            domain: InputDomain::local_desktop(),
            ttl_ms: None,
        },
        CoreIpcRequest::AcquireLease {
            holder: ClientIdentity::new("cua-kiki-bridge:pid-99", GrantOwner::Mcp, Some(99)),
            domain: InputDomain::new("seat:child-0"),
            ttl_ms: Some(5_000),
        },
        CoreIpcRequest::ReleaseLease {
            lease_id: GrantId(7),
            holder: ClientIdentity::new("cua-cli:pid-4242", GrantOwner::Cli, Some(4242)),
        },
        CoreIpcRequest::Submit {
            lease: sample_lease(Some(1_500)),
            envelope: sample_envelope(),
            action: sample_action(),
        },
        CoreIpcRequest::Submit {
            lease: sample_lease(None),
            envelope: sample_envelope(),
            action: CoreAction::Stop,
        },
        CoreIpcRequest::Stop,
        CoreIpcRequest::Pause,
        CoreIpcRequest::Resume,
        CoreIpcRequest::ResetSession,
        CoreIpcRequest::UpdateCoexistence(CoexistencePolicy::default()),
        CoreIpcRequest::UpdateCoexistence(CoexistencePolicy {
            operation_mode: OperationMode::BackgroundStrict,
            auto_yield: true,
            deadband_px: 24,
        }),
        CoreIpcRequest::Browser(BrowserCall {
            command_id: Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888),
            caller: ClientIdentity::new("cua-cli:pid-4242", GrantOwner::Cli, Some(4242)),
            epoch: ExecutionEpoch(4),
            request: BrowserRequest::Run {
                script: "console.log(await page.snapshot());".to_owned(),
                timeout_ms: Some(30_000),
            },
        }),
        CoreIpcRequest::Browser(BrowserCall {
            command_id: Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8899),
            caller: ClientIdentity::new("cua-cli:pid-4242", GrantOwner::Cli, Some(4242)),
            epoch: ExecutionEpoch(4),
            request: BrowserRequest::Status,
        }),
        CoreIpcRequest::BrowserCancel {
            command_id: Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888),
            caller: ClientIdentity::new("cua-cli:pid-4242", GrantOwner::Cli, Some(4242)),
        },
        CoreIpcRequest::Shutdown,
    ]
}

#[test]
fn core_ipc_request_roundtrips_all_variants() {
    for request in all_core_requests() {
        assert_roundtrip(&request);
    }
}

#[test]
fn core_ipc_request_json_shapes() {
    assert_eq!(
        serde_json::to_string(&CoreIpcRequest::Status).expect("serialize status"),
        r#""status""#
    );
    assert_eq!(
        serde_json::to_string(&CoreIpcRequest::Observe(CaptureRequest::default())).expect("serialize observe"),
        r#"{"observe":{"monitor_id":null,"max_size":null}}"#
    );
    assert_eq!(
        serde_json::to_string(&CoreIpcRequest::ObservePassive(CaptureRequest::default()))
            .expect("serialize observe_passive"),
        r#"{"observe_passive":{"monitor_id":null,"max_size":null}}"#
    );
    assert_eq!(
        serde_json::to_string(&CoreIpcRequest::AcquireLease {
            holder: ClientIdentity::new("cli-1", GrantOwner::Cli, None),
            domain: InputDomain::local_desktop(),
            ttl_ms: None,
        })
        .expect("serialize acquire"),
        r#"{"acquire_lease":{"holder":{"client_id":"cli-1","owner":"cli"},"domain":"local:desktop"}}"#
    );
    assert_eq!(
        serde_json::to_string(&CoreIpcRequest::ReleaseLease {
            lease_id: GrantId(7),
            holder: ClientIdentity::new("cli-1", GrantOwner::Cli, Some(77)),
        })
        .expect("serialize release"),
        r#"{"release_lease":{"lease_id":7,"holder":{"client_id":"cli-1","owner":"cli","pid":77}}}"#
    );
    assert_eq!(
        serde_json::to_string(&CoreIpcRequest::ResetSession).expect("serialize reset"),
        r#""reset_session""#
    );
    assert_eq!(
        serde_json::to_string(&CoreIpcRequest::UpdateCoexistence(CoexistencePolicy::default()))
            .expect("serialize policy update"),
        r#"{"update_coexistence":{"operation_mode":"preferred","auto_yield":false,"deadband_px":48}}"#
    );
    assert_eq!(
        serde_json::to_string(&CoreIpcRequest::Shutdown).expect("serialize shutdown"),
        r#""shutdown""#
    );
}

fn all_core_responses() -> Vec<CoreIpcResponse> {
    vec![
        CoreIpcResponse::Status {
            session: sample_status(),
            coexistence: CoexistencePolicy::default(),
            instance: sample_instance(),
            capabilities: ServiceCapabilities::default(),
            route: None,
        },
        CoreIpcResponse::Status {
            session: ControlStatus {
                grant_owner: None,
                review_id: None,
                execution_epoch: ExecutionEpoch::default(),
                ..sample_status()
            },
            coexistence: CoexistencePolicy {
                operation_mode: OperationMode::Isolated,
                auto_yield: true,
                deadband_px: 12,
            },
            instance: sample_instance(),
            capabilities: ServiceCapabilities {
                ego_v1: true,
                desktop_batch: true,
                observe_view: true,
            },
            route: Some(cua_contract::ResidentRouteInfo {
                provider: Some("openai".to_owned()),
                model: Some("gpt-5".to_owned()),
                endpoint: Some("https://api.openai.com/v1".to_owned()),
                local_only: false,
            }),
        },
        CoreIpcResponse::Observation {
            observation_id: 42,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            image: vec![0xff, 0xd8, 0xff, 0xd9],
            monitors: vec![MonitorInfo {
                id: "primary".to_owned(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64,
                },
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            }],
            active_window: None,
            pointer: Some(PointerState {
                point: NormPoint { x: 0.5, y: 0.5 },
                left: false,
                right: false,
                scroll: 0,
            }),
        },
        CoreIpcResponse::Submitted {
            receipt: ExecutionReceipt {
                observation_id: 42,
                queued_ms: 1,
                grounding_ms: None,
                execution_ms: 4,
            },
        },
        CoreIpcResponse::Planned {
            observation_id: Some(42),
            planned_steps: Some(1),
        },
        CoreIpcResponse::LeaseGranted(sample_lease(Some(5_000))),
        CoreIpcResponse::Stopped(StopReport {
            latched_epoch: ExecutionEpoch(3),
            applied_prefix: 2,
            in_flight_unknown: true,
            cleanup_confirmed: false,
            cleanup_error: Some("held lock busy".to_owned()),
        }),
        CoreIpcResponse::LeaseGranted(sample_lease(None)),
        CoreIpcResponse::LeaseReleased,
        CoreIpcResponse::Accepted,
        CoreIpcResponse::Busy {
            owner: GrantOwner::Voice,
        },
        CoreIpcResponse::Error {
            code: IpcErrorCode::HolderMismatch,
            message: "lease holder does not match client".to_owned(),
        },
        CoreIpcResponse::Error {
            code: IpcErrorCode::UipiElevatedWindow,
            message: "target window is elevated".to_owned(),
        },
        CoreIpcResponse::Browser(BrowserReceipt {
            command_id: Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888),
            epoch: ExecutionEpoch(4),
            ok: true,
            cancelled: false,
            timed_out: false,
            exit_code: Some(0),
            stdout: "snapshot: 上海".to_owned(),
            stderr: "[ego-browser:notice]".to_owned(),
            screenshots: vec!["C:/tmp/round-1.png".to_owned()],
            error: None,
            cli_path: Some("C:/Users/test/.local/share/ego/active_version_dir/ego-browser.exe".to_owned()),
            cli_version: Some("ego-browser 0.6.4.33".to_owned()),
        }),
    ]
}

#[test]
fn core_ipc_response_roundtrips_all_variants() {
    for response in all_core_responses() {
        assert_roundtrip(&response);
    }
}

#[test]
fn core_ipc_response_json_shapes() {
    assert_eq!(
        serde_json::to_string(&CoreIpcResponse::LeaseReleased).expect("serialize release"),
        r#""lease_released""#
    );
    assert_eq!(
        serde_json::to_string(&CoreIpcResponse::Accepted).expect("serialize accepted"),
        r#""accepted""#
    );
    assert_eq!(
        serde_json::to_string(&CoreIpcResponse::Busy { owner: GrantOwner::Mcp }).expect("serialize busy"),
        r#"{"busy":{"owner":"mcp"}}"#
    );
    assert_eq!(
        serde_json::to_string(&CoreIpcResponse::Error {
            code: IpcErrorCode::HolderMismatch,
            message: "stale".to_owned(),
        })
        .expect("serialize error"),
        r#"{"error":{"code":"holder_mismatch","message":"stale"}}"#
    );
    let status = CoreIpcResponse::Status {
        session: sample_status(),
        coexistence: CoexistencePolicy::default(),
        instance: sample_instance(),
        capabilities: ServiceCapabilities::default(),
        route: None,
    };
    let value = serde_json::to_value(&status).expect("serialize status response");
    assert_eq!(value["status"]["session"]["state"], "running");
    assert_eq!(
        value["status"]["session"]["grant_owner"],
        serde_json::Value::String("cli".to_owned())
    );
    assert_eq!(value["status"]["coexistence"]["operation_mode"], "preferred");
    assert_eq!(value["status"]["instance"]["protocol_version"], 2);
    assert!(
        value["status"].get("capabilities").is_none(),
        "empty capabilities must be omitted for legacy wire compatibility"
    );
    assert!(
        value["status"].get("route").is_none(),
        "None route must be omitted for Form A / legacy wire compatibility"
    );
}

#[test]
fn ipc_wire_envelope_roundtrips_json_and_msgpack() {
    for request in all_core_requests() {
        let envelope = IpcWireEnvelope::new(request);
        assert_roundtrip(&envelope);
        assert_roundtrip(&IpcWireEnvelope {
            protocol_version: 3,
            request: CoreIpcRequest::Shutdown,
        });
    }
}

#[test]
fn ipc_error_codes_roundtrip_json_and_msgpack() {
    let codes = [
        IpcErrorCode::ProtocolMismatch,
        IpcErrorCode::Busy,
        IpcErrorCode::Blocked,
        IpcErrorCode::LeaseInvalid,
        IpcErrorCode::LeaseExpired,
        IpcErrorCode::DomainMismatch,
        IpcErrorCode::InstanceMismatch,
        IpcErrorCode::HolderMismatch,
        IpcErrorCode::InvalidRequest,
        IpcErrorCode::InvalidData,
        IpcErrorCode::NotFound,
        IpcErrorCode::RevisionConflict,
        IpcErrorCode::ControlUnavailable,
        IpcErrorCode::IoError,
        IpcErrorCode::HumanTakeoverActive,
        IpcErrorCode::UipiElevatedWindow,
        IpcErrorCode::BackgroundStrictDenied,
        IpcErrorCode::BrowserBackendUnavailable,
        IpcErrorCode::Unauthorized,
        IpcErrorCode::StaleBinding,
        IpcErrorCode::StalePage,
        IpcErrorCode::RequiresAction,
    ];
    for code in codes {
        assert_roundtrip(&code);
    }
}

#[test]
fn wire_envelope_ignores_unknown_json_fields() {
    let top_level_extra = r#"{"protocol_version":2,"request":"status","extra":true}"#;
    assert_eq!(
        serde_json::from_str::<IpcWireEnvelope<CoreIpcRequest>>(top_level_extra)
            .expect("unknown top-level fields must be ignored for forward compatibility"),
        IpcWireEnvelope::new(CoreIpcRequest::Status)
    );

    let missing_field = r#"{"request":"status"}"#;
    assert!(serde_json::from_str::<IpcWireEnvelope<CoreIpcRequest>>(missing_field).is_err());

    let unknown_variant = r#"{"protocol_version":2,"request":"shell"}"#;
    assert!(serde_json::from_str::<IpcWireEnvelope<CoreIpcRequest>>(unknown_variant).is_err());

    let variant_extra = r#"{"protocol_version":2,"request":{"acquire_lease":{"holder":{"client_id":"cli-1","owner":"cli"},"domain":"local:desktop","extra":1}}}"#;
    assert!(
        serde_json::from_str::<IpcWireEnvelope<CoreIpcRequest>>(variant_extra).is_ok(),
        "unknown fields inside request variants must be ignored for forward compatibility"
    );

    let valid = r#"{"protocol_version":2,"request":"status"}"#;
    assert_eq!(
        serde_json::from_str::<IpcWireEnvelope<CoreIpcRequest>>(valid).expect("parse valid"),
        IpcWireEnvelope::new(CoreIpcRequest::Status)
    );
    assert_eq!(
        serde_json::to_string(&IpcWireEnvelope::new(CoreIpcRequest::Status)).expect("serialize envelope"),
        valid
    );
}

#[test]
fn wire_envelope_ignores_unknown_msgpack_fields() {
    let extra_map = json!({
        "protocol_version": 2,
        "request": "status",
        "extra": true
    });
    let encoded = rmp_serde::to_vec(&extra_map).expect("encode map");
    let decoded_extra: IpcWireEnvelope<CoreIpcRequest> =
        rmp_serde::from_slice(&encoded).expect("unknown msgpack fields must be ignored");
    assert_eq!(decoded_extra, IpcWireEnvelope::new(CoreIpcRequest::Status));

    let valid_map = json!({
        "protocol_version": 2,
        "request": "status"
    });
    let encoded = rmp_serde::to_vec(&valid_map).expect("encode map");
    let decoded: IpcWireEnvelope<CoreIpcRequest> = rmp_serde::from_slice(&encoded).expect("decode valid map");
    assert_eq!(decoded, IpcWireEnvelope::new(CoreIpcRequest::Status));
}

#[test]
fn session_reset_and_instance_metadata_enforce_clean_wire_shapes() {
    let reset = SessionResetOutcome::Reset {
        session_id: "sess-1".to_owned(),
        reason: SessionResetReason::UserRequested,
    };
    assert_roundtrip(&reset);
    assert_eq!(
        serde_json::to_string(&reset).expect("serialize reset outcome"),
        r#"{"reset":{"session_id":"sess-1","reason":"user_requested"}}"#
    );
    assert_roundtrip(&SessionResetOutcome::ReviewActive);
    assert_roundtrip(&SessionResetOutcome::AgentPermissionActive);
    assert_roundtrip(&SessionResetReason::ProfileChanged);

    let unknown_reset = r#"{"reset":{"session_id":"sess-1","reason":"user_requested","extra":1}}"#;
    assert_eq!(
        serde_json::from_str::<SessionResetOutcome>(unknown_reset)
            .expect("unknown fields on SessionResetOutcome must be ignored"),
        reset
    );

    let instance = sample_instance();
    assert_roundtrip(&instance);
    let unknown_instance = r#"{"pid":1,"nonce":"00000000-0000-0000-0000-000000000000","protocol_version":2,"extra":1}"#;
    assert!(
        serde_json::from_str::<InstanceMetadata>(unknown_instance).is_ok(),
        "unknown fields on InstanceMetadata must be ignored"
    );
}

#[test]
fn control_status_defaults_newer_authority_fields() {
    let legacy = r#"{"state":"ready","session_id":"sess-0","generation_id":0,"scene_revision":0,"observation_id":null,"next_seq":0,"review_id":null}"#;
    let decoded: ControlStatus = serde_json::from_str(legacy).expect("parse legacy status");
    assert_eq!(decoded.state, SessionState::Ready);
    assert_eq!(decoded.execution_epoch, ExecutionEpoch::default());
    assert_eq!(decoded.grant_owner, None);

    let full = sample_status();
    assert_roundtrip(&full);
    let encoded = serde_json::to_string(&full).expect("serialize status");
    assert!(encoded.contains(r#""execution_epoch":4"#));
    assert!(encoded.contains(r#""grant_owner":"cli""#));
}

#[test]
fn command_outcomes_and_state_enums_roundtrip() {
    for outcome in [
        CommandOutcome::Completed,
        CommandOutcome::Planned,
        CommandOutcome::AppliedUnverified,
        CommandOutcome::Cancelled,
        CommandOutcome::Failed,
        CommandOutcome::Stopped,
    ] {
        assert_roundtrip(&outcome);
    }
    assert!(CommandOutcome::Completed.is_success());
    assert!(!CommandOutcome::Planned.is_success());
    assert!(!CommandOutcome::AppliedUnverified.is_success());
    assert!(!CommandOutcome::Stopped.is_success());

    for state in [
        SessionState::Ready,
        SessionState::Listening,
        SessionState::Running,
        SessionState::Paused,
        SessionState::Editing,
        SessionState::Reviewing,
        SessionState::Terminated,
    ] {
        assert_roundtrip(&state);
    }
}

#[test]
fn verdict_rejection_plan_and_receipt_roundtrip() {
    let verdicts = [
        Verdict::Confirmed {
            reason: "changed".to_owned(),
        },
        Verdict::Contradicted {
            reason: "unchanged".to_owned(),
        },
        Verdict::Uncertain {
            reason: "occluded".to_owned(),
        },
    ];
    for verdict in &verdicts {
        assert_roundtrip(verdict);
    }
    assert_eq!(
        serde_json::to_string(&verdicts[0]).expect("serialize verdict"),
        r#"{"confirmed":{"reason":"changed"}}"#
    );

    let rejections = [
        Rejection::Busy(GrantOwner::Voice),
        Rejection::Blocked(SessionState::Paused),
        Rejection::Nack {
            reason: "stale".to_owned(),
            current_generation: 2,
            current_revision: 5,
        },
        Rejection::Failed("timeout".to_owned()),
        Rejection::Invalid("bad target".to_owned()),
    ];
    for rejection in &rejections {
        assert_roundtrip(rejection);
    }
    assert_eq!(
        serde_json::to_string(&rejections[0]).expect("serialize rejection"),
        r#"{"busy":"voice"}"#
    );
    assert_eq!(
        serde_json::to_string(&rejections[1]).expect("serialize rejection"),
        r#"{"blocked":"paused"}"#
    );
    assert_eq!(
        serde_json::to_string(&rejections[2]).expect("serialize rejection"),
        r#"{"nack":{"reason":"stale","current_generation":2,"current_revision":5}}"#
    );

    let plan = Plan {
        observation_id: Some(42),
        planned_steps: Some(3),
        label: Some("Click Save".to_owned()),
    };
    assert_roundtrip(&plan);
    let empty_plan = Plan {
        observation_id: None,
        planned_steps: None,
        label: None,
    };
    assert_eq!(serde_json::to_string(&empty_plan).expect("serialize empty plan"), "{}");
    assert_roundtrip(&empty_plan);

    let receipt = ExecutionReceipt {
        observation_id: 42,
        queued_ms: 3,
        grounding_ms: Some(12),
        execution_ms: 27,
    };
    assert_roundtrip(&receipt);
    let receipt_without_grounding = ExecutionReceipt {
        grounding_ms: None,
        ..receipt
    };
    assert_roundtrip(&receipt_without_grounding);

    let assessments = [
        Assessment::NotRequested,
        Assessment::Evidence(verdicts[1].clone()),
        Assessment::Unavailable("capture timeout".to_owned()),
    ];
    for assessment in &assessments {
        assert_roundtrip(assessment);
    }
    assert_eq!(
        serde_json::to_string(&assessments[0]).expect("serialize assessment"),
        r#""not_requested""#
    );
    assert_eq!(
        serde_json::to_string(&assessments[1]).expect("serialize assessment"),
        r#"{"evidence":{"contradicted":{"reason":"unchanged"}}}"#
    );
    assert_eq!(
        serde_json::to_string(&assessments[2]).expect("serialize assessment"),
        r#"{"unavailable":"capture timeout"}"#
    );

    assert_roundtrip(&ReviewId(9));
    assert_eq!(serde_json::to_string(&ReviewId(9)).expect("serialize review id"), "9");
}

#[test]
fn status_capabilities_default_on_legacy_json_and_msgpack_frames() {
    assert_eq!(EGO_CAPABILITY_V1, "ego.v1");

    // Legacy Status response without the `capabilities` field must still decode cleanly
    // in both JSON and MessagePack (using real binary UUID encoding via a legacy struct).
    #[derive(Serialize)]
    #[serde(rename_all = "snake_case")]
    enum LegacyCoreIpcResponse {
        Status {
            session: ControlStatus,
            coexistence: CoexistencePolicy,
            instance: InstanceMetadata,
        },
    }

    let legacy_wire = LegacyCoreIpcResponse::Status {
        session: sample_status(),
        coexistence: CoexistencePolicy::default(),
        instance: sample_instance(),
    };
    let legacy_json = serde_json::to_string(&legacy_wire).expect("encode legacy status json");
    let from_json: CoreIpcResponse = serde_json::from_str(&legacy_json).expect("decode legacy status json");
    assert_eq!(
        from_json,
        CoreIpcResponse::Status {
            session: sample_status(),
            coexistence: CoexistencePolicy::default(),
            instance: sample_instance(),
            capabilities: ServiceCapabilities::default(),
            route: None,
        }
    );

    let encoded_msgpack = rmp_serde::to_vec_named(&legacy_wire).expect("encode legacy status msgpack");
    let from_msgpack: CoreIpcResponse = rmp_serde::from_slice(&encoded_msgpack).expect("decode legacy status msgpack");
    assert_eq!(from_msgpack, from_json);

    let with_ego = CoreIpcResponse::Status {
        session: sample_status(),
        coexistence: CoexistencePolicy::default(),
        instance: sample_instance(),
        capabilities: ServiceCapabilities {
            ego_v1: true,
            ..ServiceCapabilities::default()
        },
        route: Some(cua_contract::ResidentRouteInfo {
            provider: Some("ollama".to_owned()),
            model: Some("qwen3-vl".to_owned()),
            endpoint: Some("http://127.0.0.1:11434/v1".to_owned()),
            local_only: true,
        }),
    };
    let encoded_ego = serde_json::to_value(&with_ego).expect("serialize status with ego_v1");
    assert_eq!(encoded_ego["status"]["capabilities"]["ego_v1"], true);
    assert_eq!(encoded_ego["status"]["route"]["provider"], "ollama");
    assert_eq!(encoded_ego["status"]["route"]["model"], "qwen3-vl");
    assert_eq!(encoded_ego["status"]["route"]["endpoint"], "http://127.0.0.1:11434/v1");
    assert_eq!(encoded_ego["status"]["route"]["local_only"], true);
    assert_roundtrip(&with_ego);
}

#[test]
fn browser_contract_roundtrips_thin_ego_protocol() {
    assert_eq!(EGO_CAPABILITY_V1, "ego.v1");
    assert_eq!(BROWSER_DEFAULT_TIMEOUT_MS, 120_000);
    assert_eq!(BROWSER_MIN_TIMEOUT_MS, 1_000);
    assert_eq!(BROWSER_MAX_TIMEOUT_MS, 600_000);

    let cmd_id = Uuid::from_u128(0xaaaa_bbbb_cccc_dddd_eeee_ffff_0000_1111);
    let caller = ClientIdentity::new("cua-cli:pid-4242", GrantOwner::Cli, Some(4242));

    for request in [
        BrowserRequest::Status,
        BrowserRequest::Run {
            script: "console.log(await page.snapshot());".to_owned(),
            timeout_ms: Some(30_000),
        },
        BrowserRequest::Run {
            script: "console.log('no timeout');".to_owned(),
            timeout_ms: None,
        },
    ] {
        assert_roundtrip(&request);
    }
    assert_eq!(
        serde_json::to_string(&BrowserRequest::Status).expect("serialize status request"),
        r#"{"kind":"status"}"#
    );
    assert_eq!(
        serde_json::to_string(&BrowserRequest::Run {
            script: "1 + 1".to_owned(),
            timeout_ms: None,
        })
        .expect("serialize run request"),
        r#"{"kind":"run","script":"1 + 1"}"#
    );

    assert_roundtrip(&BrowserCall {
        command_id: cmd_id,
        caller: caller.clone(),
        epoch: ExecutionEpoch(4),
        request: BrowserRequest::Run {
            script: "console.log('上海');".to_owned(),
            timeout_ms: Some(15_000),
        },
    });

    let full_receipt = BrowserReceipt {
        command_id: cmd_id,
        epoch: ExecutionEpoch(4),
        ok: true,
        cancelled: false,
        timed_out: false,
        exit_code: Some(0),
        stdout: "snapshot: 上海".to_owned(),
        stderr: "[ego-browser:notice]".to_owned(),
        screenshots: vec!["C:/tmp/shot.png".to_owned()],
        error: None,
        cli_path: Some("ego-browser".to_owned()),
        cli_version: Some("ego-browser 0.6.4.33".to_owned()),
    };
    assert_roundtrip(&full_receipt);
    let minimal_receipt = BrowserReceipt {
        command_id: cmd_id,
        epoch: ExecutionEpoch(7),
        ok: false,
        cancelled: true,
        ..BrowserReceipt::default()
    };
    assert_roundtrip(&minimal_receipt);
    assert_eq!(
        serde_json::to_string(&minimal_receipt).expect("serialize minimal receipt"),
        format!(
            r#"{{"command_id":"{cmd_id}","epoch":7,"ok":false,"cancelled":true,"timed_out":false,"stdout":"","stderr":"","screenshots":[]}}"#
        )
    );

    // Forward-compatibility: future capabilities fields must not break decoding.
    let future_caps = r#"{"ego_v1":true,"future_cap":true}"#;
    let decoded_caps: ServiceCapabilities =
        serde_json::from_str(future_caps).expect("ignore unknown future capabilities");
    assert!(decoded_caps.ego_v1);
    assert!(!decoded_caps.is_empty());
    assert!(ServiceCapabilities::default().is_empty());
}

#[test]
fn hold_release_actions_and_primitives_roundtrip() {
    let actions = [
        CoreAction::MouseDown {
            target: Some(Target::Point(NormPoint { x: 0.25, y: 0.75 })),
            button: MouseButton::Left,
        },
        CoreAction::MouseDown {
            target: None,
            button: MouseButton::Right,
        },
        CoreAction::MouseUp {
            target: Some(Target::Point(NormPoint { x: 0.5, y: 0.5 })),
            button: MouseButton::Left,
        },
        CoreAction::MouseUp {
            target: None,
            button: MouseButton::Middle,
        },
        CoreAction::KeyDown {
            key: "Shift".to_owned(),
        },
        CoreAction::KeyUp {
            key: "Shift".to_owned(),
        },
        CoreAction::ReleaseAll,
    ];
    for action in &actions {
        assert_roundtrip(action);
    }

    // MouseDown / MouseUp without `target` key on wire must deserialize `target: None`.
    let decoded: CoreAction =
        serde_json::from_str(r#"{"mouse_down":{"button":"left"}}"#).expect("mouse_down without target");
    assert_eq!(
        decoded,
        CoreAction::MouseDown {
            target: None,
            button: MouseButton::Left,
        }
    );
    let release_all_json = serde_json::to_string(&CoreAction::ReleaseAll).expect("serialize release_all");
    assert_eq!(release_all_json, r#""release_all""#);

    let prims = [
        Primitive::KeyDown { key: "b".to_owned() },
        Primitive::KeyUp { key: "b".to_owned() },
    ];
    for prim in &prims {
        assert_roundtrip(prim);
    }
}
