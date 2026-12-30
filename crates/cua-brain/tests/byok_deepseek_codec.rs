//! Falsifiable coverage for Squad C1 (`cua-brain` native desktop canonical
//! schemas, tolerant ingress codec, and compact model-facing receipt
//! projections) per `DEEPSEEK_TOOL_PROMPT_AND_UX_DESIGN_63A.md` §1.2/§1.3/§1.5/§3.1.

use cua_brain::codec::{
    self, NATIVE_DESKTOP_TOOL_NAMES, NativeBatchDecodeError, Norm1000Rect, ResolvedCoordUnit,
    compact_batch_error_json, compact_direct_outcome_json, decode_native_desktop_act,
    decode_native_desktop_observe, decode_native_direct_call, is_native_desktop_tool,
    native_desktop_declarations,
};
use divekit_contract::{
    BatchCleanup, CoreAction, DesktopDirect, DesktopDirectCapabilities, DesktopDirectOutcome,
    DirectActionError, DirectEvidenceItem, DirectWindowInfo, ExecutionEpoch, HeldInputs, ImageFormat,
    MAX_BATCH_STEPS, MouseButton, NormPoint, ObservationMeta, Rect, ServiceCapabilities, SettleOutcome,
    Target, ViewGeometry, WindowStateAction,
};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn meta_with_geometry(geometry: ViewGeometry) -> ObservationMeta {
    ObservationMeta {
        observation_id: 7,
        session_id: "test-session".into(),
        generation_id: 1,
        execution_epoch: ExecutionEpoch(1),
        scene_revision: 0,
        monitor_id: None,
        topology_hash: 0,
        geometry,
        format: ImageFormat::Jpeg,
        monitors: Vec::new(),
        active_window: None,
        pointer: None,
        source_digest: None,
        same_frame_zoom_available: true,
        derived_from_source: false,
        accessibility: None,
        sampled_pixel_hash: None,
    }
}

fn full_meta(source: Rect, image: (u32, u32)) -> ObservationMeta {
    meta_with_geometry(ViewGeometry {
        source_bounds: source,
        roi: source,
        image_width: image.0,
        image_height: image.1,
        content_rect: None,
    })
}

fn zoom_meta(source: Rect, roi: Rect, image: (u32, u32)) -> ObservationMeta {
    meta_with_geometry(ViewGeometry {
        source_bounds: source,
        roi,
        image_width: image.0,
        image_height: image.1,
        content_rect: None,
    })
}

fn hd_full() -> ObservationMeta {
    full_meta(
        Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        (1920, 1080),
    )
}

fn neg4k_bounds() -> Rect {
    Rect {
        x: -3840,
        y: 0,
        width: 3840,
        height: 2160,
    }
}

fn neg4k_full() -> ObservationMeta {
    full_meta(neg4k_bounds(), (1920, 1080))
}

fn neg4k_zoom() -> ObservationMeta {
    zoom_meta(
        neg4k_bounds(),
        Rect {
            x: -3840,
            y: 1080,
            width: 384,
            height: 540,
        },
        (384, 540),
    )
}

fn service_caps_all() -> ServiceCapabilities {
    ServiceCapabilities {
        ego_v1: false,
        desktop_batch: true,
        observe_view: true,
    }
}

fn direct_caps_all() -> DesktopDirectCapabilities {
    DesktopDirectCapabilities {
        launch_app: true,
        open_url: true,
        list_windows: true,
        focus_window: true,
        set_window_state: true,
        set_window_bounds: true,
        ui_press: true,
        ui_set: true,
        ui_focus: true,
        cursor_composition: true,
        adaptive_settle: true,
    }
}

fn decode_hd(args: &Value) -> Result<codec::DecodedNativeActBatch, NativeBatchDecodeError> {
    decode_native_desktop_act(args, &hd_full(), None)
}

fn decode_hd_err(args: &Value) -> NativeBatchDecodeError {
    match decode_hd(args) {
        Ok(batch) => panic!("expected decode failure for {args}, got {batch:?}"),
        Err(error) => error,
    }
}

fn decode_one(args: &Value) -> codec::DecodedActStep {
    let batch = decode_hd(args).unwrap_or_else(|error| panic!("decode failed for {args}: {error:?}"));
    assert_eq!(batch.steps.len(), 1, "expected single-step batch for {args}");
    batch.steps.into_iter().next().expect("one step")
}

fn assert_valid_object_schema(parameters: &Value, context: &str) {
    assert_eq!(parameters["type"], json!("object"), "{context}: type");
    assert_eq!(parameters["additionalProperties"], json!(false), "{context}: additionalProperties");
    let properties = parameters["properties"].as_object().expect("properties object");
    if let Some(required) = parameters.get("required").and_then(Value::as_array) {
        for field in required {
            let name = field.as_str().expect("required string");
            assert!(properties.contains_key(name), "{context}: required '{name}' missing from properties");
        }
    }
}

fn collect_property_keys(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::Object(properties)) = map.get("properties") {
                for key in properties.keys() {
                    out.push(key.clone());
                }
            }
            for child in map.values() {
                collect_property_keys(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_property_keys(item, out);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// 1. Canonical 11 native desktop function schemas (63a §1.2)
// ---------------------------------------------------------------------------

#[test]
fn canonical_native_desktop_declarations_cover_all_eleven_exactly() {
    assert_eq!(
        NATIVE_DESKTOP_TOOL_NAMES,
        [
            "launch_app",
            "open_url",
            "list_windows",
            "focus_window",
            "set_window_state",
            "set_window_bounds",
            "ui_press",
            "ui_set",
            "ui_focus",
            "desktop_observe",
            "desktop_act"
        ]
    );
    assert_eq!(NATIVE_DESKTOP_TOOL_NAMES.len(), 11);
    for name in NATIVE_DESKTOP_TOOL_NAMES {
        assert!(is_native_desktop_tool(name), "{name} must be native desktop");
    }
    for legacy in ["desktop_ui", "desktop_app", "desktop_act_legacy", "ui", "__dive_ui"] {
        assert!(!is_native_desktop_tool(legacy), "{legacy} must not be native desktop");
    }

    let declarations = native_desktop_declarations(service_caps_all(), direct_caps_all());
    let names: Vec<&str> = declarations
        .iter()
        .map(|tool| tool["name"].as_str().expect("name string"))
        .collect();
    assert_eq!(names, NATIVE_DESKTOP_TOOL_NAMES.to_vec());
    assert_eq!(declarations.len(), 11);

    for tool in &declarations {
        let object = tool.as_object().expect("tool object");
        assert_eq!(object.len(), 3, "only name/description/parameters: {tool}");
        assert!(object.contains_key("name") && object.contains_key("description") && object.contains_key("parameters"));
        let parameters = &tool["parameters"];
        assert_valid_object_schema(parameters, tool["name"].as_str().unwrap_or("<none>"));
    }

    // Exact canonical transcriptions (63a §1.2 line-for-line).
    let by_name = |name: &str| -> &Value {
        declarations
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("missing declaration {name}"))
    };
    assert_eq!(
        by_name("launch_app"),
        &json!({
            "name": "launch_app",
            "description": "按应用名或本机可执行文件启动并前置。已有窗口先复用，启动中勿重开。",
            "parameters": {
                "type": "object",
                "properties": {"app": {"type": "string", "minLength": 1}},
                "required": ["app"],
                "additionalProperties": false
            }
        })
    );
    assert_eq!(
        by_name("open_url"),
        &json!({
            "name": "open_url",
            "description": "用本机默认浏览器打开完整 HTTP(S) 网址。",
            "parameters": {
                "type": "object",
                "properties": {"url": {"type": "string", "format": "uri", "pattern": "^[Hh][Tt][Tt][Pp][Ss]?://"}},
                "required": ["url"],
                "additionalProperties": false
            }
        })
    );
    assert_eq!(
        by_name("list_windows"),
        &json!({
            "name": "list_windows",
            "description": "列可见或最小化窗口。按应用名或标题查找，不切焦点。",
            "parameters": {
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "additionalProperties": false
            }
        })
    );
    assert_eq!(
        by_name("focus_window"),
        &json!({
            "name": "focus_window",
            "description": "按返回的窗口 ID、应用名或唯一标题激活现有窗口，必要时还原。",
            "parameters": {
                "type": "object",
                "properties": {"window": {"type": "string", "minLength": 1}},
                "required": ["window"],
                "additionalProperties": false
            }
        })
    );
    assert_eq!(
        by_name("set_window_state"),
        &json!({
            "name": "set_window_state",
            "description": "调整已有窗口状态。close 只请求正常关闭，遇到保存对话框先看结果。",
            "parameters": {
                "type": "object",
                "properties": {
                    "window": {"type": "string", "minLength": 1},
                    "state": {"enum": ["minimize", "maximize", "restore", "close"]}
                },
                "required": ["window", "state"],
                "additionalProperties": false
            }
        })
    );
    assert_eq!(
        by_name("set_window_bounds"),
        &json!({
            "name": "set_window_bounds",
            "description": "移动或缩放窗口到指定屏工作区内的千分比矩形。省略 monitor_id 使用该窗所在屏。",
            "parameters": {
                "type": "object",
                "properties": {
                    "window": {"type": "string", "minLength": 1},
                    "monitor_id": {"type": "string", "minLength": 1},
                    "x": {"type": "integer", "minimum": 0, "maximum": 999},
                    "y": {"type": "integer", "minimum": 0, "maximum": 999},
                    "width": {"type": "integer", "minimum": 1, "maximum": 1000},
                    "height": {"type": "integer", "minimum": 1, "maximum": 1000}
                },
                "required": ["window", "x", "y", "width", "height"],
                "additionalProperties": false
            }
        })
    );
    assert_eq!(
        by_name("ui_press"),
        &json!({
            "name": "ui_press",
            "description": "按当前控件表的 element（如 s0000002a:7）或唯一可见文字直接激活。",
            "parameters": {
                "type": "object",
                "properties": {"element": {"type": "string", "minLength": 1}},
                "required": ["element"],
                "additionalProperties": false
            }
        })
    );
    assert_eq!(
        by_name("ui_set"),
        &json!({
            "name": "ui_set",
            "description": "把指定输入控件的整个值替换为 value 并读回；空串清空，不提交。",
            "parameters": {
                "type": "object",
                "properties": {
                    "element": {"type": "string", "minLength": 1},
                    "value": {"type": "string"}
                },
                "required": ["element", "value"],
                "additionalProperties": false
            }
        })
    );
    assert_eq!(
        by_name("ui_focus"),
        &json!({
            "name": "ui_focus",
            "description": "把键盘焦点移至指定控件并核实，不点击或改值。",
            "parameters": {
                "type": "object",
                "properties": {"element": {"type": "string", "minLength": 1}},
                "required": ["element"],
                "additionalProperties": false
            }
        })
    );
    assert_eq!(
        by_name("desktop_observe")["parameters"],
        json!({
            "type": "object",
            "properties": {
                "monitor_id": {"type": "string", "minLength": 1},
                "include_accessibility": {"type": "boolean"},
                "zoom": {
                    "type": "object",
                    "properties": {
                        "x": {"type": "integer", "minimum": 0, "maximum": 999},
                        "y": {"type": "integer", "minimum": 0, "maximum": 999},
                        "width": {"type": "integer", "minimum": 1, "maximum": 1000},
                        "height": {"type": "integer", "minimum": 1, "maximum": 1000}
                    },
                    "required": ["x", "y", "width", "height"],
                    "additionalProperties": false
                }
            },
            "additionalProperties": false
        })
    );
    for tool in &declarations {
        let rendered = tool.to_string();
        assert!(
            !rendered.contains("\"grid\"") && !rendered.contains("\"som\"") && !rendered.contains("\"overlay\""),
            "unrendered overlay modes must not be promised in the model-visible schema: {rendered}"
        );
    }
    assert_eq!(
        by_name("desktop_act")["description"],
        json!("按顺序执行已确定的 steps，批末自动回看。点位默认全图 0..1000；zoom_relative=true 整批按当前裁图 0..1000。连续画线用 stroke 点列，key 如 Enter、Ctrl+N。")
    );
    assert_eq!(
        by_name("desktop_act")["parameters"],
        json!({
            "type": "object",
            "properties": {
                "zoom_relative": {"type": "boolean", "default": false},
                "steps": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "oneOf": [
                            {
                                "type": "object",
                                "properties": {
                                    "op": {"const": "move"},
                                    "x": {"type": "integer", "minimum": 0, "maximum": 1000},
                                    "y": {"type": "integer", "minimum": 0, "maximum": 1000}
                                },
                                "required": ["op", "x", "y"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "op": {"const": "click"},
                                    "x": {"type": "integer", "minimum": 0, "maximum": 1000},
                                    "y": {"type": "integer", "minimum": 0, "maximum": 1000},
                                    "button": {"enum": ["left", "middle", "right"], "default": "left"},
                                    "count": {"type": "integer", "minimum": 1, "maximum": 255, "default": 1},
                                    "target_text": {"type": "string", "minLength": 1}
                                },
                                "required": ["op", "x", "y"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "op": {"enum": ["mouse_down", "mouse_up"]},
                                    "x": {"type": "integer", "minimum": 0, "maximum": 1000},
                                    "y": {"type": "integer", "minimum": 0, "maximum": 1000},
                                    "button": {"enum": ["left", "middle", "right"], "default": "left"}
                                },
                                "required": ["op"],
                                "dependentRequired": {"x": ["y"], "y": ["x"]},
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "op": {"const": "drag"},
                                    "x": {"type": "integer", "minimum": 0, "maximum": 1000},
                                    "y": {"type": "integer", "minimum": 0, "maximum": 1000},
                                    "to_x": {"type": "integer", "minimum": 0, "maximum": 1000},
                                    "to_y": {"type": "integer", "minimum": 0, "maximum": 1000}
                                },
                                "required": ["op", "x", "y", "to_x", "to_y"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "op": {"const": "stroke"},
                                    "points": {
                                        "type": "array",
                                        "minItems": 2,
                                        "items": {
                                            "type": "array",
                                            "minItems": 2,
                                            "maxItems": 2,
                                            "items": {"type": "integer", "minimum": 0, "maximum": 1000}
                                        },
                                        "description": "至少 2 个 [x,y] 顶点，首点按下依次经过各点并在末点抬起"
                                    },
                                    "button": {"enum": ["left", "middle", "right"], "default": "left"}
                                },
                                "required": ["op", "points"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "op": {"const": "scroll"},
                                    "x": {"type": "integer", "minimum": 0, "maximum": 1000},
                                    "y": {"type": "integer", "minimum": 0, "maximum": 1000},
                                    "delta": {
                                        "type": "integer",
                                        "minimum": -20,
                                        "maximum": 20,
                                        "not": {"const": 0},
                                        "description": "滚轮格数，正上负下"
                                    }
                                },
                                "required": ["op", "x", "y", "delta"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "op": {"enum": ["key", "key_down", "key_up"]},
                                    "key": {
                                        "type": "string",
                                        "minLength": 1,
                                        "description": "key 可用 Ctrl+N；按住或松开只写单键"
                                    }
                                },
                                "required": ["op", "key"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "op": {"const": "text"},
                                    "text": {"type": "string", "minLength": 1}
                                },
                                "required": ["op", "text"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {"op": {"const": "release_all"}},
                                "required": ["op"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "op": {"const": "wait_ms"},
                                    "ms": {"type": "integer", "minimum": 0}
                                },
                                "required": ["op", "ms"],
                                "additionalProperties": false
                            }
                        ]
                    }
                }
            },
            "required": ["steps"],
            "additionalProperties": false
        })
    );

    // Every desktop_act oneOf branch is a strict object schema covering the 13
    // canonical ops across 10 branches; upper raw steps count is not hard-capped
    // (runtime transparently chunks across MAX_BATCH_STEPS at the IPC layer).
    let act_params = &by_name("desktop_act")["parameters"];
    assert!(
        act_params["properties"]["steps"].get("maxItems").is_none(),
        "steps schema must not enforce an artificial upper maxItems cap"
    );
    assert_eq!(act_params["properties"]["steps"]["minItems"], json!(1));
    let branches = act_params["properties"]["steps"]["items"]["oneOf"]
        .as_array()
        .expect("oneOf branches");
    assert_eq!(branches.len(), 10);
    let mut ops: Vec<String> = Vec::new();
    for (index, branch) in branches.iter().enumerate() {
        assert_valid_object_schema(branch, &format!("desktop_act.oneOf[{index}]"));
        let op_schema = &branch["properties"]["op"];
        if let Some(const_op) = op_schema.get("const").and_then(Value::as_str) {
            ops.push(const_op.to_owned());
        } else if let Some(enum_ops) = op_schema.get("enum").and_then(Value::as_array) {
            for op in enum_ops {
                ops.push(op.as_str().expect("op string").to_owned());
            }
        } else {
            panic!("branch {index} missing const/enum op");
        }
    }
    ops.sort();
    let mut expected_ops = vec![
        "move",
        "click",
        "mouse_down",
        "mouse_up",
        "drag",
        "stroke",
        "scroll",
        "key",
        "key_down",
        "key_up",
        "text",
        "release_all",
        "wait_ms",
    ];
    expected_ops.sort_unstable();
    assert_eq!(ops, expected_ops);

    // Legacy alias spellings never leak into the model-visible schema.
    let mut property_keys = Vec::new();
    for tool in &declarations {
        collect_property_keys(&tool["parameters"], &mut property_keys);
    }
    let forbidden_properties = [
        "roi",
        "target",
        "from",
        "to",
        "chord",
        "keys",
        "hotkey",
        "kind",
        "actions",
        "clicks",
        "double_click",
        "right_click",
        "loc",
        "zoomRelative",
        "coordinate_mode",
        "coordinateMode",
        "includeAccessibility",
        "window_id",
        "element_token",
        "node_ref",
        "label",
        "virtual",
    ];
    for forbidden in forbidden_properties {
        assert!(
            !property_keys.iter().any(|key| key == forbidden),
            "legacy alias property '{forbidden}' leaked into model-visible schema: {property_keys:?}"
        );
    }
    for tool in &declarations {
        let description = tool["description"].as_str().expect("description");
        let lowered = description.to_ascii_lowercase();
        for forbidden in ["roi", "chord", "hotkey", "target", "window_id", "zoomrelative", "coordinates"] {
            assert!(
                !lowered.contains(forbidden),
                "description for {} mentions legacy/forbidden term '{forbidden}': {description}",
                tool["name"]
            );
        }
    }
}

