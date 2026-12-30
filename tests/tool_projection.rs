#![cfg(feature = "byok")]

use divekit_tools::projection_byte_len;
use kiki_dive_runtime::daemon::{
    operator::compose_six_tool_projection, operator_control_tool_schema, operator_run_tool_schema,
};

#[test]
fn f11_composed_six_tool_projection_uses_live_kiki_dive_operator_schemas_and_matches_golden() {
    let composed = compose_six_tool_projection(operator_run_tool_schema(), operator_control_tool_schema());
    let compact_bytes = projection_byte_len(&composed);
    assert!(
        compact_bytes <= 16_384,
        "composed 6-tool projection must stay <= 16 KiB (got {compact_bytes} B)"
    );
    let names: Vec<&str> = composed
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "dive_targets",
            "dive_observe",
            "dive_act",
            "dive_windows",
            "dive_run",
            "dive_control"
        ]
    );

    let fixture_path = if let Some(sdk_root) =
        std::env::var_os("KIKI_DIVE_SDK_ROOT").filter(|v| !v.is_empty())
    {
        std::path::PathBuf::from(sdk_root)
            .join("crates/divekit-devices/fixtures/compact_six_tools_schema.json")
    } else {
        let mut cmd = std::process::Command::new(
            std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()),
        );
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let out = cmd
            .args(["metadata", "--offline", "--locked", "--format-version", "1"])
            .output()
            .expect("cargo metadata for divekit-devices fixture");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let meta: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("valid cargo metadata json");
        let pkg = meta["packages"]
            .as_array()
            .expect("packages array")
            .iter()
            .find(|p| p["name"] == "divekit-devices")
            .expect("locked divekit-devices package");
        std::path::Path::new(pkg["manifest_path"].as_str().expect("manifest_path"))
            .parent()
            .expect("divekit-devices crate dir")
            .join("fixtures/compact_six_tools_schema.json")
    };
    let raw = std::fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", fixture_path.display()));
    let expected: serde_json::Value = serde_json::from_str(&raw).expect("valid fixture json");
    assert_eq!(
        composed, expected,
        "compact_six_tools_schema.json drifted from live Kiki Dive Operator schemas"
    );
}
