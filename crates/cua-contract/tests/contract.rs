use std::collections::BTreeSet;
use std::time::Duration;

use cua_contract::authority::{
    ClientIdentity, ExecutionEpoch, GrantId, GrantOwner, InputDomain, LeaseToken, ProposalOrigin,
};
use cua_contract::desktop::{Capabilities, InterventionCapability, InterventionSource, MonitorInfo, Rect};
use cua_contract::error::{ContractError, IpcErrorCode};
use cua_contract::ipc::{CoreIpcRequest, IPC_PROTOCOL_VERSION, IpcWireEnvelope};
use cua_contract::policy::{ActionPacing, CoexistencePolicy, ExecutionMode, OperationMode};
use uuid::Uuid;

#[test]
fn coexist_policy_defaults_to_preferred_without_auto_yield() {
    let policy = CoexistencePolicy::default();
    assert_eq!(policy.operation_mode, OperationMode::Preferred);
    assert!(!policy.auto_yield);
    assert_eq!(policy.deadband_px, 48);
    assert_eq!(policy.effective_deadband_px(), 0);
    assert!(!policy.is_background_strict());
    assert_eq!(
        serde_json::to_string(&policy).expect("serialize policy"),
        r#"{"operation_mode":"preferred","auto_yield":false,"deadband_px":48}"#
    );
}

#[test]
fn coexist_policy_empty_object_deserializes_to_default() {
    let policy: CoexistencePolicy = serde_json::from_str("{}").expect("empty object");
    assert_eq!(policy, CoexistencePolicy::default());
    assert_eq!(policy.effective_deadband_px(), 0);
}