#[test]
fn native_declarations_filter_strictly_by_actual_capabilities() {
    let empty_service = ServiceCapabilities::default();
    let empty_direct = DesktopDirectCapabilities::default();
    assert!(native_desktop_declarations(empty_service, empty_direct).is_empty());

    // Only direct capabilities enabled: just the nine direct functions.
    let direct_only = native_desktop_declarations(empty_service, direct_caps_all());
    let names: Vec<&str> = direct_only.iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        vec![
            "launch_app",
            "open_url",
            "list_windows",
            "focus_window",
            "set_window_state",
            "set_window_bounds",
            "ui_press",
            "ui_set",
            "ui_focus"
        ]
    );

    // Only service capabilities enabled: just observe/act per flag.
    let observe_only = native_desktop_declarations(
        ServiceCapabilities {
            desktop_batch: false,
            observe_view: true,
            ..Default::default()
        },
        empty_direct,
    );
    assert_eq!(observe_only.len(), 1);
    assert_eq!(observe_only[0]["name"], "desktop_observe");
    let batch_only = native_desktop_declarations(
        ServiceCapabilities {
            desktop_batch: true,
            observe_view: false,
            ..Default::default()
        },
        empty_direct,
    );
    assert_eq!(batch_only.len(), 1);
    assert_eq!(batch_only[0]["name"], "desktop_act");

    // Individual direct flags are honored independently.
    let launch_and_set = DesktopDirectCapabilities {
        launch_app: true,
        ui_set: true,
        ..Default::default()
    };
    let partial = native_desktop_declarations(empty_service, launch_and_set);
    let names: Vec<&str> = partial.iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["launch_app", "ui_set"]);

    for flag in 0..9 {
        let mut caps = DesktopDirectCapabilities::default();
        let expected = match flag {
            0 => {
                caps.launch_app = true;
                "launch_app"
            }
            1 => {
                caps.open_url = true;
                "open_url"
            }
            2 => {
                caps.list_windows = true;
                "list_windows"
            }
            3 => {
                caps.focus_window = true;
                "focus_window"
            }
            4 => {
                caps.set_window_state = true;
                "set_window_state"
            }
            5 => {
                caps.set_window_bounds = true;
                "set_window_bounds"
            }
            6 => {
                caps.ui_press = true;
                "ui_press"
            }
            7 => {
                caps.ui_set = true;
                "ui_set"
            }
            _ => {
                caps.ui_focus = true;
                "ui_focus"
            }
        };
        let emitted = native_desktop_declarations(empty_service, caps);
        assert_eq!(emitted.len(), 1, "flag {flag}");
        assert_eq!(emitted[0]["name"], expected, "flag {flag}");
    }

    // cursor_composition / adaptive_settle never invent extra tools.
    let extras_only = DesktopDirectCapabilities {
        cursor_composition: true,
        adaptive_settle: true,
        ..Default::default()
    };
    assert!(native_desktop_declarations(empty_service, extras_only).is_empty());
}

// ---------------------------------------------------------------------------
// 2. Tolerant key / chord aliases (63a §1.3)
// ---------------------------------------------------------------------------

#[test]
fn tolerant_key_and_chord_aliases_normalize_through_keys_module() {
    let expect_chord = |args: Value, expected: &[&str]| {
        let step = decode_one(&args);
        let expected: Vec<String> = expected.iter().map(|key| (*key).to_owned()).collect();
        assert_eq!(step.action, CoreAction::Key { chord: expected }, "args={args}");
        assert_eq!(step.unit, None);
        assert_eq!(step.resolved_physical, None);
        assert_eq!(step.resolved_norm1000, None);
    };

    expect_chord(json!({"steps": [{"op": "key", "key": "ENTER"}]}), &["enter"]);
    expect_chord(json!({"steps": [{"op": "key", "key": ["Ctrl", "N"]}]}), &["ctrl", "n"]);
    expect_chord(json!({"steps": [{"op": "key", "keys": ["Ctrl", "N"]}]}), &["ctrl", "n"]);
    expect_chord(json!({"steps": [{"op": "key", "keys": "Ctrl+N"}]}), &["ctrl", "n"]);
    expect_chord(json!({"steps": [{"op": "key", "chord": "ctrl+n"}]}), &["ctrl", "n"]);
    expect_chord(json!({"steps": [{"op": "key", "chord": ["Ctrl", "N"]}]}), &["ctrl", "n"]);
    expect_chord(json!({"steps": [{"op": "hotkey", "key": "Ctrl+N"}]}), &["ctrl", "n"]);
    expect_chord(json!({"steps": [{"op": "hotkey", "chord": "ctrl+n"}]}), &["ctrl", "n"]);
    expect_chord(json!({"steps": [{"kind": "key", "key": "  Enter  "}]}), &["enter"]);
    // Literal "+" must never split into empty tokens.
    expect_chord(json!({"steps": [{"op": "key", "key": "+"}]}), &["+"]);
    expect_chord(json!({"steps": [{"op": "key", "chord": "+"}]}), &["+"]);
    expect_chord(json!({"steps": [{"op": "key", "key": "ctrl+plus"}]}), &["ctrl", "+"]);
    expect_chord(json!({"steps": [{"op": "key", "key": ["Ctrl", "+"]}]}), &["ctrl", "+"]);
    expect_chord(json!({"steps": [{"op": "key", "key": ["+"]}]}), &["+"]);
    expect_chord(json!({"steps": [{"op": "key", "key": "Control_L+Shift+T"}]}), &["ctrl", "shift", "t"]);
    // Equal alias + canonical dedupe after normalization.
    expect_chord(
        json!({"steps": [{"op": "key", "key": "Ctrl+N", "chord": "ctrl+n", "keys": ["Control_L", "n"]}]}),
        &["ctrl", "n"],
    );

    // Single-key key_down / key_up.
    let down = decode_one(&json!({"steps": [{"op": "key_down", "key": "Alt"}]}));
    assert_eq!(down.action, CoreAction::KeyDown { key: "alt".into() });
    let up = decode_one(&json!({"steps": [{"op": "key_up", "key": ["Shift"]}]}));
    assert_eq!(up.action, CoreAction::KeyUp { key: "shift".into() });
    let plus_down = decode_one(&json!({"steps": [{"op": "key_down", "key": "+"}]}));
    assert_eq!(plus_down.action, CoreAction::KeyDown { key: "+".into() });
    let chord_down = decode_one(&json!({"steps": [{"op": "key_down", "chord": "plus"}]}));
    assert_eq!(chord_down.action, CoreAction::KeyDown { key: "+".into() });

    // Multi-key chords are rejected for key_down/key_up with a pointer to op:"key".
    for op in ["key_down", "key_up"] {
        for payload in [
            json!({"steps": [{"op": op, "key": "Ctrl+N"}]}),
            json!({"steps": [{"op": op, "key": ["Ctrl", "N"]}]}),
            json!({"steps": [{"op": op, "chord": "ctrl+shift+t"}]}),
        ] {
            let error = decode_hd_err(&payload);
            assert_eq!(error.code, "multi_key_down_up", "{payload} -> {error:?}");
            assert_eq!(error.field.as_deref(), Some("key"), "{payload}");
            assert!(error.hint.contains("op:\"key\""), "{payload} -> {}", error.hint);
            assert!(!error.example.is_null());
            assert!(decode_hd(&error.example).is_ok(), "example must decode: {}", error.example);
        }
    }

    // Conflict between alias and canonical is rejected, never silently resolved.
    let conflict = decode_hd_err(&json!({"steps": [{"op": "key", "key": "Ctrl+N", "chord": "Ctrl+C"}]}));
    assert_eq!(conflict.code, "conflicting_fields");
    assert_eq!(conflict.failed_index, 0);
    assert_eq!(conflict.field.as_deref(), Some("chord"));
    assert!(decode_hd(&conflict.example).is_ok());

    // Invalid keys fail cleanly with a valid example.
    for bad in [
        json!({"steps": [{"op": "key", "key": "NotAKey"}]}),
        json!({"steps": [{"op": "key", "key": ""}]}),
        json!({"steps": [{"op": "key", "key": []}]}),
        json!({"steps": [{"op": "key", "key": 5}]}),
        json!({"steps": [{"op": "key", "key": "Ctrl++"}]}),
    ] {
        let error = decode_hd_err(&bad);
        assert_eq!(error.code, "invalid_key", "{bad} -> {error:?}");
        assert_eq!(error.field.as_deref(), Some("key"), "{bad} -> {error:?}");
        assert!(!error.hint.is_empty());
        assert!(decode_hd(&error.example).is_ok(), "example must decode: {}", error.example);
    }
    let missing = decode_hd_err(&json!({"steps": [{"op": "key"}]}));
    assert_eq!(missing.code, "missing_field");
    assert_eq!(missing.field.as_deref(), Some("key"));
}

// ---------------------------------------------------------------------------
// 3. Tolerant op / field aliases and strict rejection of typos (63a §1.3)
// ---------------------------------------------------------------------------