#[test]
fn coexist_policy_effective_deadband_tracks_auto_yield_only() {
    let manual = CoexistencePolicy {
        operation_mode: OperationMode::Preferred,
        auto_yield: false,
        deadband_px: 48,
    };
    assert_eq!(manual.effective_deadband_px(), 0);

    let yielding = CoexistencePolicy {
        auto_yield: true,
        ..manual
    };
    assert_eq!(yielding.effective_deadband_px(), 48);

    let yielding_default_band = CoexistencePolicy {
        auto_yield: true,
        ..CoexistencePolicy::default()
    };
    assert_eq!(yielding_default_band.effective_deadband_px(), 48);

    // Explicitly configuring `deadband_px = 0` disables deadband filtering cleanly.
    let zero_band: CoexistencePolicy =
        serde_json::from_str(r#"{"auto_yield":true,"deadband_px":0}"#)
            .expect("parse zero deadband");
    assert_eq!(zero_band.deadband_px, 0);
    assert_eq!(zero_band.effective_deadband_px(), 0);

    let parsed: CoexistencePolicy = serde_json::from_str(r#"{"operation_mode":"background_strict","auto_yield":true}"#)
        .expect("parse partial policy");
    assert_eq!(parsed.operation_mode, OperationMode::BackgroundStrict);
    assert!(parsed.is_background_strict());
    assert_eq!(parsed.deadband_px, 48);
    assert_eq!(parsed.effective_deadband_px(), 48);
}

#[test]
fn coexist_policy_is_background_strict_only_for_background_strict() {
    assert!(
        CoexistencePolicy {
            operation_mode: OperationMode::BackgroundStrict,
            ..CoexistencePolicy::default()
        }
        .is_background_strict()
    );
    for mode in [
        OperationMode::Preferred,
        OperationMode::Foreground,
        OperationMode::Isolated,
    ] {
        assert!(
            !CoexistencePolicy {
                operation_mode: mode,
                ..CoexistencePolicy::default()
            }
            .is_background_strict()
        );
    }
}

#[test]
fn coexist_policy_ignores_unknown_fields_and_rejects_unknown_modes() {
    let unknown = r#"{"operation_mode":"preferred","auto_yield":false,"deadband_px":25,"preset":"legacy","future_flag":true}"#;
    let parsed: CoexistencePolicy =
        serde_json::from_str(unknown).expect("unknown fields must be ignored for forward/backward compatibility");
    assert_eq!(parsed.operation_mode, OperationMode::Preferred);
    assert!(!parsed.auto_yield);
    assert_eq!(parsed.deadband_px, 25);

    let bad_mode = r#"{"operation_mode":"aggressive"}"#;
    assert!(serde_json::from_str::<CoexistencePolicy>(bad_mode).is_err());
}

#[test]
fn settings_types_ignore_unknown_fields_without_crashing() {
    let media_patch: cua_contract::MediaPatch = serde_json::from_str(
        r#"{"max_edge":1920,"legacy_sharpen":true,"future_knob":"v2"}"#,
    )
    .expect("MediaPatch must ignore unknown fields");
    assert_eq!(media_patch.max_edge, Some(1920));

    let media_transform: cua_contract::MediaTransformConfig = serde_json::from_str(
        r#"{"max_edge_px":2560,"unknown_codec":"avif","channel_overrides":{"web":{"max_edge_px":1280,"extra":1}}}"#,
    )
    .expect("MediaTransformConfig and MediaTransformOverrides must ignore unknown fields");
    assert_eq!(media_transform.max_edge_px, 2560);
    assert_eq!(
        media_transform
            .channel_overrides
            .get("web")
            .and_then(|o| o.max_edge_px),
        Some(1280)
    );

    let a11y_patch: cua_contract::A11yPatch = serde_json::from_str(
        r#"{"max_depth":8,"future_filter":false}"#,
    )
    .expect("A11yPatch must ignore unknown fields");
    assert_eq!(a11y_patch.max_depth, Some(8));

    let channel_override: cua_contract::ChannelOverride = serde_json::from_str(
        r#"{"media":{"max_edge":1080,"future_media":1},"a11y":{"max_nodes":128,"future_a11y":2},"unknown_section":{"a":1}}"#,
    )
    .expect("ChannelOverride must ignore unknown fields");
    assert_eq!(channel_override.media.max_edge, Some(1080));
    assert_eq!(channel_override.a11y.max_nodes, Some(128));
}

#[test]
fn operation_mode_wire_names() {
    let cases = [
        (OperationMode::Preferred, "preferred"),
        (OperationMode::BackgroundStrict, "background_strict"),
        (OperationMode::Foreground, "foreground"),
        (OperationMode::Isolated, "isolated"),
    ];
    for (mode, wire) in cases {
        assert_eq!(
            serde_json::to_string(&mode).expect("serialize mode"),
            format!("\"{wire}\"")
        );
        assert_eq!(
            serde_json::from_str::<OperationMode>(&format!("\"{wire}\"")).expect("parse mode"),
            mode
        );
    }
}

#[test]
fn execution_mode_ordering_aliases_and_default() {
    assert_eq!(ExecutionMode::default(), ExecutionMode::Standard);
    let ordered = [
        ExecutionMode::Standard,
        ExecutionMode::StepConfirm,
        ExecutionMode::DryRun,
        ExecutionMode::Guide,
    ];
    assert!(ordered.windows(2).all(|pair| pair[0] < pair[1]));

    assert!(ExecutionMode::StepConfirm.is_stricter_than(ExecutionMode::Standard));
    assert!(ExecutionMode::DryRun.is_stricter_than(ExecutionMode::StepConfirm));
    assert!(ExecutionMode::Guide.is_stricter_than(ExecutionMode::DryRun));
    assert!(!ExecutionMode::Standard.is_stricter_than(ExecutionMode::Standard));
    assert!(!ExecutionMode::Standard.is_stricter_than(ExecutionMode::Guide));

    let canonical = [
        (ExecutionMode::Standard, "standard"),
        (ExecutionMode::StepConfirm, "step_confirm"),
        (ExecutionMode::DryRun, "dry_run"),
        (ExecutionMode::Guide, "guide"),
    ];
    for (mode, wire) in canonical {
        assert_eq!(
            serde_json::to_string(&mode).expect("serialize execution mode"),
            format!("\"{wire}\"")
        );
        assert_eq!(
            serde_json::from_str::<ExecutionMode>(&format!("\"{wire}\"")).expect("parse canonical"),
            mode
        );
    }

    assert_eq!(
        serde_json::from_str::<ExecutionMode>("\"step-confirm\"").expect("parse hyphen alias"),
        ExecutionMode::StepConfirm
    );
    assert_eq!(
        serde_json::from_str::<ExecutionMode>("\"dry-run\"").expect("parse hyphen alias"),
        ExecutionMode::DryRun
    );
}

#[test]
fn action_pacing_default_and_wire_names() {
    assert_eq!(ActionPacing::default(), ActionPacing::Standard);
    let cases = [
        (ActionPacing::Calm, "calm"),
        (ActionPacing::Standard, "standard"),
        (ActionPacing::Fast, "fast"),
    ];
    for (pacing, wire) in cases {
        assert_eq!(
            serde_json::to_string(&pacing).expect("serialize pacing"),
            format!("\"{wire}\"")
        );
        assert_eq!(
            serde_json::from_str::<ActionPacing>(&format!("\"{wire}\"")).expect("parse pacing"),
            pacing
        );
    }
}

#[test]
fn rect_contains_respects_inclusive_bounds_and_negative_origins() {
    let monitor = Rect {
        x: -1920,
        y: -100,
        width: 1920,
        height: 1080,
    };
    assert!(monitor.contains(-1920, -100));
    assert!(monitor.contains(-1000, 0));
    assert!(monitor.contains(-1, 979));
    assert!(!monitor.contains(-1921, -100));
    assert!(!monitor.contains(-1920, -101));
    assert!(!monitor.contains(0, 0));
    assert!(!monitor.contains(-1, 980));

    let small = Rect {
        x: -5,
        y: 3,
        width: 5,
        height: 4,
    };
    assert!(small.contains(-5, 3));
    assert!(small.contains(-1, 6));
    assert!(!small.contains(0, 6));
    assert!(!small.contains(-5, 7));
    assert!(!small.contains(-6, 3));
}

#[test]
fn rect_contains_rejects_every_point_when_degenerate() {
    let zero_width = Rect {
        x: 10,
        y: 10,
        width: 0,
        height: 5,
    };
    assert!(!zero_width.contains(10, 10));
    let zero_height = Rect {
        x: 10,
        y: 10,
        width: 5,
        height: 0,
    };
    assert!(!zero_height.contains(10, 10));
    let empty = Rect {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    };
    assert!(!empty.contains(0, 0));
}

#[test]
fn monitor_info_keeps_physical_origin_and_local_logical_bounds() {
    let mixed_dpi = MonitorInfo {
        id: "monitor-2".to_owned(),
        bounds: Rect {
            x: -2560,
            y: -200,
            width: 2560,
            height: 1440,
        },
        scale_factor: 1.5,
        primary: false,
        work_area: None,
    };
    assert_eq!(mixed_dpi.virtual_origin(), (-2560, -200));
    assert_eq!(
        mixed_dpi.logical_bounds(),
        Rect {
            x: 0,
            y: 0,
            width: 1707,
            height: 960,
        }
    );

    let ret = MonitorInfo {
        bounds: Rect {
            x: 3840,
            y: 0,
            width: 3840,
            height: 2160,
        },
        scale_factor: 2.0,
        ..mixed_dpi
    };
    assert_eq!(ret.virtual_origin(), (3840, 0));
    assert_eq!(
        ret.logical_bounds(),
        Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }
    );

    let tiny = MonitorInfo {
        bounds: Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
        scale_factor: 3.0,
        primary: true,
        work_area: None,
        ..ret
    };
    assert_eq!(
        tiny.logical_bounds(),
        Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        }
    );
}

#[test]
fn capabilities_default_omits_optional_intervention() {
    let defaults = Capabilities::default();
    assert!(!defaults.capture);
    assert!(!defaults.capture_exclusion);
    assert!(!defaults.input_injection);
    assert!(!defaults.physical_input_monitoring);
    assert!(!defaults.keyboard_confirmation);
    assert!(defaults.intervention.is_none());

    let json = serde_json::to_string(&defaults).expect("serialize capabilities");
    assert_eq!(
        json,
        r#"{"capture":false,"capture_exclusion":false,"input_injection":false,"physical_input_monitoring":false,"keyboard_confirmation":false}"#
    );
    let decoded: Capabilities = serde_json::from_str(&json).expect("parse capabilities");
    assert_eq!(decoded, defaults);

    let with_intervention = Capabilities {
        capture: true,
        input_injection: true,
        physical_input_monitoring: true,
        keyboard_confirmation: true,
        intervention: Some(InterventionCapability {
            source: InterventionSource::Win32LowLevelHook,
            relinquishment_bound: Duration::from_millis(350),
        }),
        ..Capabilities::default()
    };
    let encoded = serde_json::to_string(&with_intervention).expect("serialize interruption");
    assert!(encoded.contains(r#""source":"Win32LowLevelHook""#));
    assert!(encoded.contains(r#""relinquishment_bound":{"secs":0,"nanos":350000000}"#));
    let decoded: Capabilities = serde_json::from_str(&encoded).expect("parse interruption");
    assert_eq!(decoded, with_intervention);
}

#[test]
fn intervention_source_keeps_desksive_wire_names() {
    let cases = [
        (InterventionSource::XInput2, "XInput2"),
        (InterventionSource::Win32LowLevelHook, "Win32LowLevelHook"),
        (InterventionSource::QuartzEventTap, "QuartzEventTap"),
        (InterventionSource::Fake, "Fake"),
    ];
    for (source, wire) in cases {
        assert_eq!(
            serde_json::to_string(&source).expect("serialize source"),
            format!("\"{wire}\"")
        );
        assert_eq!(
            serde_json::from_str::<InterventionSource>(&format!("\"{wire}\"")).expect("parse"),
            source
        );
    }
}

#[test]
fn client_identity_rejects_blank_client_ids() {
    assert!(!ClientIdentity::new("", GrantOwner::Cli, None).is_valid());
    assert!(!ClientIdentity::new("   ", GrantOwner::Cli, Some(1)).is_valid());
    assert!(!ClientIdentity::new("\t\n", GrantOwner::Mcp, None).is_valid());
    assert!(!ClientIdentity::new("\u{00a0}", GrantOwner::Voice, None).is_valid());

    assert!(ClientIdentity::new("cua-kiki-bridge:pid-123", GrantOwner::Mcp, Some(123)).is_valid());
    assert!(ClientIdentity::new("cli-session", GrantOwner::Cli, None).is_valid());
    assert!(ClientIdentity::new(" padded ", GrantOwner::Tui, None).is_valid());

    let identity = ClientIdentity::new("bridge-7", GrantOwner::Voice, Some(7));
    assert_eq!(identity.client_id, "bridge-7");
    assert_eq!(identity.owner, GrantOwner::Voice);
    assert_eq!(identity.pid, Some(7));

    let without_pid = ClientIdentity::new("bridge-8", GrantOwner::Uplink, None);
    assert_eq!(
        serde_json::to_string(&without_pid).expect("serialize identity"),
        r#"{"client_id":"bridge-8","owner":"uplink"}"#
    );
}

#[test]
fn grant_owner_exposes_exactly_five_compatible_variants() {
    let owners = [
        (GrantOwner::Voice, "voice"),
        (GrantOwner::Cli, "cli"),
        (GrantOwner::Tui, "tui"),
        (GrantOwner::Mcp, "mcp"),
        (GrantOwner::Uplink, "uplink"),
    ];
    assert_eq!(owners.len(), 5);
    for (owner, wire) in owners {
        assert_eq!(
            serde_json::to_string(&owner).expect("serialize owner"),
            format!("\"{wire}\"")
        );
        assert_eq!(
            serde_json::from_str::<GrantOwner>(&format!("\"{wire}\"")).expect("parse owner"),
            owner
        );
    }
}

#[test]
fn input_domain_lock_key_is_deterministic_and_filesystem_safe() {
    assert_eq!(InputDomain::LOCAL_DESKTOP, "local:desktop");
    let local = InputDomain::local_desktop();
    assert_eq!(local.as_str(), "local:desktop");
    assert_eq!(local, InputDomain::new("local:desktop"));

    let key = local.lock_key();
    assert_eq!(key, "cua-domain-local%3adesktop");
    assert_eq!(key, local.lock_key());
    assert_eq!(key, InputDomain::new("local:desktop").lock_key());
    assert_eq!(key, InputDomain::new(InputDomain::LOCAL_DESKTOP).lock_key());
    assert_ne!(
        key,
        InputDomain::new("  local:desktop\t").lock_key(),
        "whitespace padding is a distinct domain string"
    );

    for domain in [
        "local:desktop",
        "local:window:12345",
        "seat:child-0",
        "remote:rdp:host.example:3389",
        "",
        "   ",
        "a/b\\c",
        "con",
        "CON",
        "trailing.",
        "with space",
        "unicode:桌面",
    ] {
        let key = InputDomain::new(domain).lock_key();
        assert!(key.starts_with("cua-domain-"));
        assert!(
            key.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '%' | '-' | '_')),
            "unsafe character in lock key for {domain:?}: {key}"
        );
        assert!(!key.ends_with('.'));
        assert!(!key.ends_with(' '));
        assert_eq!(key, InputDomain::new(domain).lock_key());
    }
}

#[test]
fn input_domain_lock_key_distinguishes_distinct_domains() {
    let domains = [
        "local:desktop",
        "local/window:1",
        "local_window:1",
        "local%3Adesktop",
        "local desktop",
        "local-Desktop",
        "LOCAL:DESKTOP",
        "local:desktop ",
        "",
        " ",
        "seat:child-0",
        "seat:child-1",
        "remote:rdp:host-a",
        "remote:rdp:host-b",
        "a:b",
        "a/b",
        "a_b",
    ];
    let mut keys = BTreeSet::new();
    for domain in domains {
        let key = InputDomain::new(domain).lock_key();
        assert!(keys.insert(key.clone()), "lock key collision for {domain:?}: {key}");
    }
    assert_eq!(keys.len(), domains.len());
    assert_eq!(
        InputDomain::new("local:desktop").lock_key(),
        "cua-domain-local%3adesktop"
    );
    assert_eq!(InputDomain::new("a/b").lock_key(), "cua-domain-a%2fb");
}

#[test]
fn epoch_and_grant_id_have_scalar_wire_forms_and_ordering() {
    assert_eq!(ExecutionEpoch::default(), ExecutionEpoch(0));
    assert!(ExecutionEpoch(1) < ExecutionEpoch(2));
    assert_eq!(serde_json::to_string(&ExecutionEpoch(9)).expect("serialize epoch"), "9");
    assert_eq!(
        serde_json::from_str::<ExecutionEpoch>("9").expect("parse epoch"),
        ExecutionEpoch(9)
    );
    assert_eq!(serde_json::to_string(&GrantId(42)).expect("serialize grant"), "42");
    assert_eq!(serde_json::from_str::<GrantId>("42").expect("parse grant"), GrantId(42));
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

#[test]
fn lease_token_json_skips_absent_ttl_and_keeps_all_identity_fields() {
    let without_ttl = sample_lease(None);
    assert_eq!(
        serde_json::to_string(&without_ttl).expect("serialize lease"),
        r#"{"lease_id":7,"holder":{"client_id":"cua-cli:pid-4242","owner":"cli","pid":4242},"domain":"local:desktop","service_instance_id":"12345678-9abc-def0-1122-334455667788","epoch":3}"#
    );
    let with_ttl = sample_lease(Some(1500));
    assert_eq!(
        serde_json::to_string(&with_ttl).expect("serialize lease"),
        r#"{"lease_id":7,"holder":{"client_id":"cua-cli:pid-4242","owner":"cli","pid":4242},"domain":"local:desktop","service_instance_id":"12345678-9abc-def0-1122-334455667788","epoch":3,"ttl_ms":1500}"#
    );
    let parsed: LeaseToken = serde_json::from_str(
        r#"{"lease_id":7,"holder":{"client_id":"cua-cli:pid-4242","owner":"cli","pid":4242},"domain":"local:desktop","service_instance_id":"12345678-9abc-def0-1122-334455667788","epoch":3}"#,
    )
    .expect("parse lease without ttl");
    assert_eq!(parsed, without_ttl);
}

#[test]
fn proposal_origin_omits_absent_lease() {
    let origin = ProposalOrigin {
        session_id: "sess-1".to_owned(),
        epoch: ExecutionEpoch(3),
        generation_id: 2,
        turn_id: 9,
        lease: None,
    };
    assert_eq!(
        serde_json::to_string(&origin).expect("serialize origin"),
        r#"{"session_id":"sess-1","epoch":3,"generation_id":2,"turn_id":9}"#
    );
    let with_lease = ProposalOrigin {
        lease: Some(sample_lease(Some(500))),
        ..origin.clone()
    };
    let encoded = serde_json::to_string(&with_lease).expect("serialize origin with lease");
    let decoded: ProposalOrigin = serde_json::from_str(&encoded).expect("parse origin");
    assert_eq!(decoded, with_lease);
    assert!(encoded.contains(r#""ttl_ms":500"#));
}

const ALL_ERROR_CODES: [IpcErrorCode; 17] = [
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
];

#[test]
fn ipc_error_code_display_matches_wire_name() {
    for code in ALL_ERROR_CODES {
        let wire = format!("\"{}\"", code.as_str());
        assert_eq!(serde_json::to_string(&code).expect("serialize error code"), wire);
        assert_eq!(code.to_string(), code.as_str());
        assert_eq!(
            serde_json::from_str::<IpcErrorCode>(&wire).expect("parse error code"),
            code
        );
    }
    assert_eq!(IpcErrorCode::Busy.as_str(), "busy");
    assert_eq!(IpcErrorCode::HumanTakeoverActive.as_str(), "human_takeover_active");
    assert_eq!(IpcErrorCode::UipiElevatedWindow.as_str(), "uipi_elevated_window");
    assert_eq!(
        IpcErrorCode::BackgroundStrictDenied.as_str(),
        "background_strict_denied"
    );
}

#[test]
fn contract_error_maps_to_wire_error_codes() {
    let mismatch = ContractError::ProtocolMismatch { expected: 2, actual: 1 };
    assert_eq!(mismatch.to_string(), "protocol version mismatch: expected 2, got 1");
    assert_eq!(mismatch.code(), IpcErrorCode::ProtocolMismatch);
    assert_eq!(
        ContractError::InvalidRequest("bad field".to_owned()).code(),
        IpcErrorCode::InvalidRequest
    );
    assert_eq!(
        ContractError::InvalidLease("expired".to_owned()).code(),
        IpcErrorCode::LeaseInvalid
    );
    assert_eq!(
        ContractError::InvalidData("truncated".to_owned()).code(),
        IpcErrorCode::InvalidData
    );
    assert_eq!(
        ContractError::Serialization("eof".to_owned()).code(),
        IpcErrorCode::InvalidData
    );
    let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(mismatch);
    assert!(boxed.to_string().contains("protocol version mismatch"));
}

#[test]
fn wire_envelope_builds_with_current_version_and_rejects_others() {
    assert_eq!(IPC_PROTOCOL_VERSION, 2);
    let envelope = IpcWireEnvelope::new(CoreIpcRequest::Status);
    assert_eq!(envelope.protocol_version, IPC_PROTOCOL_VERSION);
    assert!(envelope.verify_version().is_ok());

    let old = IpcWireEnvelope {
        protocol_version: 1,
        request: CoreIpcRequest::Status,
    };
    assert_eq!(
        old.verify_version(),
        Err(ContractError::ProtocolMismatch { expected: 2, actual: 1 })
    );

    let future = IpcWireEnvelope {
        protocol_version: 3,
        request: CoreIpcRequest::Shutdown,
    };
    assert_eq!(
        future.verify_version(),
        Err(ContractError::ProtocolMismatch { expected: 2, actual: 3 })
    );
}