#[test]
fn tolerant_step_aliases_and_typo_rejection() {
    // `kind` as op alias, equal op+kind dedupe.
    let by_kind = decode_one(&json!({"steps": [{"kind": "click", "x": 10, "y": 20}]}));
    let mapper = hd_full().geometry.mapper().expect("mapper");
    let (px, py) = mapper.norm1000_to_physical(10.0, 20.0).unwrap();
    let expected_norm = mapper.physical_to_source_norm(px, py).unwrap();
    assert_eq!(
        by_kind.action,
        CoreAction::Click {
            target: Target::Point(expected_norm),
            button: MouseButton::Left,
            count: 1
        }
    );
    assert_eq!(by_kind.resolved_physical, Some((px, py)));
    assert_eq!(by_kind.unit, Some(ResolvedCoordUnit::Normalized1000));

    let deduped = decode_one(&json!({"steps": [{"op": "click", "kind": "click", "x": 10, "y": 20}]}));
    assert_eq!(deduped.action, by_kind.action);
    let conflict = decode_hd_err(&json!({"steps": [{"op": "click", "kind": "move", "x": 10, "y": 20}]}));
    assert_eq!(conflict.code, "conflicting_fields");
    assert_eq!(conflict.field.as_deref(), Some("kind"));
    assert_eq!(conflict.failed_index, 0);

    // `actions` as steps alias.
    let actions = decode_hd(&json!({"actions": [{"op": "wait_ms", "ms": 5}, {"op": "release_all"}]})).unwrap();
    assert_eq!(actions.steps.len(), 2);
    assert_eq!(actions.steps[0].action, CoreAction::WaitMs(5));
    assert_eq!(actions.steps[1].action, CoreAction::ReleaseAll);
    // steps + actions identical (even with alias spelling differences) dedupe.
    let both = decode_hd(&json!({
        "steps": [{"op": "click", "x": 500, "y": 500, "clicks": 2}],
        "actions": [{"kind": "click", "loc": [500, 500], "count": 2}]
    }))
    .expect("equal normalized batches dedupe");
    assert_eq!(both.steps.len(), 1);
    // Disagreement is an explicit conflict.
    let both_conflict = decode_hd_err(&json!({
        "steps": [{"op": "click", "x": 500, "y": 500}],
        "actions": [{"op": "click", "x": 100, "y": 100}]
    }));
    assert_eq!(both_conflict.code, "conflicting_fields");
    assert_eq!(both_conflict.field.as_deref(), Some("actions"));
    assert_eq!(both_conflict.failed_index, 0);

    // Single object `{op: ...}` / `{kind: ...}` wraps as a one-item batch.
    let single_op = decode_hd(&json!({"op": "click", "x": 500, "y": 500})).unwrap();
    assert_eq!(single_op.steps.len(), 1);
    assert_eq!(single_op.steps[0].index, 0);
    let single_kind = decode_hd(&json!({"kind": "wait_ms", "ms": 7})).unwrap();
    assert_eq!(single_kind.steps[0].action, CoreAction::WaitMs(7));
    // steps as single object also tolerated.
    let wrapped = decode_hd(&json!({"steps": {"op": "release_all"}})).unwrap();
    assert_eq!(wrapped.steps[0].action, CoreAction::ReleaseAll);

    // `type` -> text with verbatim whitespace / newlines / Unicode.
    let verbatim = "  Leading\tand trailing  \n第二行：南风 A7 🚀\n";
    let typed = decode_one(&json!({"steps": [{"op": "type", "text": verbatim}]}));
    assert_eq!(typed.action, CoreAction::Text(verbatim.to_owned()));
    let typed_text = decode_one(&json!({"steps": [{"op": "text", "text": "  keep  "}]}));
    assert_eq!(typed_text.action, CoreAction::Text("  keep  ".to_owned()));

    // double_click -> click count=2; conflicting count rejected.
    let double = decode_one(&json!({"steps": [{"op": "double_click", "x": 10, "y": 20}]}));
    assert_eq!(
        double.action,
        CoreAction::Click {
            target: Target::Point(expected_norm),
            button: MouseButton::Left,
            count: 2
        }
    );
    let double_ok = decode_one(&json!({"steps": [{"op": "double_click", "x": 10, "y": 20, "count": 2}]}));
    assert_eq!(double_ok.action, by_kind.action.action_with_count(2));
    let double_conflict = decode_hd_err(&json!({"steps": [{"op": "double_click", "x": 10, "y": 20, "count": 3}]}));
    assert_eq!(double_conflict.code, "conflicting_fields");
    assert_eq!(double_conflict.field.as_deref(), Some("count"));
    let double_clicks_conflict = decode_hd_err(&json!({"steps": [{"op": "double_click", "x": 10, "y": 20, "clicks": 1}]}));
    assert_eq!(double_clicks_conflict.code, "conflicting_fields");

    // right_click -> click button=right; conflicting button rejected.
    let right = decode_one(&json!({"steps": [{"op": "right_click", "x": 10, "y": 20}]}));
    assert_eq!(
        right.action,
        CoreAction::Click {
            target: Target::Point(expected_norm),
            button: MouseButton::Right,
            count: 1
        }
    );
    let right_ok = decode_one(&json!({"steps": [{"op": "right_click", "x": 10, "y": 20, "button": "RIGHT"}]}));
    assert_eq!(right_ok.action, right.action);
    let right_conflict = decode_hd_err(&json!({"steps": [{"op": "right_click", "x": 10, "y": 20, "button": "left"}]}));
    assert_eq!(right_conflict.code, "conflicting_fields");
    assert_eq!(right_conflict.field.as_deref(), Some("button"));

    // `clicks` alias for count; equal dedupe, disagreement rejected.
    let clicks = decode_one(&json!({"steps": [{"op": "click", "x": 10, "y": 20, "clicks": 3}]}));
    assert_eq!(clicks.action, by_kind.action.action_with_count(3));
    let clicks_dedupe = decode_one(&json!({"steps": [{"op": "click", "x": 10, "y": 20, "count": 3, "clicks": 3}]}));
    assert_eq!(clicks_dedupe.action, clicks.action);
    let clicks_conflict = decode_hd_err(&json!({"steps": [{"op": "click", "x": 10, "y": 20, "count": 2, "clicks": 3}]}));
    assert_eq!(clicks_conflict.code, "conflicting_fields");
    assert_eq!(clicks_conflict.field.as_deref(), Some("clicks"));

    // Misspelled button or invalid count must NEVER silently default to left single click.
    let typo_button = decode_hd_err(&json!({"steps": [{"op": "click", "x": 10, "y": 20, "buton": "right"}]}));
    assert_eq!(typo_button.code, "unknown_field");
    assert_eq!(typo_button.field.as_deref(), Some("buton"));
    assert!(typo_button.hint.contains("button"));
    for bad_button in [
        json!({"steps": [{"op": "click", "x": 10, "y": 20, "button": "lft"}]}),
        json!({"steps": [{"op": "click", "x": 10, "y": 20, "button": 1}]}),
        json!({"steps": [{"op": "right_click", "x": 10, "y": 20, "buton": "right"}]}),
    ] {
        let error = decode_hd_err(&bad_button);
        assert!(matches!(error.code.as_str(), "invalid_button" | "unknown_field"), "{bad_button} -> {error:?}");
    }
    for bad_count in [
        json!({"steps": [{"op": "click", "x": 10, "y": 20, "count": 0}]}),
        json!({"steps": [{"op": "click", "x": 10, "y": 20, "count": 256}]}),
        json!({"steps": [{"op": "click", "x": 10, "y": 20, "count": 2.5}]}),
        json!({"steps": [{"op": "click", "x": 10, "y": 20, "count": "2"}]}),
        json!({"steps": [{"op": "click", "x": 10, "y": 20, "clicks": 0}]}),
        json!({"steps": [{"op": "click", "x": 10, "y": 20, "clcks": 2}]}),
    ] {
        let error = decode_hd_err(&bad_count);
        assert!(
            matches!(error.code.as_str(), "invalid_count" | "unknown_field"),
            "{bad_count} -> {error:?}"
        );
        assert!(!error.hint.is_empty());
        assert!(decode_hd(&error.example).is_ok());
    }

    // Harmless comment/note/reason fields are ignored; target_text preserved trimmed.
    let commented = decode_one(&json!({
        "steps": [{"op": "click", "x": 10, "y": 20, "target_text": "  保存  ", "comment": "why", "note": "n", "reason": "r"}]
    }));
    assert_eq!(commented.target_text.as_deref(), Some("保存"));
    assert!(commented.action == by_kind.action);
    let empty_target_text = decode_hd_err(&json!({"steps": [{"op": "click", "x": 10, "y": 20, "target_text": "   "}]}));
    assert_eq!(empty_target_text.code, "invalid_field");
    assert_eq!(empty_target_text.field.as_deref(), Some("target_text"));

    // Missing / unknown op errors.
    let missing_op = decode_hd_err(&json!({"steps": [{"x": 1, "y": 2}]}));
    assert_eq!(missing_op.code, "missing_op");
    assert_eq!(missing_op.failed_index, 0);
    assert_eq!(missing_op.field.as_deref(), Some("op"));
    let unknown_op = decode_hd_err(&json!({"steps": [{"op": "teleport", "x": 1, "y": 2}]}));
    assert_eq!(unknown_op.code, "invalid_op");
    assert_eq!(unknown_op.field.as_deref(), Some("op"));
    assert!(decode_hd(&unknown_op.example).is_ok());

    // Text / wait_ms / scroll field validation.
    let empty_text = decode_hd_err(&json!({"steps": [{"op": "text", "text": ""}]}));
    assert_eq!(empty_text.code, "invalid_text");
    assert_eq!(empty_text.field.as_deref(), Some("text"));
    let missing_text = decode_hd_err(&json!({"steps": [{"op": "text"}]}));
    assert_eq!(missing_text.code, "missing_field");
    let negative_wait = decode_hd_err(&json!({"steps": [{"op": "wait_ms", "ms": -1}]}));
    assert_eq!(negative_wait.field.as_deref(), Some("ms"));
    let float_wait = decode_hd_err(&json!({"steps": [{"op": "wait_ms", "ms": 1.5}]}));
    assert_eq!(float_wait.field.as_deref(), Some("ms"));
    let zero_wait = decode_one(&json!({"steps": [{"op": "wait_ms", "ms": 0}]}));
    assert_eq!(zero_wait.action, CoreAction::WaitMs(0));
    for bad_delta in [json!(0), json!(21), json!(-21), json!(1.5), json!("3")] {
        let error = decode_hd_err(&json!({"steps": [{"op": "scroll", "x": 500, "y": 500, "delta": bad_delta}]}));
        assert_eq!(error.code, "invalid_delta", "delta={bad_delta} -> {error:?}");
        assert_eq!(error.field.as_deref(), Some("delta"));
    }
    let ok_scroll = decode_one(&json!({"steps": [{"op": "scroll", "x": 500, "y": 500, "delta": -20}]}));
    assert!(matches!(ok_scroll.action, CoreAction::Scroll { delta: -20, .. }));

    // mouse_down/up: optional paired coordinates; unpaired x without y rejected.
    let in_place_down = decode_one(&json!({"steps": [{"op": "mouse_down"}]}));
    assert_eq!(in_place_down.action, CoreAction::MouseDown { target: None, button: MouseButton::Left });
    assert_eq!(in_place_down.unit, None);
    assert_eq!(in_place_down.resolved_physical, None);
    let paired_up = decode_one(&json!({"steps": [{"op": "mouse_up", "x": 10, "y": 20, "button": "middle"}]}));
    assert_eq!(
        paired_up.action,
        CoreAction::MouseUp { target: Some(Target::Point(expected_norm)), button: MouseButton::Middle }
    );
    assert_eq!(paired_up.unit, Some(ResolvedCoordUnit::Normalized1000));
    let unpaired = decode_hd_err(&json!({"steps": [{"op": "mouse_down", "x": 10}]}));
    assert_eq!(unpaired.code, "unpaired_coordinate");
    assert_eq!(unpaired.field.as_deref(), Some("y"));
}

// ---------------------------------------------------------------------------
// 3b. Harmless annotations vs strict execution-field validation
// ---------------------------------------------------------------------------

#[test]
fn harmless_annotation_fields_are_tolerated_while_execution_typos_still_fail_with_zero_execution() {
    // Step-level annotations never alter execution and are ignored.
    let annotated_step = decode_one(&json!({
        "steps": [{
            "op": "click",
            "x": 500,
            "y": 500,
            "note": "target center",
            "comment": "stable form",
            "reason": "already observed",
            "description": "accept button",
            "label": "OK",
            "thought": "click after dialog loads",
            "explanation": "same frame"
        }]
    }));
    assert!(matches!(annotated_step.action, CoreAction::Click { .. }));

    // Top-level desktop_act annotations are tolerated.
    let annotated_batch = decode_hd(&json!({
        "steps": [{"op": "wait_ms", "ms": 5, "note": "settle"}],
        "note": "batch note",
        "reason": "after observe",
        "description": "wait then proceed",
        "thought": "small pause",
        "explanation": "dialog animation",
        "comment": "retry safe"
    }))
    .expect("annotated batch decodes");
    assert_eq!(annotated_batch.steps[0].action, CoreAction::WaitMs(5));

    // desktop_observe and direct tools tolerate annotations too.
    let observe = decode_native_desktop_observe(&json!({
        "note": "n",
        "reason": "r",
        "description": "d",
        "thought": "t",
        "explanation": "e",
        "label": "l"
    }))
    .expect("annotated observe");
    assert_eq!(observe.zoom, None);
    let list = decode_native_direct_call(
        "list_windows",
        &json!({"query": "Notes", "note": "n", "reason": "r", "thought": "t"}),
    )
    .expect("annotated direct call");
    assert!(matches!(list, DesktopDirect::ListWindows { .. }));

    // Misspelled execution keys still reject the whole batch with executed: 0;
    // annotations never mask them.
    let typos = [
        (
            json!({"steps": [
                {"op": "click", "x": 100, "y": 100, "note": "ok"},
                {"op": "click", "xpos": 10, "y": 20, "note": "typo xpos"}
            ]}),
            "unknown_field",
            Some("xpos"),
            1,
        ),
        (
            json!({"steps": [{"op": "clik", "x": 10, "y": 20, "reason": "typo op"}]}),
            "invalid_op",
            Some("op"),
            0,
        ),
        (
            json!({"steps": [{"op": "click", "x": 10, "y": 20, "buttton": "right", "note": "typo button"}]}),
            "unknown_field",
            Some("buttton"),
            0,
        ),
    ];
    for (payload, expected_code, expected_field, expected_index) in typos {
        let error = decode_hd_err(&payload);
        assert_eq!(error.code, expected_code, "{payload} -> {error:?}");
        assert_eq!(error.field.as_deref(), expected_field, "{payload} -> {error:?}");
        assert_eq!(error.failed_index, expected_index, "{payload} -> {error:?}");
        let receipt = compact_batch_error_json(&error, &HeldInputs::default(), None);
        assert_eq!(receipt["executed"], json!(0), "{payload} -> {receipt}");
        assert_eq!(receipt["state"], json!("not_executed"), "{payload}");
        assert_eq!(receipt["effect"], json!("refused"), "{payload}");
        assert_eq!(receipt["failed_index"], json!(expected_index), "{payload}");
        assert_eq!(receipt["error"]["code"], json!(expected_code), "{payload}");
    }

    // Conflicting execution spellings (flat drag + nested from/to) still fail
    // even when annotations are present.
    let mixed_drag = decode_hd_err(&json!({
        "steps": [{
            "op": "drag",
            "x": 100,
            "y": 100,
            "to_x": 800,
            "to_y": 700,
            "from": {"x": 0.1, "y": 0.1},
            "to": {"x": 0.8, "y": 0.7},
            "note": "mixed"
        }]
    }));
    assert_eq!(mixed_drag.code, "mixed_coordinate_units");
}

// Small helper trait-free convenience to build expected Click with count.
trait ActionCountExt {
    fn action_with_count(&self, count: u8) -> CoreAction;
}

impl ActionCountExt for CoreAction {
    fn action_with_count(&self, count: u8) -> CoreAction {
        match self {
            CoreAction::Click { target, button, .. } => CoreAction::Click {
                target: target.clone(),
                button: *button,
                count,
            },
            other => other.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Coordinate disambiguation (63a §1.3/§3.1)
// ---------------------------------------------------------------------------

#[test]
fn coordinate_disambiguation_matches_63a_rules() {
    let mapper = hd_full().geometry.mapper().expect("mapper");

    // Flat (1,1) is norm1000, not bottom-right.
    let flat_edge = decode_one(&json!({"steps": [{"op": "click", "x": 1, "y": 1}]}));
    assert_eq!(flat_edge.unit, Some(ResolvedCoordUnit::Normalized1000));
    assert_eq!(flat_edge.resolved_physical, Some((2, 1)));
    assert_eq!(flat_edge.resolved_norm1000, Some([1, 1]));
    assert_eq!(
        flat_edge.action,
        CoreAction::Click {
            target: Target::Point(mapper.norm1000_to_source_norm(1.0, 1.0).unwrap()),
            button: MouseButton::Left,
            count: 1
        }
    );

    // Legacy nested target {x:1,y:1} stays bottom-right (norm01).
    let nested_edge = decode_one(&json!({"steps": [{"op": "click", "target": {"x": 1, "y": 1}}]}));
    assert_eq!(nested_edge.unit, Some(ResolvedCoordUnit::Normalized01));
    assert_eq!(nested_edge.resolved_physical, Some((1919, 1079)));
    assert_eq!(nested_edge.resolved_norm1000, Some([1000, 1000]));
    assert_eq!(
        nested_edge.action,
        CoreAction::Click {
            target: Target::Point(NormPoint { x: 1.0, y: 1.0 }),
            button: MouseButton::Left,
            count: 1
        }
    );

    // Flat fractional (0.705, 0.822) keeps legacy fraction semantics (norm01).
    let fractional = decode_one(&json!({"steps": [{"op": "click", "x": 0.705, "y": 0.822}]}));
    assert_eq!(fractional.unit, Some(ResolvedCoordUnit::Normalized01));
    assert_eq!(fractional.resolved_physical, Some((1353, 887)));
    assert_eq!(fractional.resolved_norm1000, Some([705, 822]));
    assert_eq!(
        fractional.resolved_physical,
        Some(mapper.unit_to_physical(0.705, 0.822).unwrap())
    );

    // Legacy nested integers with any axis > 1 parse as norm1000 and report the unit.
    let nested_int = decode_one(&json!({"steps": [{"op": "click", "target": {"x": 14, "y": 720}}]}));
    assert_eq!(nested_int.unit, Some(ResolvedCoordUnit::Normalized1000));
    assert_eq!(nested_int.resolved_physical, Some((27, 777)));
    assert_eq!(nested_int.resolved_norm1000, Some([14, 720]));

    // loc:[x,y] flat integers are norm1000.
    let loc = decode_one(&json!({"steps": [{"op": "move", "loc": [500, 500]}]}));
    assert_eq!(loc.unit, Some(ResolvedCoordUnit::Normalized1000));
    assert_eq!(loc.resolved_physical, Some((960, 540)));
    assert_eq!(loc.resolved_norm1000, Some([500, 500]));
    assert_eq!(
        loc.action,
        CoreAction::Move {
            target: Target::Point(mapper.norm1000_to_source_norm(500.0, 500.0).unwrap())
        }
    );

    // Explicit coordinate_mode / coordinateMode take precedence.
    let explicit_01 = decode_one(&json!({
        "steps": [{"op": "click", "x": 0.5, "y": 0.5}],
        "coordinate_mode": "normalized_01"
    }));
    assert_eq!(explicit_01.unit, Some(ResolvedCoordUnit::Normalized01));
    assert_eq!(explicit_01.resolved_physical, Some((960, 540)));

    let explicit_1000_override = decode_one(&json!({
        "steps": [{"op": "click", "x": 0.5, "y": 0.5, "coordinateMode": "normalized_1000"}]
    }));
    assert_eq!(explicit_1000_override.unit, Some(ResolvedCoordUnit::Normalized1000));
    // norm1000 (0.5, 0.5) is near the top-left corner, proving explicitness beat inference.
    assert_eq!(explicit_1000_override.resolved_physical, Some((1, 1)));

    let image_px = decode_one(&json!({
        "steps": [{"op": "click", "x": 640, "y": 360, "coordinateMode": "image_pixels"}]
    }));
    assert_eq!(image_px.unit, Some(ResolvedCoordUnit::ImagePixels));
    assert_eq!(
        image_px.resolved_physical,
        Some(mapper.image_pixel_to_physical(640.0, 360.0).unwrap())
    );
    assert_eq!(image_px.resolved_physical, Some((640, 360)));
    assert_eq!(
        image_px.action,
        CoreAction::Click {
            target: Target::Point(mapper.image_pixel_to_source_norm(640.0, 360.0).unwrap()),
            button: MouseButton::Left,
            count: 1
        }
    );
    let image_px_out = decode_hd_err(&json!({
        "steps": [{"op": "click", "x": 1920, "y": 360, "coordinateMode": "image_pixels"}]
    }));
    assert_eq!(image_px_out.code, "coordinate_out_of_range");
    assert_eq!(image_px_out.field.as_deref(), Some("x"));
    assert!(image_px_out.hint.contains("0..=1919") || image_px_out.hint.contains("[0, 1919]"), "hint: {}", image_px_out.hint);
    assert!(decode_hd(&image_px_out.example).is_ok());

    let target_px = decode_one(&json!({"steps": [{"op": "move", "loc": [100, 200]}], "coordinate_mode": "target_pixels"}));
    assert_eq!(target_px.unit, Some(ResolvedCoordUnit::TargetPixels));
    assert_eq!(target_px.resolved_physical, Some((100, 200)));
    let fractional_target_px = decode_hd_err(&json!({
        "steps": [{"op": "move", "loc": [100.5, 200]}],
        "coordinate_mode": "target_pixels"
    }));
    assert_eq!(fractional_target_px.code, "invalid_coordinate");

    // Per-step mode overrides top-level mode.
    let per_step_override = decode_one(&json!({
        "steps": [{"op": "move", "x": 640, "y": 360, "coordinate_mode": "image_pixels"}],
        "coordinate_mode": "normalized_1000"
    }));
    assert_eq!(per_step_override.unit, Some(ResolvedCoordUnit::ImagePixels));
    assert_eq!(per_step_override.resolved_physical, Some((640, 360)));

    // Explicit mode is enforced (500 is out of range for normalized_01).
    let precedence_error = decode_hd_err(&json!({
        "steps": [{"op": "click", "x": 500, "y": 500}],
        "coordinate_mode": "normalized_01"
    }));
    assert_eq!(precedence_error.code, "coordinate_out_of_range");
    assert_eq!(precedence_error.field.as_deref(), Some("x"));

    let invalid_mode = decode_hd_err(&json!({
        "steps": [{"op": "click", "x": 500, "y": 500}],
        "coordinateMode": "percent"
    }));
    assert_eq!(invalid_mode.code, "invalid_coordinate_mode");
    assert_eq!(invalid_mode.field.as_deref(), Some("coordinateMode"));
    assert_eq!(invalid_mode.failed_index, 0);

    let mode_conflict = decode_hd_err(&json!({
        "steps": [{"op": "click", "x": 500, "y": 500}],
        "coordinate_mode": "normalized_1000",
        "coordinateMode": "normalized_01"
    }));
    assert_eq!(mode_conflict.code, "conflicting_fields");

    // Alias + canonical coordinates: equal after normalization dedupes, mismatch conflicts.
    let equal_alias = decode_one(&json!({"steps": [{"op": "click", "x": 100, "y": 100, "loc": [100, 100]}]}));
    assert_eq!(equal_alias.resolved_physical, Some(mapper.norm1000_to_physical(100.0, 100.0).unwrap()));
    let cross_unit_equal = decode_one(&json!({"steps": [{"op": "click", "x": 0, "y": 0, "target": {"x": 0, "y": 0}}]}));
    assert_eq!(cross_unit_equal.resolved_physical, Some((0, 0)));
    let alias_conflict = decode_hd_err(&json!({"steps": [{"op": "click", "x": 100, "y": 100, "loc": [200, 200]}]}));
    assert_eq!(alias_conflict.code, "conflicting_fields");
    assert_eq!(alias_conflict.field.as_deref(), Some("loc"));
    let target_conflict = decode_hd_err(&json!({"steps": [{"op": "click", "x": 1, "y": 1, "target": {"x": 0, "y": 0}}]}));
    assert_eq!(target_conflict.code, "conflicting_fields");
    assert_eq!(target_conflict.field.as_deref(), Some("target"));

    // Unpaired / out-of-range / mixed / non-number coordinates carry exact index/field/hint/example.
    let cases: Vec<(Value, &str, Option<&str>, &str)> = vec![
        (json!({"steps": [{"op": "click", "x": 500}]}), "unpaired_coordinate", Some("y"), "成对"),
        (json!({"steps": [{"op": "click", "y": 500}]}), "unpaired_coordinate", Some("x"), "成对"),
        (json!({"steps": [{"op": "click", "x": 1001, "y": 500}]}), "coordinate_out_of_range", Some("x"), "0..1000"),
        (json!({"steps": [{"op": "click", "x": -1, "y": 0}]}), "coordinate_out_of_range", Some("x"), "0..1000"),
        (json!({"steps": [{"op": "click", "x": 500, "y": 1001}]}), "coordinate_out_of_range", Some("y"), "0..1000"),
        (json!({"steps": [{"op": "click", "x": 0.5, "y": 500}]}), "mixed_coordinate_units", Some("y"), "0..1"),
        (json!({"steps": [{"op": "click", "target": {"x": 0.5, "y": 1.5}}]}), "mixed_coordinate_units", Some("target.y"), "0..1"),
        (json!({"steps": [{"op": "click", "target": {"x": 1.5, "y": 2.5}}]}), "mixed_coordinate_units", Some("target.y"), "0..1"),
        (json!({"steps": [{"op": "click", "target": {"x": 2000, "y": 10}}]}), "coordinate_out_of_range", Some("target.x"), "0..1000"),
        (json!({"steps": [{"op": "click", "x": "500", "y": 500}]}), "invalid_coordinate", Some("x"), "有限数字"),
        (json!({"steps": [{"op": "click", "x": 1e300, "y": 500}]}), "coordinate_out_of_range", Some("x"), "0..1000"),
        (json!({"steps": [{"op": "click", "loc": [500]}]}), "invalid_coordinate", Some("loc"), "两个数字"),
        (json!({"steps": [{"op": "click", "loc": "500,500"}]}), "invalid_coordinate", Some("loc"), "两个数字"),
        (json!({"steps": [{"op": "click", "target": {"x": 500}}]}), "missing_field", Some("target.y"), "缺少 y"),
        (json!({"steps": [{"op": "click", "target": {"x": 500, "y": 500, "z": 1}}]}), "unknown_field", Some("target.z"), "只接受 x 与 y"),
    ];
    for (args, code, field, hint_fragment) in cases {
        let error = decode_hd_err(&args);
        assert_eq!(error.code, code, "{args} -> {error:?}");
        assert_eq!(error.failed_index, 0, "{args}");
        assert_eq!(error.field.as_deref(), field, "{args} -> {error:?}");
        assert!(
            error.hint.to_ascii_lowercase().contains(hint_fragment),
            "{args} -> hint '{}' missing '{hint_fragment}'",
            error.hint
        );
        assert!(decode_hd(&error.example).is_ok(), "example must decode: {}", error.example);
    }
}

#[test]
fn zoom_relative_maps_negative_origin_4k_crop_exactly_per_63a() {
    // Full monitor: (-3840, 0, 3840, 2160); zoom={0,500,100,250} physical crop
    // (-3840, 1080, 384, 540); (500,500) inside that crop lands on (-3648, 1350).
    let full = neg4k_full();
    let zoom = neg4k_zoom();

    let args = json!({"steps": [{"op": "click", "x": 500, "y": 500}], "zoom_relative": true});
    let batch = decode_native_desktop_act(&args, &full, Some(&zoom)).expect("zoom-relative batch");
    assert!(batch.zoom_relative);
    assert_eq!(batch.steps.len(), 1);
    let step = &batch.steps[0];
    assert!(step.zoom_relative);
    assert_eq!(step.unit, Some(ResolvedCoordUnit::Normalized1000));
    assert_eq!(step.resolved_physical, Some((-3648, 1350)));
    assert_eq!(step.resolved_norm1000, Some([50, 625]));
    let zoom_mapper = zoom.geometry.mapper().unwrap();
    assert_eq!(
        step.action,
        CoreAction::Click {
            target: Target::Point(zoom_mapper.norm1000_to_source_norm(500.0, 500.0).unwrap()),
            button: MouseButton::Left,
            count: 1
        }
    );
    assert_eq!(
        step.resolved_physical,
        Some(zoom_mapper.norm1000_to_physical(500.0, 500.0).unwrap())
    );
    // The full-source NormPoint matches the physical point in full bounds, never double-quantized.
    let full_mapper = full.geometry.mapper().unwrap();
    if let CoreAction::Click { target: Target::Point(point), .. } = &step.action {
        assert_eq!(
            *point,
            full_mapper.physical_to_source_norm(-3648, 1350).unwrap()
        );
    } else {
        panic!("expected click target");
    }

    // zoomRelative camelCase alias behaves identically.
    let camel = json!({"steps": [{"op": "click", "x": 500, "y": 500}], "zoomRelative": true});
    let camel_batch = decode_native_desktop_act(&camel, &full, Some(&zoom)).expect("camelCase zoomRelative");
    assert!(camel_batch.zoom_relative);
    assert_eq!(camel_batch.steps[0].resolved_physical, Some((-3648, 1350)));

    // Conflicting zoom_relative / zoomRelative spellings are rejected.
    let zoom_conflict = decode_native_desktop_act(
        &json!({"steps": [{"op": "click", "x": 500, "y": 500}], "zoom_relative": true, "zoomRelative": false}),
        &full,
        Some(&zoom),
    )
    .expect_err("conflicting zoom_relative flags");
    assert_eq!(zoom_conflict.code, "conflicting_fields");
    assert_eq!(zoom_conflict.field.as_deref(), Some("zoomRelative"));

    // Explicit mode overrides legacy nested inference too.
    let nested_explicit = decode_native_desktop_act(
        &json!({"steps": [{"op": "click", "target": {"x": 1, "y": 1}}], "coordinate_mode": "normalized_1000"}),
        &full,
        None,
    )
    .expect("explicit mode wins over nested inference");
    let full_mapper_check = full.geometry.mapper().unwrap();
    assert_eq!(nested_explicit.steps[0].unit, Some(ResolvedCoordUnit::Normalized1000));
    assert_eq!(
        nested_explicit.steps[0].resolved_physical,
        Some(full_mapper_check.norm1000_to_physical(1.0, 1.0).unwrap())
    );

    // Per-step zoomRelative overrides the batch default.
    let per_step = json!({
        "steps": [
            {"op": "click", "x": 500, "y": 500},
            {"op": "click", "x": 500, "y": 500, "zoomRelative": true}
        ]
    });
    let per_step_batch = decode_native_desktop_act(&per_step, &full, Some(&zoom)).expect("per-step zoom");
    assert!(!per_step_batch.zoom_relative);
    assert!(!per_step_batch.steps[0].zoom_relative);
    assert_eq!(per_step_batch.steps[0].resolved_physical, Some((-1920, 1080)));
    assert_eq!(per_step_batch.steps[0].resolved_norm1000, Some([500, 500]));
    assert!(per_step_batch.steps[1].zoom_relative);
    assert_eq!(per_step_batch.steps[1].resolved_physical, Some((-3648, 1350)));

    // target_pixels inside the zoom crop are ROI-local.
    let target_px = json!({
        "steps": [{"op": "move", "loc": [10, 20], "zoom_relative": true, "coordinate_mode": "target_pixels"}]
    });
    let target_batch = decode_native_desktop_act(&target_px, &full, Some(&zoom)).expect("target pixels in zoom");
    assert_eq!(target_batch.steps[0].unit, Some(ResolvedCoordUnit::TargetPixels));
    assert_eq!(target_batch.steps[0].resolved_physical, Some((-3830, 1100)));

    // Explicit image_pixels resolves against the zoom view's delivered image.
    let image_px = json!({
        "steps": [{"op": "click", "x": 192, "y": 270, "zoom_relative": true, "coordinate_mode": "image_pixels"}]
    });
    let image_batch = decode_native_desktop_act(&image_px, &full, Some(&zoom)).expect("image pixels in zoom");
    assert_eq!(image_batch.steps[0].unit, Some(ResolvedCoordUnit::ImagePixels));
    assert_eq!(
        image_batch.steps[0].resolved_physical,
        Some(zoom_mapper.image_pixel_to_physical(192.0, 270.0).unwrap())
    );

    // zoom_relative without an active zoom is rejected with a decodable retry example.
    let no_zoom = decode_native_desktop_act(&args, &full, None).expect_err("zoom_relative requires active zoom");
    assert_eq!(no_zoom.code, "zoom_relative_unavailable");
    assert_eq!(no_zoom.failed_index, 0);
    assert_eq!(no_zoom.field.as_deref(), Some("zoom_relative"));
    assert!(!no_zoom.hint.is_empty());
    assert!(decode_native_desktop_act(&no_zoom.example, &full, None).is_ok());

    // A zoom captured from another source with different bounds is rejected as stale.
    let other_source = full_meta(
        Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        (1920, 1080),
    );
    let stale = decode_native_desktop_act(&args, &full, Some(&other_source)).expect_err("stale zoom source");
    assert_eq!(stale.code, "zoom_relative_unavailable");

    // Same screen bounds but a NEW frame observation_id (e.g. after wait_ms)
    // must never reuse the stale zoom crop for zoom-relative mapping.
    let mut new_frame = full.clone();
    new_frame.observation_id = full.observation_id + 1;
    assert_eq!(new_frame.geometry.source_bounds, zoom.geometry.source_bounds);
    let stale_frame_zoom = decode_native_desktop_act(&args, &new_frame, Some(&zoom))
        .expect_err("zoom from an older observation_id must be rejected even with identical bounds");
    assert_eq!(stale_frame_zoom.code, "zoom_relative_unavailable");
    assert_eq!(stale_frame_zoom.field.as_deref(), Some("zoom_relative"));
    // Matching observation_id with identical source_digest succeeds; a digest
    // mismatch for the same id is rejected as a different frame.
    let mut zoom_digest = zoom.clone();
    zoom_digest.source_digest = Some("digest-a".into());
    let mut full_digest = full.clone();
    full_digest.source_digest = Some("digest-b".into());
    let digest_mismatch = decode_native_desktop_act(&args, &full_digest, Some(&zoom_digest))
        .expect_err("source_digest mismatch must reject the zoom");
    assert_eq!(digest_mismatch.code, "zoom_relative_unavailable");
    full_digest.source_digest = Some("digest-a".into());
    let digest_match = decode_native_desktop_act(&args, &full_digest, Some(&zoom_digest))
        .expect("same frame identity and digest must resolve zoom-relative");
    assert_eq!(digest_match.steps[0].resolved_physical, Some((-3648, 1350)));

    // Without zoom_relative the same (500,500) resolves against the full monitor.
    let full_click = decode_native_desktop_act(
        &json!({"steps": [{"op": "click", "x": 500, "y": 500}]}),
        &full,
        Some(&zoom),
    )
    .expect("full-view click");
    assert_eq!(full_click.steps[0].resolved_physical, Some((-1920, 1080)));
    assert_eq!(full_click.steps[0].resolved_norm1000, Some([500, 500]));
}

#[test]
fn drag_flat_and_legacy_forms_resolve_and_reject_mixing() {
    let mapper = hd_full().geometry.mapper().unwrap();

    // Canonical flat drag (norm1000).
    let flat = decode_one(&json!({
        "steps": [{"op": "drag", "x": 100, "y": 100, "to_x": 800, "to_y": 700}]
    }));
    let from_phys = mapper.norm1000_to_physical(100.0, 100.0).unwrap();
    let to_phys = mapper.norm1000_to_physical(800.0, 700.0).unwrap();
    assert_eq!(
        flat.action,
        CoreAction::Drag {
            from: Target::Point(mapper.norm1000_to_source_norm(100.0, 100.0).unwrap()),
            to: Target::Point(mapper.norm1000_to_source_norm(800.0, 700.0).unwrap()),
        }
    );
    assert_eq!(flat.unit, Some(ResolvedCoordUnit::Normalized1000));
    assert_eq!(flat.resolved_physical, Some(from_phys));
    assert_ne!(from_phys, to_phys);

    // Legacy nested from/to fractions stay norm01.
    let nested = decode_one(&json!({
        "steps": [{"op": "drag", "from": {"x": 0.1, "y": 0.2}, "to": {"x": 0.4, "y": 0.5}}]
    }));
    assert_eq!(nested.unit, Some(ResolvedCoordUnit::Normalized01));
    assert_eq!(
        nested.action,
        CoreAction::Drag {
            from: Target::Point(mapper.unit_to_source_norm(0.1, 0.2).unwrap()),
            to: Target::Point(mapper.unit_to_source_norm(0.4, 0.5).unwrap()),
        }
    );

    // Legacy nested integer thousandths parse as norm1000 when > 1.
    let nested_int = decode_one(&json!({
        "steps": [{"op": "drag", "from": {"x": 14, "y": 720}, "to": {"x": 800, "y": 900}}]
    }));
    assert_eq!(nested_int.unit, Some(ResolvedCoordUnit::Normalized1000));
    assert_eq!(
        nested_int.action,
        CoreAction::Drag {
            from: Target::Point(mapper.norm1000_to_source_norm(14.0, 720.0).unwrap()),
            to: Target::Point(mapper.norm1000_to_source_norm(800.0, 900.0).unwrap()),
        }
    );

    // Mixing nested from/to with flat x,y/to_x,to_y is always rejected.
    let mixed_repr = decode_hd_err(&json!({
        "steps": [{"op": "drag", "from": {"x": 100, "y": 100}, "to_x": 800, "to_y": 700}]
    }));
    assert_eq!(mixed_repr.code, "mixed_coordinate_units");
    assert_eq!(mixed_repr.field.as_deref(), Some("from"));
    let mixed_repr2 = decode_hd_err(&json!({
        "steps": [{"op": "drag", "x": 100, "y": 100, "to": {"x": 800, "y": 700}}]
    }));
    assert_eq!(mixed_repr2.code, "mixed_coordinate_units");

    // Start/end unit mismatch is rejected.
    let mixed_units = decode_hd_err(&json!({
        "steps": [{"op": "drag", "x": 0.1, "y": 0.2, "to_x": 800, "to_y": 700}]
    }));
    assert_eq!(mixed_units.code, "mixed_coordinate_units");
    assert_eq!(mixed_units.field.as_deref(), Some("to_x"));
    let nested_mixed_units = decode_hd_err(&json!({
        "steps": [{"op": "drag", "from": {"x": 0.1, "y": 0.2}, "to": {"x": 800, "y": 700}}]
    }));
    assert_eq!(nested_mixed_units.code, "mixed_coordinate_units");
    assert_eq!(nested_mixed_units.field.as_deref(), Some("to"));

    // Unpaired drag endpoints rejected with exact fields.
    let unpaired_to = decode_hd_err(&json!({"steps": [{"op": "drag", "x": 100, "y": 100, "to_x": 800}]}));
    assert_eq!(unpaired_to.code, "unpaired_coordinate");
    assert_eq!(unpaired_to.field.as_deref(), Some("to_y"));
    let missing_to = decode_hd_err(&json!({"steps": [{"op": "drag", "x": 100, "y": 100}]}));
    assert_eq!(missing_to.code, "missing_field");
    assert_eq!(missing_to.field.as_deref(), Some("to_x"));
    let missing_from = decode_hd_err(&json!({"steps": [{"op": "drag", "to": {"x": 0.5, "y": 0.5}}]}));
    assert_eq!(missing_from.code, "missing_field");
    assert_eq!(missing_from.field.as_deref(), Some("from"));
    assert!(decode_hd(&mixed_repr.example).is_ok());
    assert!(decode_hd(&missing_to.example).is_ok());
}

// ---------------------------------------------------------------------------
// 5. Batch pre-parse guarantees (63a §1.3)
// ---------------------------------------------------------------------------

#[test]
fn batch_preparse_failure_on_item_one_returns_no_steps_and_valid_example() {
    let args = json!({
        "steps": [
            {"op": "click", "x": 500, "y": 500},
            {"op": "click", "x": 1500, "y": 500}
        ]
    });
    let error = match decode_hd(&args) {
        Ok(batch) => panic!("must fail whole batch, got {batch:?}"),
        Err(error) => error,
    };
    assert_eq!(error.failed_index, 1);
    assert_eq!(error.code, "coordinate_out_of_range");
    assert_eq!(error.field.as_deref(), Some("x"));
    assert!(!error.hint.is_empty());
    assert!(error.hint.contains("x=1500"), "hint: {}", error.hint);
    assert!(decode_hd(&error.example).is_ok(), "example decodes: {}", error.example);
    // Zero steps are returned on failure (Result is Err; there is no partial batch).
    assert!(decode_hd(&args).is_err());

    // Second failure mode at index 1 with a different code.
    let text_batch = json!({
        "steps": [
            {"op": "key_down", "key": "shift"},
            {"op": "text", "text": ""}
        ]
    });
    let error = decode_hd_err(&text_batch);
    assert_eq!(error.failed_index, 1);
    assert_eq!(error.code, "invalid_text");
    assert_eq!(error.field.as_deref(), Some("text"));
    assert!(decode_hd(&error.example).is_ok());

    // Structural batch errors.
    let empty = decode_hd_err(&json!({"steps": []}));
    assert_eq!(empty.code, "empty_batch");
    assert_eq!(empty.failed_index, 0);
    assert_eq!(empty.field.as_deref(), Some("steps"));
    assert!(decode_hd(&empty.example).is_ok());

    // Raw steps > MAX_BATCH_STEPS (65) are accepted because runtime transparently
    // chunks across the 64-step IPC wire contract.
    let over_ipc_chunk: Vec<Value> = (0..MAX_BATCH_STEPS + 1)
        .map(|_| json!({"op": "wait_ms", "ms": 1}))
        .collect();
    let large_batch = decode_hd(&json!({"steps": over_ipc_chunk}))
        .expect("raw steps > 64 allowed when runtime chunks over IPC");
    assert_eq!(large_batch.steps.len(), MAX_BATCH_STEPS + 1);
    assert_eq!(large_batch.steps[0].index, 0);
    assert_eq!(large_batch.steps[MAX_BATCH_STEPS].index, MAX_BATCH_STEPS);
    // Exactly MAX_BATCH_STEPS is also accepted.
    let exact: Vec<Value> = (0..MAX_BATCH_STEPS)
        .map(|_| json!({"op": "wait_ms", "ms": 1}))
        .collect();
    let ok_batch = decode_hd(&json!({"steps": exact})).expect("max batch allowed");
    assert_eq!(ok_batch.steps.len(), MAX_BATCH_STEPS);
    assert_eq!(ok_batch.steps[0].index, 0);
    assert_eq!(ok_batch.steps[MAX_BATCH_STEPS - 1].index, MAX_BATCH_STEPS - 1);

    let not_object = match decode_hd(&json!(["not", "object"])) {
        Ok(batch) => panic!("non-object must fail: {batch:?}"),
        Err(error) => error,
    };
    assert_eq!(not_object.code, "invalid_arguments");
    let missing_steps = decode_hd_err(&json!({}));
    assert_eq!(missing_steps.code, "missing_field");
    assert_eq!(missing_steps.field.as_deref(), Some("steps"));
    assert!(decode_hd(&missing_steps.example).is_ok());
    let bad_steps_type = decode_hd_err(&json!({"steps": "click"}));
    assert_eq!(bad_steps_type.code, "invalid_field");
    assert_eq!(bad_steps_type.field.as_deref(), Some("steps"));
    let bad_step_item = decode_hd_err(&json!({"steps": [{"op": "wait_ms", "ms": 1}, 42]}));
    assert_eq!(bad_step_item.failed_index, 1);
    assert_eq!(bad_step_item.code, "invalid_step");
    let unknown_top = decode_hd_err(&json!({"steps": [{"op": "wait_ms", "ms": 1}], "stpes": []}));
    assert_eq!(unknown_top.code, "unknown_field");
    assert_eq!(unknown_top.field.as_deref(), Some("stpes"));

    // Valid multi-step batch preserves order and indices.
    let multi = decode_hd(&json!({
        "steps": [
            {"op": "move", "x": 100, "y": 200},
            {"op": "click", "x": 100, "y": 200, "button": "right"},
            {"op": "type", "text": "南风"},
            {"op": "key", "key": "ENTER"},
            {"op": "release_all"}
        ]
    }))
    .expect("multi-step batch");
    assert_eq!(multi.steps.len(), 5);
    for (index, step) in multi.steps.iter().enumerate() {
        assert_eq!(step.index, index);
    }
    assert_eq!(multi.steps[2].action, CoreAction::Text("南风".to_owned()));
    assert_eq!(multi.steps[3].action, CoreAction::Key { chord: vec!["enter".into()] });
    assert_eq!(multi.steps[4].action, CoreAction::ReleaseAll);
}

// ---------------------------------------------------------------------------
// 6. Direct function decoding & observe aliases (63a §1.3)
// ---------------------------------------------------------------------------

#[test]
fn direct_launch_open_list_focus_state_bounds_decode_with_aliases() {
    // launch_app: app / name / target aliases.
    assert_eq!(
        decode_native_direct_call("launch_app", &json!({"app": "  Notepad  "})).unwrap(),
        DesktopDirect::LaunchApp {
            app: "Notepad".into(),
            wait_budget_ms: None,
            poll_interval_ms: None
        }
    );
    assert_eq!(
        decode_native_direct_call("launch_app", &json!({"name": "Notepad"})).unwrap(),
        DesktopDirect::LaunchApp {
            app: "Notepad".into(),
            wait_budget_ms: None,
            poll_interval_ms: None
        }
    );
    assert_eq!(
        decode_native_direct_call("launch_app", &json!({"target": "Notepad"})).unwrap(),
        DesktopDirect::LaunchApp {
            app: "Notepad".into(),
            wait_budget_ms: None,
            poll_interval_ms: None
        }
    );
    // Equal aliases dedupe; conflicting aliases rejected.
    assert!(decode_native_direct_call("launch_app", &json!({"app": "Notepad", "name": "Notepad"})).is_ok());
    let conflict = decode_native_direct_call("launch_app", &json!({"app": "Notepad", "name": "Calc"})).unwrap_err();
    assert_eq!(conflict.code, "conflicting_fields");
    assert_eq!(conflict.field.as_deref(), Some("name"));
    let missing = decode_native_direct_call("launch_app", &json!({})).unwrap_err();
    assert_eq!(missing.code, "missing_field");
    assert_eq!(missing.field.as_deref(), Some("app"));
    // The error example is itself a valid launch_app call.
    assert!(decode_native_direct_call("launch_app", &missing.example).is_ok());
    let empty = decode_native_direct_call("launch_app", &json!({"app": "   "})).unwrap_err();
    assert_eq!(empty.code, "invalid_field");
    let unknown = decode_native_direct_call("launch_app", &json!({"application": "Notepad"})).unwrap_err();
    assert_eq!(unknown.code, "unknown_field");
    assert_eq!(unknown.field.as_deref(), Some("application"));

    // open_url: url / target aliases + strict HTTP(S) validation.
    assert_eq!(
        decode_native_direct_call("open_url", &json!({"url": "https://example.com/path?q=1"})).unwrap(),
        DesktopDirect::OpenUrl {
            url: "https://example.com/path?q=1".into()
        }
    );
    assert_eq!(
        decode_native_direct_call("open_url", &json!({"target": "http://localhost:8080"})).unwrap(),
        DesktopDirect::OpenUrl {
            url: "http://localhost:8080".into()
        }
    );
    assert!(decode_native_direct_call("open_url", &json!({"url": "HTTPS://Example.com"})).is_ok());
    for bad in [
        json!({"url": "ftp://example.com"}),
        json!({"url": "example.com"}),
        json!({"url": "https://"}),
        json!({"url": "javascript:alert(1)"}),
        json!({"url": 42}),
    ] {
        let error = decode_native_direct_call("open_url", &bad).unwrap_err();
        assert!(matches!(error.code.as_str(), "invalid_url" | "invalid_field"), "{bad} -> {error:?}");
        assert_eq!(error.field.as_deref(), Some("url"));
    }
    let url_conflict = decode_native_direct_call("open_url", &json!({"url": "https://a.example", "target": "https://b.example"})).unwrap_err();
    assert_eq!(url_conflict.code, "conflicting_fields");

    // list_windows: optional query; empty/absent -> None.
    assert_eq!(decode_native_direct_call("list_windows", &json!({})).unwrap(), DesktopDirect::ListWindows { query: None });
    assert_eq!(
        decode_native_direct_call("list_windows", &json!({"query": "  notes  "})).unwrap(),
        DesktopDirect::ListWindows {
            query: Some("notes".into())
        }
    );
    assert_eq!(
        decode_native_direct_call("list_windows", &json!({"query": "   "})).unwrap(),
        DesktopDirect::ListWindows { query: None }
    );
    let bad_query = decode_native_direct_call("list_windows", &json!({"query": 5})).unwrap_err();
    assert_eq!(bad_query.code, "invalid_field");
    assert_eq!(bad_query.field.as_deref(), Some("query"));

    // focus_window: window / window_id / target aliases.
    for payload in [
        json!({"window": "Notepad"}),
        json!({"window_id": "Notepad"}),
        json!({"target": "Notepad"}),
        json!({"window_id": " Notepad "}),
    ] {
        assert_eq!(
            decode_native_direct_call("focus_window", &payload).unwrap(),
            DesktopDirect::FocusWindow {
                window: "Notepad".into()
            },
            "{payload}"
        );
    }
    let focus_conflict = decode_native_direct_call("focus_window", &json!({"window": "Notepad", "window_id": "Calc"})).unwrap_err();
    assert_eq!(focus_conflict.code, "conflicting_fields");
    assert_eq!(focus_conflict.field.as_deref(), Some("window_id"));

    // set_window_state: aliases + enum validation.
    for (state, expected) in [
        ("minimize", WindowStateAction::Minimize),
        ("maximize", WindowStateAction::Maximize),
        ("restore", WindowStateAction::Restore),
        ("close", WindowStateAction::Close),
        ("MAXIMIZE", WindowStateAction::Maximize),
    ] {
        assert_eq!(
            decode_native_direct_call("set_window_state", &json!({"window_id": "Notepad", "state": state})).unwrap(),
            DesktopDirect::SetWindowState {
                window: "Notepad".into(),
                state: expected
            }
        );
    }
    let bad_state = decode_native_direct_call("set_window_state", &json!({"window": "Notepad", "state": "hide"})).unwrap_err();
    assert_eq!(bad_state.code, "invalid_state");
    assert_eq!(bad_state.field.as_deref(), Some("state"));
    let missing_state = decode_native_direct_call("set_window_state", &json!({"window": "Notepad"})).unwrap_err();
    assert_eq!(missing_state.code, "missing_field");
    assert_eq!(missing_state.field.as_deref(), Some("state"));

    // set_window_bounds: full 0..999 / 1..1000 validation, sum <= 1000.
    assert_eq!(
        decode_native_direct_call(
            "set_window_bounds",
            &json!({"window_id": "Notepad", "monitor_id": "DISPLAY2", "x": 0, "y": 0, "width": 1000, "height": 1000})
        )
        .unwrap(),
        DesktopDirect::SetWindowBounds {
            window: "Notepad".into(),
            monitor_id: Some("DISPLAY2".into()),
            x: 0,
            y: 0,
            width: 1000,
            height: 1000
        }
    );
    assert_eq!(
        decode_native_direct_call(
            "set_window_bounds",
            &json!({"window": "Notepad", "x": 100, "y": 200, "width": 800, "height": 700})
        )
        .unwrap(),
        DesktopDirect::SetWindowBounds {
            window: "Notepad".into(),
            monitor_id: None,
            x: 100,
            y: 200,
            width: 800,
            height: 700
        }
    );
    let bounds_cases: Vec<(Value, &str)> = vec![
        (json!({"window": "N", "x": 1000, "y": 0, "width": 10, "height": 10}), "x"),
        (json!({"window": "N", "x": 0, "y": 1000, "width": 10, "height": 10}), "y"),
        (json!({"window": "N", "x": 0, "y": 0, "width": 0, "height": 10}), "width"),
        (json!({"window": "N", "x": 0, "y": 0, "width": 10, "height": 0}), "height"),
        (json!({"window": "N", "x": 600, "y": 0, "width": 500, "height": 10}), "width"),
        (json!({"window": "N", "x": 0, "y": 600, "width": 10, "height": 500}), "height"),
        (json!({"window": "N", "x": -1, "y": 0, "width": 10, "height": 10}), "x"),
        (json!({"window": "N", "x": 1.5, "y": 0, "width": 10, "height": 10}), "x"),
        (json!({"window": "N", "y": 0, "width": 10, "height": 10}), "x"),
        (json!({"x": 0, "y": 0, "width": 10, "height": 10}), "window"),
    ];
    for (payload, field) in bounds_cases {
        let error = decode_native_direct_call("set_window_bounds", &payload).unwrap_err();
        assert_eq!(error.field.as_deref(), Some(field), "{payload} -> {error:?}");
        assert_eq!(error.failed_index, 0);
    }
    let empty_monitor = decode_native_direct_call(
        "set_window_bounds",
        &json!({"window": "N", "monitor_id": "  ", "x": 0, "y": 0, "width": 10, "height": 10}),
    )
    .unwrap_err();
    assert_eq!(empty_monitor.field.as_deref(), Some("monitor_id"));

    // Unknown / unsupported tool names.
    assert_eq!(decode_native_direct_call("desktop_ui", &json!({})).unwrap_err().code, "unknown_tool");
    assert_eq!(decode_native_direct_call("desktop_observe", &json!({})).unwrap_err().code, "unsupported_tool");
    assert_eq!(decode_native_direct_call("desktop_act", &json!({})).unwrap_err().code, "unsupported_tool");
}

#[test]
fn direct_ui_tools_accept_all_element_aliases_and_value_aliases() {
    for alias in ["element", "element_token", "node_ref", "target_text", "label"] {
        let payload = json!({ alias: "  s0000002a:7  " });
        assert_eq!(
            decode_native_direct_call("ui_press", &payload).unwrap(),
            DesktopDirect::Press {
                element: "s0000002a:7".into()
            },
            "ui_press alias {alias}"
        );
        assert_eq!(
            decode_native_direct_call("ui_focus", &payload).unwrap(),
            DesktopDirect::Focus {
                element: "s0000002a:7".into()
            },
            "ui_focus alias {alias}"
        );
        assert_eq!(
            decode_native_direct_call("ui_set", &json!({ alias: "  s0000002a:7  ", "value": "hello" })).unwrap(),
            DesktopDirect::Set {
                element: "s0000002a:7".into(),
                value: "hello".into()
            },
            "ui_set element alias {alias}"
        );
    }
    // Equal element aliases dedupe; disagreement is an explicit conflict.
    assert_eq!(
        decode_native_direct_call("ui_press", &json!({"element": "s0000002a:7", "label": "保存"})).unwrap_err().code,
        "conflicting_fields"
    );
    let element_conflict =
        decode_native_direct_call("ui_press", &json!({"element": "s0000002a:7", "node_ref": "s0000002a:8"})).unwrap_err();
    assert_eq!(element_conflict.field.as_deref(), Some("node_ref"));
    assert_eq!(element_conflict.code, "conflicting_fields");
    let missing_element = decode_native_direct_call("ui_press", &json!({})).unwrap_err();
    assert_eq!(missing_element.code, "missing_field");
    assert_eq!(missing_element.field.as_deref(), Some("element"));

    // ui_set: value / text aliases; empty string allowed for clearing.
    assert_eq!(
        decode_native_direct_call("ui_set", &json!({"element": "s0000002a:7", "value": "南风 A7"})).unwrap(),
        DesktopDirect::Set {
            element: "s0000002a:7".into(),
            value: "南风 A7".into()
        }
    );
    assert_eq!(
        decode_native_direct_call("ui_set", &json!({"element": "s0000002a:7", "text": "1400"})).unwrap(),
        DesktopDirect::Set {
            element: "s0000002a:7".into(),
            value: "1400".into()
        }
    );
    assert_eq!(
        decode_native_direct_call("ui_set", &json!({"element": "s0000002a:7", "value": ""})).unwrap(),
        DesktopDirect::Set {
            element: "s0000002a:7".into(),
            value: String::new()
        }
    );
    assert_eq!(
        decode_native_direct_call("ui_set", &json!({"element": "s0000002a:7", "text": ""})).unwrap(),
        DesktopDirect::Set {
            element: "s0000002a:7".into(),
            value: String::new()
        }
    );
    // Value whitespace is preserved verbatim (only clearing is the empty string).
    assert_eq!(
        decode_native_direct_call("ui_set", &json!({"element": "s0000002a:7", "text": "  spaced  "})).unwrap(),
        DesktopDirect::Set {
            element: "s0000002a:7".into(),
            value: "  spaced  ".into()
        }
    );
    assert_eq!(
        decode_native_direct_call("ui_set", &json!({"element": "s0000002a:7", "value": "x", "text": "x"})).unwrap(),
        DesktopDirect::Set {
            element: "s0000002a:7".into(),
            value: "x".into()
        }
    );
    let value_conflict =
        decode_native_direct_call("ui_set", &json!({"element": "s0000002a:7", "value": "x", "text": "y"})).unwrap_err();
    assert_eq!(value_conflict.code, "conflicting_fields");
    assert_eq!(value_conflict.field.as_deref(), Some("text"));
    let missing_value = decode_native_direct_call("ui_set", &json!({"element": "s0000002a:7"})).unwrap_err();
    assert_eq!(missing_value.code, "missing_field");
    assert_eq!(missing_value.field.as_deref(), Some("value"));
    assert!(decode_native_direct_call("ui_set", &missing_value.example).is_ok());
    let non_string_value =
        decode_native_direct_call("ui_set", &json!({"element": "s0000002a:7", "value": 1400})).unwrap_err();
    assert_eq!(non_string_value.code, "invalid_field");
    assert_eq!(non_string_value.field.as_deref(), Some("value"));
    let unknown = decode_native_direct_call("ui_set", &json!({"element": "e", "value": "v", "submit": true})).unwrap_err();
    assert_eq!(unknown.code, "unknown_field");
    assert_eq!(unknown.field.as_deref(), Some("submit"));
}

#[test]
fn observe_decoder_supports_aliases_zoom_validation_and_roi_mutual_exclusion() {
    let empty = decode_native_desktop_observe(&json!({})).unwrap();
    assert_eq!(empty.monitor_id, None);
    assert_eq!(empty.include_accessibility, None);
    assert_eq!(empty.zoom, None);
    assert_eq!(empty.legacy_roi, None);
    assert_eq!(empty.overlay, "none");

    // includeAccessibility alias + canonical dedupe/conflict.
    let camel = decode_native_desktop_observe(&json!({"includeAccessibility": true})).unwrap();
    assert_eq!(camel.include_accessibility, Some(true));
    let both = decode_native_desktop_observe(&json!({"include_accessibility": false, "includeAccessibility": false})).unwrap();
    assert_eq!(both.include_accessibility, Some(false));
    let conflict = decode_native_desktop_observe(&json!({"include_accessibility": true, "includeAccessibility": false})).unwrap_err();
    assert_eq!(conflict.code, "conflicting_fields");
    assert_eq!(conflict.field.as_deref(), Some("includeAccessibility"));
    let bad_bool = decode_native_desktop_observe(&json!({"includeAccessibility": "yes"})).unwrap_err();
    assert_eq!(bad_bool.code, "invalid_field");

    // monitor_id: "virtual" -> "all"; trimmed display IDs preserved.
    assert_eq!(
        decode_native_desktop_observe(&json!({"monitor_id": "virtual"})).unwrap().monitor_id,
        Some("all".into())
    );
    assert_eq!(
        decode_native_desktop_observe(&json!({"monitor_id": "  VIRTUAL "})).unwrap().monitor_id,
        Some("all".into())
    );
    assert_eq!(
        decode_native_desktop_observe(&json!({"monitor_id": "all"})).unwrap().monitor_id,
        Some("all".into())
    );
    assert_eq!(
        decode_native_desktop_observe(&json!({"monitor_id": "  DISPLAY2  "})).unwrap().monitor_id,
        Some("DISPLAY2".into())
    );
    assert_eq!(decode_native_desktop_observe(&json!({"monitor_id": "   "})).unwrap_err().code, "invalid_field");
    assert_eq!(decode_native_desktop_observe(&json!({"monitor_id": 7})).unwrap_err().code, "invalid_field");

    // zoom parsing & validation.
    let zoomed = decode_native_desktop_observe(&json!({"zoom": {"x": 0, "y": 500, "width": 100, "height": 250}})).unwrap();
    assert_eq!(zoomed.zoom, Some(Norm1000Rect { x: 0, y: 500, width: 100, height: 250 }));
    let full_zoom = decode_native_desktop_observe(&json!({"zoom": {"x": 0, "y": 0, "width": 1000, "height": 1000}})).unwrap();
    assert_eq!(full_zoom.zoom, Some(Norm1000Rect { x: 0, y: 0, width: 1000, height: 1000 }));
    let corner_zoom = decode_native_desktop_observe(&json!({"zoom": {"x": 999, "y": 999, "width": 1, "height": 1}})).unwrap();
    assert_eq!(corner_zoom.zoom, Some(Norm1000Rect { x: 999, y: 999, width: 1, height: 1 }));

    let bad_zooms: Vec<(Value, &str)> = vec![
        (json!({"zoom": {"x": 1000, "y": 0, "width": 1, "height": 1}}), "zoom.x"),
        (json!({"zoom": {"x": 0, "y": 1000, "width": 1, "height": 1}}), "zoom.y"),
        (json!({"zoom": {"x": 0, "y": 0, "width": 0, "height": 10}}), "zoom.width"),
        (json!({"zoom": {"x": 0, "y": 0, "width": 10, "height": 0}}), "zoom.height"),
        (json!({"zoom": {"x": 1001, "y": 0, "width": 10, "height": 10}}), "zoom.x"),
        (json!({"zoom": {"x": 0, "y": 0, "width": 1001, "height": 10}}), "zoom.width"),
        (json!({"zoom": {"x": 600, "y": 0, "width": 500, "height": 100}}), "zoom.width"),
        (json!({"zoom": {"x": 0, "y": 800, "width": 100, "height": 300}}), "zoom.height"),
        (json!({"zoom": {"x": 0, "y": 0, "width": 100, "height": 100, "extra": 1}}), "zoom.extra"),
        (json!({"zoom": {"x": 0, "y": 0, "width": 100}}), "zoom.height"),
        (json!({"zoom": {"x": 0.5, "y": 0, "width": 100, "height": 100}}), "zoom.x"),
        (json!({"zoom": "0,0,100,100"}), "zoom"),
    ];
    for (payload, field) in bad_zooms {
        let error = decode_native_desktop_observe(&payload).unwrap_err();
        assert_eq!(error.field.as_deref(), Some(field), "{payload} -> {error:?}");
        assert!(matches!(error.code.as_str(), "invalid_zoom" | "unknown_field" | "missing_field"), "{payload} -> {error:?}");
        // The retry example is always valid for desktop_observe.
        let example_error = decode_native_desktop_observe(&error.example).unwrap_or_else(|_| panic!("example invalid: {}", error.example));
        assert!(example_error.zoom.is_some());
    }

    // Legacy roi (physical virtual-desktop rect) and zoom/roi mutual exclusion.
    let legacy = decode_native_desktop_observe(&json!({"roi": {"x": -100, "y": 20, "width": 300, "height": 400}})).unwrap();
    assert_eq!(
        legacy.legacy_roi,
        Some(Rect {
            x: -100,
            y: 20,
            width: 300,
            height: 400
        })
    );
    assert_eq!(legacy.zoom, None);
    let bad_roi = decode_native_desktop_observe(&json!({"roi": {"x": 0, "y": 0, "width": 0, "height": 10}})).unwrap_err();
    assert_eq!(bad_roi.code, "invalid_roi");
    assert_eq!(bad_roi.field.as_deref(), Some("roi"));
    let both = decode_native_desktop_observe(&json!({
        "zoom": {"x": 0, "y": 0, "width": 10, "height": 10},
        "roi": {"x": 0, "y": 0, "width": 10, "height": 10}
    }))
    .unwrap_err();
    assert_eq!(both.code, "conflicting_fields");
    assert_eq!(both.field.as_deref(), Some("roi"));
    assert!(decode_native_desktop_observe(&both.example).is_ok());

    // overlay validation.
    // Only the actually rendered clean observation mode is accepted; legacy
    // `overlay:"none"` stays compatible while grid/som are rejected.
    let empty_observe = decode_native_desktop_observe(&json!({})).unwrap();
    assert_eq!(empty_observe.overlay, "none");
    assert_eq!(
        decode_native_desktop_observe(&json!({"overlay": "none"})).unwrap().overlay,
        "none"
    );
    assert_eq!(
        decode_native_desktop_observe(&json!({"overlay": "NONE"})).unwrap().overlay,
        "none"
    );
    for bad_overlay in [
        json!({"overlay": "grid"}),
        json!({"overlay": "SOM"}),
        json!({"overlay": "heatmap"}),
        json!({"overlay": 1}),
    ] {
        let error = decode_native_desktop_observe(&bad_overlay).unwrap_err();
        assert_eq!(error.code, "invalid_overlay");
        assert_eq!(error.field.as_deref(), Some("overlay"));
    }
    let schema = native_desktop_declarations(service_caps_all(), direct_caps_all());
    let observe_schema = schema
        .iter()
        .find(|tool| tool["name"] == "desktop_observe")
        .expect("desktop_observe schema");
    assert!(
        observe_schema["parameters"]["properties"].get("overlay").is_none(),
        "desktop_observe schema must not promise an unrendered overlay: {observe_schema}"
    );
    let unknown = decode_native_desktop_observe(&json!({"include_accessibility": true, "extra": 1})).unwrap_err();
    assert_eq!(unknown.code, "unknown_field");
    assert_eq!(unknown.field.as_deref(), Some("extra"));
    assert_eq!(decode_native_desktop_observe(&json!([])).unwrap_err().code, "invalid_arguments");
}

// ---------------------------------------------------------------------------
// 7. Norm1000Rect half-open area math (63a §3.1)
// ---------------------------------------------------------------------------

#[test]
fn norm1000_rect_to_physical_rect_uses_half_open_area_math() {
    // Spec worked example: 3840x2160 source, zoom={0,500,100,250} -> (0,1080,384,540).
    let zoom = Norm1000Rect {
        x: 0,
        y: 500,
        width: 100,
        height: 250,
    };
    let source = Rect {
        x: 0,
        y: 0,
        width: 3840,
        height: 2160,
    };
    assert_eq!(
        zoom.to_physical_rect(source).unwrap(),
        Rect {
            x: 0,
            y: 1080,
            width: 384,
            height: 540
        }
    );
    // Negative-origin left monitor shifts once by the source origin.
    let neg_source = neg4k_bounds();
    assert_eq!(
        zoom.to_physical_rect(neg_source).unwrap(),
        Rect {
            x: -3840,
            y: 1080,
            width: 384,
            height: 540
        }
    );

    // floor(left) / ceil(right) rounding checked by hand on 1920x1080.
    let hd = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let odd = Norm1000Rect {
        x: 333,
        y: 333,
        width: 334,
        height: 334,
    };
    // left=floor(639.36)=639, right=ceil(1280.64)=1281 (width 642)
    // top=floor(359.64)=359, bottom=ceil(720.36)=721 (height 362)
    assert_eq!(
        odd.to_physical_rect(hd).unwrap(),
        Rect {
            x: 639,
            y: 359,
            width: 642,
            height: 362
        }
    );

    // Full rect is exact, including negative origins.
    let full = Norm1000Rect {
        x: 0,
        y: 0,
        width: 1000,
        height: 1000,
    };
    assert_eq!(full.to_physical_rect(neg_source).unwrap(), neg_source);
    let neg_y_source = Rect {
        x: -10,
        y: -25,
        width: 1280,
        height: 720,
    };
    assert_eq!(full.to_physical_rect(neg_y_source).unwrap(), neg_y_source);

    // Extreme single-thousandth corner keeps positive physical extent.
    let corner = Norm1000Rect {
        x: 999,
        y: 999,
        width: 1,
        height: 1,
    };
    assert_eq!(
        corner.to_physical_rect(source).unwrap(),
        Rect {
            x: 3836,
            y: 2157,
            width: 4,
            height: 3
        }
    );

    // Invalid rects rejected: bounds, empty, overflow past 1000.
    for invalid in [
        Norm1000Rect { x: 1000, y: 0, width: 1, height: 1 },
        Norm1000Rect { x: 0, y: 1000, width: 1, height: 1 },
        Norm1000Rect { x: 0, y: 0, width: 0, height: 1 },
        Norm1000Rect { x: 0, y: 0, width: 1, height: 0 },
        Norm1000Rect { x: 600, y: 0, width: 500, height: 10 },
        Norm1000Rect { x: 0, y: 600, width: 10, height: 500 },
        Norm1000Rect { x: 999, y: 0, width: 2, height: 1 },
    ] {
        assert!(invalid.to_physical_rect(source).is_err(), "{invalid:?} must be rejected");
    }
    // Invalid source bounds rejected.
    let empty_source = Rect {
        x: 0,
        y: 0,
        width: 0,
        height: 10,
    };
    assert!(full.to_physical_rect(empty_source).is_err());

    // Matches decoded observe zoom feeding directly into physical crop.
    let decoded_zoom = decode_native_desktop_observe(&json!({
        "zoom": {"x": 0, "y": 500, "width": 100, "height": 250}
    }))
    .unwrap()
    .zoom
    .expect("zoom decoded");
    assert_eq!(decoded_zoom.to_physical_rect(neg_source).unwrap().x, -3840);
    assert_eq!(decoded_zoom.to_physical_rect(neg_source).unwrap().y, 1080);
}

// ---------------------------------------------------------------------------
// 8. Compact model-facing receipt projections (63a §1.5)
// ---------------------------------------------------------------------------

#[test]
fn compact_direct_outcome_projection_keeps_next_step_fields_and_drops_geometry() {
    // Routine pending launch: compact success keeps identity/evidence/hint, drops geometry & empty lists.
    let pending = DesktopDirectOutcome {
        ok: true,
        route: "shell".into(),
        state: "pending".into(),
        executed: 1,
        effect: "unverifiable".into(),
        evidence: vec![DirectEvidenceItem {
            kind: "shell_accepted".into(),
            detail: "Adobe Photoshop".into(),
        }],
        settle: SettleOutcome::Animating,
        host: Some("Adobe Photoshop".into()),
        hint: Some("正在启动，查窗口或刷新，不要再次启动。".into()),
        ..Default::default()
    };
    let compact = compact_direct_outcome_json(&pending);
    assert_eq!(compact["ok"], json!(true));
    assert_eq!(compact["route"], json!("shell"));
    assert_eq!(compact["state"], json!("pending"));
    assert_eq!(compact["executed"], json!(1));
    assert_eq!(compact["effect"], json!("unverifiable"));
    assert_eq!(compact["settle"], json!("animating"));
    assert_eq!(compact["host"], json!("Adobe Photoshop"));
    assert_eq!(compact["hint"], json!("正在启动，查窗口或刷新，不要再次启动。"));
    assert_eq!(compact["evidence"], json!([{"kind": "shell_accepted", "detail": "Adobe Photoshop"}]));
    assert!(!compact.as_object().unwrap().contains_key("windows"));
    assert!(!compact.as_object().unwrap().contains_key("window"));
    assert!(!compact.to_string().contains("bounds"));

    // list_windows success: windows keep identity fields but not raw bounds.
    let window_a = DirectWindowInfo {
        id: "w1".into(),
        app: "notepad".into(),
        title: "Untitled - Notepad".into(),
        state: "normal".into(),
        monitor_id: "DISPLAY1".into(),
        bounds: Rect {
            x: 100,
            y: 200,
            width: 800,
            height: 600,
        },
    };
    let window_b = DirectWindowInfo {
        id: "w2".into(),
        app: String::new(),
        title: "Calculator".into(),
        state: "minimized".into(),
        monitor_id: String::new(),
        bounds: Rect {
            x: 0,
            y: 0,
            width: 300,
            height: 500,
        },
    };
    let listed = DesktopDirectOutcome {
        ok: true,
        route: "none".into(),
        state: "executed".into(),
        executed: 0,
        effect: "confirmed".into(),
        settle: SettleOutcome::NotApplicable,
        windows: vec![window_a.clone(), window_b.clone()],
        foreground: Some("w1".into()),
        ..Default::default()
    };
    let compact = compact_direct_outcome_json(&listed);
    assert_eq!(compact["windows"].as_array().unwrap().len(), 2);
    assert_eq!(compact["windows"][0]["id"], json!("w1"));
    assert_eq!(compact["windows"][0]["app"], json!("notepad"));
    assert_eq!(compact["windows"][0]["title"], json!("Untitled - Notepad"));
    assert_eq!(compact["windows"][0]["state"], json!("normal"));
    assert_eq!(compact["windows"][0]["monitor_id"], json!("DISPLAY1"));
    assert!(!compact["windows"][0].as_object().unwrap().contains_key("bounds"));
    assert!(!compact["windows"][1].as_object().unwrap().contains_key("app"));
    assert!(!compact["windows"][1].as_object().unwrap().contains_key("monitor_id"));
    assert!(!compact["windows"][1].as_object().unwrap().contains_key("bounds"));
    assert_eq!(compact["foreground"], json!("w1"));
    assert!(!compact.to_string().contains("bounds"));

    // list_windows with no matches: explicit empty list + null foreground.
    let none = DesktopDirectOutcome {
        ok: true,
        route: "none".into(),
        state: "executed".into(),
        executed: 0,
        effect: "confirmed".into(),
        settle: SettleOutcome::NotApplicable,
        ..Default::default()
    };
    let compact = compact_direct_outcome_json(&none);
    assert_eq!(compact["windows"], json!([]));
    assert_eq!(compact["foreground"], Value::Null);

    // set_window_bounds success: window identity kept, bounds dropped from model text.
    let bounds_outcome = DesktopDirectOutcome {
        ok: true,
        route: "window".into(),
        state: "executed".into(),
        executed: 1,
        effect: "confirmed".into(),
        evidence: vec![DirectEvidenceItem {
            kind: "bounds_readback".into(),
            detail: "x=100 y=200 width=800 height=600".into(),
        }],
        settle: SettleOutcome::Stable,
        window: Some(window_a.clone()),
        previous_id: Some("w0".into()),
        ..Default::default()
    };
    let compact = compact_direct_outcome_json(&bounds_outcome);
    assert_eq!(compact["window"]["id"], json!("w1"));
    assert_eq!(compact["previous_id"], json!("w0"));
    assert!(!compact["window"].as_object().unwrap().contains_key("bounds"));
    assert_eq!(compact["evidence"][0]["kind"], json!("bounds_readback"));

    // ui_set success: element/readback/matched kept, including empty readback.
    let ui_set = DesktopDirectOutcome {
        ok: true,
        route: "accessibility".into(),
        state: "executed".into(),
        executed: 1,
        effect: "confirmed".into(),
        settle: SettleOutcome::Stable,
        element: Some("s0000002a:7".into()),
        focused: Some(true),
        matched: Some(true),
        readback: Some(String::new()),
        ..Default::default()
    };
    let compact = compact_direct_outcome_json(&ui_set);
    assert_eq!(compact["element"], json!("s0000002a:7"));
    assert_eq!(compact["focused"], json!(true));
    assert_eq!(compact["matched"], json!(true));
    assert_eq!(compact["readback"], json!(""));
    assert!(!compact.as_object().unwrap().contains_key("windows"));

    // Partial failure with held inputs, cleanup, error detail and readback conflict all preserved.
    let partial = DesktopDirectOutcome {
        ok: false,
        route: "accessibility".into(),
        state: "partial".into(),
        executed: 1,
        effect: "partial".into(),
        evidence: vec![DirectEvidenceItem {
            kind: "readback_mismatch".into(),
            detail: "expected '南风 A7', read '南风 A' ".into(),
        }],
        settle: SettleOutcome::Unknown,
        element: Some("s0000002a:7".into()),
        matched: Some(false),
        readback: Some("南风 A".into()),
        held: Some(HeldInputs {
            keys: vec!["alt".into(), "shift".into()],
            buttons: vec![MouseButton::Left, MouseButton::Middle],
        }),
        cleanup: Some(BatchCleanup {
            attempted: true,
            confirmed: true,
            error: None,
        }),
        error: Some(DirectActionError {
            code: "cancelled".into(),
            hint: "已停止。".into(),
            field: Some("value".into()),
            failed_index: Some(1),
            candidates: vec!["s0000002a:8".into()],
        }),
        hint: Some("部分动作已执行，先核实键鼠已松开。".into()),
        ..Default::default()
    };
    let compact = compact_direct_outcome_json(&partial);
    assert_eq!(compact["ok"], json!(false));
    assert_eq!(compact["state"], json!("partial"));
    assert_eq!(compact["executed"], json!(1));
    assert_eq!(compact["effect"], json!("partial"));
    assert_eq!(compact["settle"], json!("unknown"));
    assert_eq!(compact["matched"], json!(false));
    assert_eq!(compact["readback"], json!("南风 A"));
    assert_eq!(compact["held"], json!({"keys": ["alt", "shift"], "buttons": ["left", "middle"]}));
    assert_eq!(compact["cleanup"], json!({"attempted": true, "confirmed": true}));
    assert_eq!(compact["error"]["code"], json!("cancelled"));
    assert_eq!(compact["error"]["hint"], json!("已停止。"));
    assert_eq!(compact["error"]["field"], json!("value"));
    assert_eq!(compact["error"]["failed_index"], json!(1));
    assert_eq!(compact["error"]["candidates"], json!(["s0000002a:8"]));
    assert_eq!(compact["hint"], json!("部分动作已执行，先核实键鼠已松开。"));
    assert_eq!(compact["evidence"][0]["kind"], json!("readback_mismatch"));
}

#[test]
fn compact_batch_error_projection_reports_zero_execution_held_and_cleanup() {
    let bad = json!({
        "steps": [
            {"op": "click", "x": 500, "y": 500},
            {"op": "key", "key": "Ctrl+N"},
            {"op": "click", "x": 1500, "y": 500}
        ]
    });
    let err = decode_hd_err(&bad);
    assert_eq!(err.failed_index, 2);

    let held = HeldInputs {
        keys: vec!["alt".into()],
        buttons: vec![MouseButton::Left],
    };
    let cleanup = BatchCleanup {
        attempted: true,
        confirmed: true,
        error: None,
    };
    let compact = compact_batch_error_json(&err, &held, Some(&cleanup));
    assert_eq!(compact["ok"], json!(false));
    assert_eq!(compact["route"], json!("none"));
    assert_eq!(compact["state"], json!("not_executed"));
    assert_eq!(compact["executed"], json!(0));
    assert_eq!(compact["effect"], json!("refused"));
    assert_eq!(compact["failed_index"], json!(2));
    assert_eq!(compact["error"]["code"], json!(err.code));
    assert_eq!(compact["error"]["hint"], json!(err.hint));
    assert_eq!(compact["error"]["field"], json!("x"));
    assert_eq!(compact["error"]["failed_index"], json!(2));
    assert_eq!(compact["error"]["example"], err.example);
    assert_eq!(compact["held"], json!({"keys": ["alt"], "buttons": ["left"]}));
    assert_eq!(compact["cleanup"], json!({"attempted": true, "confirmed": true}));

    // The projected example truly decodes once the model retries with it.
    let retry: Value = compact["error"]["example"].clone();
    assert!(decode_hd(&retry).is_ok());

    // Empty held + no cleanup: held still reported, cleanup omitted; cleanup error preserved when present.
    let empty_held = HeldInputs::default();
    let compact = compact_batch_error_json(&err, &empty_held, None);
    assert_eq!(compact["held"], json!({"keys": [], "buttons": []}));
    assert!(!compact.as_object().unwrap().contains_key("cleanup"));

    let failed_cleanup = BatchCleanup {
        attempted: true,
        confirmed: false,
        error: Some("release channel closed".into()),
    };
    let compact = compact_batch_error_json(&err, &held, Some(&failed_cleanup));
    assert_eq!(
        compact["cleanup"],
        json!({"attempted": true, "confirmed": false, "error": "release channel closed"})
    );
}

#[test]
fn p0_drag_keeps_start_in_resolved_fields_and_exposes_true_endpoint() {
    // Exact A11 drag: (517, 738) -> (455, 738)
    let step = decode_one(&json!({
        "steps": [{"op": "drag", "x": 517, "y": 738, "to_x": 455, "to_y": 738}]
    }));
    assert_eq!(
        step.resolved_norm1000,
        Some([517, 738]),
        "backward-compatible resolved_norm1000 must stay drag start"
    );
    assert_eq!(
        step.resolved_end_norm1000,
        Some([455, 738]),
        "resolved_end_norm1000 must carry true drag end"
    );
    assert_ne!(step.resolved_physical, step.resolved_end_physical);
}

#[test]
fn p0_compact_direct_outcome_with_source_projects_clamped_window_rect() {
    // Exact D11 maximized window with negative OS borders on 3840x2160 screen.
    let source = Rect {
        x: 0,
        y: 0,
        width: 3840,
        height: 2160,
    };
    let maximized = DirectWindowInfo {
        id: "w-paint".into(),
        app: "mspaint.exe".into(),
        title: "Untitled - Paint".into(),
        state: "maximized".into(),
        monitor_id: "DISPLAY1".into(),
        bounds: Rect {
            x: -13,
            y: -13,
            width: 3866,
            height: 2090,
        },
    };
    let outcome = DesktopDirectOutcome {
        ok: true,
        route: "window".into(),
        state: "executed".into(),
        executed: 1,
        effect: "confirmed".into(),
        settle: SettleOutcome::Stable,
        window: Some(maximized),
        ..Default::default()
    };
    let compact = codec::compact_direct_outcome_json_with_source(&outcome, Some(source));
    let win = compact["window"].as_object().expect("window obj");
    assert!(!win.contains_key("bounds"), "raw physical bounds stays omitted");
    assert!(!win.contains_key("canvas"), "window rect must never pretend to be canvas");
    assert_eq!(win["window_rect"], json!([0, 0, 1000, 962]));
}

#[test]
fn p1_stroke_schema_expansion_multi_stroke_zoom_relative_and_validation() {
    let decls = native_desktop_declarations(
        ServiceCapabilities {
            observe_view: true,
            desktop_batch: true,
            ..Default::default()
        },
        DesktopDirectCapabilities::default(),
    );
    let act = decls
        .iter()
        .find(|d| d["name"] == "desktop_act")
        .expect("desktop_act declaration");
    let one_of = act["parameters"]["properties"]["steps"]["items"]["oneOf"]
        .as_array()
        .expect("steps oneOf");
    assert!(
        one_of
            .iter()
            .any(|v| v["properties"]["op"]["const"] == json!("stroke")),
        "desktop_act schema must advertise stroke op"
    );

    // 1. C7-like 44-point stroke -> 45 expanded actions (1 MouseDown + 43 Move + 1 MouseUp(None)).
    let pts_44: Vec<Value> = (0..44)
        .map(|i| json!([424 + i * 5, 313 + (i % 10) * 15]))
        .collect();
    let c7 = decode_hd(&json!({"steps": [{"op": "stroke", "points": pts_44}]}))
        .expect("decode 44-point stroke");
    assert_eq!(c7.steps.len(), 45);
    assert_eq!(c7.stroke_spans.len(), 1);
    assert_eq!(c7.stroke_spans[0].input_step_index, 0);
    assert_eq!(c7.stroke_spans[0].expanded_start, 0);
    assert_eq!(c7.stroke_spans[0].expanded_end, 45);
    assert_eq!(c7.stroke_spans[0].point_count, 44);
    assert_eq!(c7.stroke_spans[0].start_norm1000, [424, 313]);
    assert!(matches!(
        c7.steps[0].action,
        CoreAction::MouseDown {
            target: Some(Target::Point(_)),
            button: MouseButton::Left
        }
    ));
    assert!(
        c7.steps[1..44]
            .iter()
            .all(|s| matches!(s.action, CoreAction::Move { .. }))
    );
    assert_eq!(
        c7.steps[44].action,
        CoreAction::MouseUp {
            target: None,
            button: MouseButton::Left
        }
    );
    assert_eq!(
        c7.steps[44].resolved_end_norm1000,
        Some(c7.stroke_spans[0].end_norm1000)
    );

    // 2. B7-like 1 click + 3 strokes (24, 23, 12 pts) -> 1 + 25 + 24 + 13 = 63 expanded actions.
    let mk_pts = |n: usize, x0: usize| -> Vec<Value> {
        (0..n).map(|i| json!([x0 + i * 4, 400 + i * 2])).collect()
    };
    let b7 = decode_hd(&json!({
        "steps": [
            {"op": "click", "x": 688, "y": 375},
            {"op": "stroke", "points": mk_pts(24, 200)},
            {"op": "stroke", "points": mk_pts(23, 400)},
            {"op": "stroke", "points": mk_pts(12, 600)}
        ]
    }))
    .expect("decode B7-like multi-stroke batch");
    assert_eq!(b7.steps.len(), 63);
    assert_eq!(b7.stroke_spans.len(), 3);
    assert_eq!(
        (b7.stroke_spans[0].expanded_start, b7.stroke_spans[0].expanded_end),
        (1, 26)
    );
    assert_eq!(
        (b7.stroke_spans[1].expanded_start, b7.stroke_spans[1].expanded_end),
        (26, 50)
    );
    assert_eq!(
        (b7.stroke_spans[2].expanded_start, b7.stroke_spans[2].expanded_end),
        (50, 63)
    );
    let downs = b7
        .steps
        .iter()
        .filter(|s| matches!(s.action, CoreAction::MouseDown { .. }))
        .count();
    let ups = b7
        .steps
        .iter()
        .filter(|s| matches!(s.action, CoreAction::MouseUp { .. }))
        .count();
    assert_eq!(downs, 3, "each stroke must press once without connecting strokes");
    assert_eq!(ups, 3, "each stroke must release once without connecting strokes");

    // 3. zoom_relative: true maps stroke vertices through the active zoom ROI.
    let full = hd_full();
    let mut zoom = hd_full();
    zoom.geometry = ViewGeometry {
        source_bounds: full.geometry.source_bounds,
        roi: Rect {
            x: 400,
            y: 200,
            width: 800,
            height: 600,
        },
        image_width: 800,
        image_height: 600,
        content_rect: None,
    };
    let zoomed = decode_native_desktop_act(
        &json!({
            "zoom_relative": true,
            "steps": [{"op": "stroke", "points": [[0, 0], [1000, 1000]]}]
        }),
        &full,
        Some(&zoom),
    )
    .expect("zoom_relative stroke");
    assert_eq!(zoomed.steps.len(), 3);
    assert_eq!(zoomed.steps[0].resolved_physical, Some((400, 200)));
    assert_eq!(zoomed.steps[1].resolved_physical, Some((1199, 799)));

    // 4. Validation rejects < 2 points and missing points.
    let too_short = decode_hd_err(&json!({"steps": [{"op": "stroke", "points": [[500, 500]]}]}));
    assert_eq!(too_short.code, "invalid_field");
    assert_eq!(too_short.field.as_deref(), Some("points"));
    let missing = decode_hd_err(&json!({"steps": [{"op": "stroke"}]}));
    assert_eq!(missing.code, "missing_field");
    assert_eq!(missing.field.as_deref(), Some("points"));
}
