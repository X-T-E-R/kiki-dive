//! Surface plan parsing (`--surface-plan <JSON>` and `--surfaces <SPEC>`),
//! custom layout schema, and optional user `layout_script` execution.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use cua_brain::skydive::{
    CustomTileRect, HitRole, SurfaceLayoutKind, SurfaceRotation, TileLayoutInput,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::run_supervised_subprocess;

/// ASCII case-insensitive prefix strip that preserves the exact original casing
/// of the remainder (reuses `divekit_contract::strip_prefix_ascii_ci`).
pub(crate) use divekit_contract::strip_prefix_ascii_ci;

/// Redacts URL credentials (`scheme://user:pass@host`) while preserving full local
/// file paths (`camera:file:<path>`) and non-secret `camera:ffmpeg:*` parameters.
pub(crate) fn redact_source_ref(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(scheme_pos) = trimmed.find("://") {
        let after_scheme = &trimmed[scheme_pos + 3..];
        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            let prefix = &trimmed[..scheme_pos + 3];
            let host_and_rest = &after_scheme[at_pos + 1..];
            return format!("{prefix}<redacted>@{host_and_rest}");
        }
    }
    trimmed.to_owned()
}

/// Default timeout for user `layout_script` execution (configurable; `0` disables timeout).
pub const DEFAULT_LAYOUT_SCRIPT_TIMEOUT_MS: u64 = 5_000;

/// User-defined layout script configuration executed via stdin/stdout JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutScriptConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// User-defined script surface source & optional action hook.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptSourceConfig {
    pub capture_cmd: String,
    #[serde(default)]
    pub capture_args: Vec<String>,
    #[serde(default)]
    pub action_cmd: Option<String>,
    #[serde(default)]
    pub action_args: Vec<String>,
    #[serde(default)]
    pub interval_ms: Option<u64>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// Normalized `[0.0..=1.0]` custom rectangle in JSON plan files.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct NormRectSpec {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Integer pixel custom rectangle in JSON plan files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelRectSpec {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// One tile entry inside [`SurfacePlan`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceTileConfig {
    pub id: String,
    /// Source reference string, e.g.:
    /// - `display:primary` / `display:work` / `display:<monitor_id>`
    /// - `phone:auto` / `phone:<serial>`
    /// - `remote:auto` / `remote:<target_id>`
    /// - `camera:ffmpeg:<device_or_url>` / `camera:file:<path>` / `camera:test:<label>`
    /// - `script:<name>` (paired with `script: { capture_cmd, action_cmd?, ... }`)
    #[serde(rename = "ref", alias = "source")]
    pub source_ref: String,
    #[serde(default)]
    pub label: Option<String>,
    /// `"direct"` (default for controllable sources), `"observe"` / `"read_only"`,
    /// `"select_only"`, or `"proposal_only"`.
    #[serde(default)]
    pub mode: Option<String>,
    /// Optional clockwise rotation in degrees (`0 | 90 | 180 | 270`).
    #[serde(default)]
    pub rotation: Option<i32>,
    /// Optional normalized `[0.0..=1.0]` rectangle for `layout: "custom"`.
    #[serde(default)]
    pub rect: Option<NormRectSpec>,
    /// Optional pixel rectangle for `layout: "custom"`.
    #[serde(default)]
    pub rect_px: Option<PixelRectSpec>,
    /// Optional z-order (higher draws and hits first, blocking lower tiles completely).
    #[serde(default)]
    pub z: Option<i32>,
    /// Optional header bar height override (`0` hides the top label band).
    #[serde(default)]
    pub header_px: Option<u32>,
    /// Optional custom script configuration when `source_ref` starts with `script:`.
    #[serde(default)]
    pub script: Option<ScriptSourceConfig>,
    /// Optional per-source refresh interval override in milliseconds.
    #[serde(default)]
    pub poll_interval_ms: Option<u64>,
    /// Optional stale threshold override in milliseconds.
    #[serde(default)]
    pub stale_after_ms: Option<u64>,
}

impl SurfaceTileConfig {
    #[must_use]
    pub fn custom_rect(&self) -> Option<CustomTileRect> {
        if let Some(px) = self.rect_px {
            return Some(CustomTileRect::Pixels {
                x: px.x,
                y: px.y,
                w: px.w,
                h: px.h,
            });
        }
        self.rect.map(|r| CustomTileRect::Normalized {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        })
    }

    #[must_use]
    pub fn parsed_role(&self, default_role: HitRole) -> HitRole {
        match self
            .mode
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("direct") => default_role,
            Some("observe") | Some("read_only") | Some("readonly") => HitRole::ReadOnly,
            Some("select_only") => HitRole::SelectOnly,
            Some("proposal_only") => HitRole::ProposalOnly,
            _ => default_role,
        }
    }

    pub fn parsed_rotation(&self) -> Result<SurfaceRotation, String> {
        match self.rotation {
            None => Ok(SurfaceRotation::Deg0),
            Some(deg) => SurfaceRotation::from_degrees(deg).ok_or_else(|| {
                format!(
                    "tile {:?} has unsupported rotation {deg}; expected 0, 90, 180, or 270",
                    self.id
                )
            }),
        }
    }

    #[must_use]
    pub fn is_local_desktop(&self) -> bool {
        let lower = self.source_ref.trim().to_ascii_lowercase();
        lower == "display" || lower.starts_with("display:")
    }
}

/// Top-level composable multi-surface plan accepted by CLI (`--surface-plan` / `--surfaces`)
/// and `SkydiveRuntimeOptions`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfacePlan {
    #[serde(default)]
    pub layout: SurfaceLayoutKind,
    #[serde(default)]
    pub main: Option<String>,
    #[serde(default)]
    pub split_ratio: Option<f64>,
    #[serde(default)]
    pub header_px: Option<u32>,
    #[serde(default)]
    pub border_px: Option<u32>,
    #[serde(default)]
    pub layout_script: Option<LayoutScriptConfig>,
    pub tiles: Vec<SurfaceTileConfig>,
}

impl SurfacePlan {
    /// Loads and validates a [`SurfacePlan`] from a JSON file on disk.
    pub fn load_from_file(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|err| format!("failed to read surface plan {}: {err}", path.display()))?;
        Self::from_json_str(&raw)
    }

    /// Parses and validates a [`SurfacePlan`] from a JSON string.
    /// Forward-compatible: unknown fields are ignored rather than rejecting newer configs.
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let plan: Self = serde_json::from_str(raw)
            .map_err(|err| format!("invalid surface plan JSON: {err}"))?;
        plan.validate()?;
        Ok(plan)
    }

    /// Parses the concise CLI `--surfaces` shorthand, e.g.:
    /// `"display:primary,phone:auto,camera:test:desk"` or `"split@0.7:display:primary,phone:auto"`.
    pub fn from_spec_str(spec: &str) -> Result<Self, String> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err("surface spec must not be empty".to_owned());
        }

        // Optional leading `<layout>[@<ratio>];` or `<layout>[@<ratio>]:` prefix.
        let mut layout = SurfaceLayoutKind::Auto;
        let mut split_ratio = None;
        let parse_layout_prefix = |head: &str| -> Result<(SurfaceLayoutKind, Option<f64>), String> {
            let (layout_tok, ratio_tok) = match head.split_once('@') {
                Some((l, r)) => (l.trim(), Some(r.trim())),
                None => (head.trim(), None),
            };
            let parsed_layout = SurfaceLayoutKind::parse(layout_tok).ok_or_else(|| {
                "unsupported layout prefix in --surfaces spec (expected auto, single, split, grid, strip, or custom)"
                    .to_owned()
            })?;
            let parsed_ratio = match ratio_tok {
                Some(r) => Some(r.parse::<f64>().map_err(|_| {
                    "invalid split_ratio in --surfaces spec (expected finite number in (0.0, 1.0))"
                        .to_owned()
                })?),
                None => None,
            };
            Ok((parsed_layout, parsed_ratio))
        };
        let entries_part = if let Some((head, rest)) = trimmed.split_once(';') {
            let (l, r) = parse_layout_prefix(head)?;
            layout = l;
            split_ratio = r;
            rest
        } else if let Some((head, rest)) = trimmed.split_once(':')
            && SurfaceLayoutKind::parse(head.split_once('@').map_or(head, |(l, _)| l).trim())
                .is_some()
        {
            let (l, r) = parse_layout_prefix(head)?;
            layout = l;
            split_ratio = r;
            rest
        } else {
            trimmed
        };

        let mut desktop_idx = 0usize;
        let mut phone_idx = 0usize;
        let mut remote_idx = 0usize;
        let mut cam_idx = 0usize;
        let mut script_idx = 0usize;
        let mut tiles = Vec::new();

        for raw_entry in entries_part.split(',') {
            let entry = raw_entry.trim();
            if entry.is_empty() {
                continue;
            }
            // Optional `ID=ref` syntax, e.g. `P1=phone:auto`. Only treat `=` as
            // an ID separator when the left-hand side contains no `:` so source
            // refs such as `camera:ffmpeg:video=USB` stay intact.
            let (explicit_id, source_ref) = if let Some((lhs, rhs)) = entry.split_once('=') {
                let id = lhs.trim();
                let src = rhs.trim();
                if !id.is_empty() && !id.contains(':') && !src.is_empty() {
                    (Some(id.to_owned()), src.to_owned())
                } else {
                    (None, entry.to_owned())
                }
            } else {
                (None, entry.to_owned())
            };

            let (auto_id, default_mode) = if source_ref.eq_ignore_ascii_case("display")
                || strip_prefix_ascii_ci(&source_ref, "display:").is_some()
            {
                desktop_idx += 1;
                (format!("S{desktop_idx}"), Some("direct".to_owned()))
            } else if source_ref.eq_ignore_ascii_case("phone")
                || strip_prefix_ascii_ci(&source_ref, "phone:").is_some()
            {
                phone_idx += 1;
                (format!("P{phone_idx}"), Some("direct".to_owned()))
            } else if source_ref.eq_ignore_ascii_case("remote")
                || strip_prefix_ascii_ci(&source_ref, "remote:").is_some()
            {
                remote_idx += 1;
                (format!("R{remote_idx}"), Some("direct".to_owned()))
            } else if strip_prefix_ascii_ci(&source_ref, "camera:").is_some() {
                cam_idx += 1;
                (format!("CAM{cam_idx}"), Some("observe".to_owned()))
            } else if strip_prefix_ascii_ci(&source_ref, "script:").is_some() {
                script_idx += 1;
                (format!("SCR{script_idx}"), None)
            } else {
                return Err(format!(
                    "unsupported surface reference {:?}; expected display:*, phone:*, remote:*, camera:*, or script:*",
                    redact_source_ref(&source_ref)
                ));
            };

            let id = explicit_id.unwrap_or(auto_id);
            tiles.push(SurfaceTileConfig {
                id,
                source_ref,
                label: None,
                mode: default_mode,
                rotation: None,
                rect: None,
                rect_px: None,
                z: None,
                header_px: None,
                script: None,
                poll_interval_ms: None,
                stale_after_ms: None,
            });
        }

        let plan = Self {
            layout,
            main: tiles.first().map(|t| t.id.clone()),
            split_ratio,
            header_px: None,
            border_px: None,
            layout_script: None,
            tiles,
        };
        plan.validate()?;
        Ok(plan)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.tiles.is_empty() {
            return Err("surface plan must contain at least one tile".to_owned());
        }
        let mut seen = std::collections::HashSet::new();
        for tile in &self.tiles {
            let id = tile.id.trim();
            if id.is_empty() {
                return Err("surface plan tile id must not be empty".to_owned());
            }
            if !seen.insert(id.to_ascii_lowercase()) {
                return Err(format!("duplicate tile id {id:?} in surface plan"));
            }
            let _ = tile.parsed_rotation()?;
            if tile.source_ref.trim().is_empty() {
                return Err(format!("tile {id:?} has empty source ref"));
            }
            if tile.source_ref.trim().to_ascii_lowercase().starts_with("script:")
                && tile.script.is_none()
            {
                return Err(format!(
                    "tile {id:?} references `script:*` but is missing `script.capture_cmd`"
                ));
            }
        }
        if let Some(ratio) = self.split_ratio
            && (!ratio.is_finite() || ratio <= 0.0 || ratio >= 1.0)
        {
            return Err(format!(
                "split_ratio {ratio} must be finite and within (0.0, 1.0)"
            ));
        }
        Ok(())
    }

    /// True iff at least one tile requests the local desktop (`display:*`).
    /// When `false`, Skydive skips all local E1 probing, input binding, and E1 emergency stop.
    #[must_use]
    pub fn includes_local_desktop(&self) -> bool {
        self.tiles.iter().any(SurfaceTileConfig::is_local_desktop)
    }
}

#[derive(Deserialize)]
struct LayoutScriptOutput {
    tiles: Vec<LayoutScriptTileOut>,
}

#[derive(Deserialize)]
struct LayoutScriptTileOut {
    id: String,
    #[serde(default)]
    rect: Option<NormRectSpec>,
    #[serde(default)]
    rect_px: Option<PixelRectSpec>,
    #[serde(default)]
    z: Option<i32>,
    #[serde(default)]
    header_px: Option<u32>,
}

/// Executes a user-configured `layout_script` via stdin/stdout JSON and merges its
/// returned rectangles/z-order/header overrides onto `inputs`.
pub async fn execute_layout_script(
    cfg: &LayoutScriptConfig,
    canvas: (u32, u32),
    inputs: &[TileLayoutInput],
) -> Result<Vec<TileLayoutInput>, String> {
    let cancel = CancellationToken::new();
    execute_layout_script_cancellable(cfg, canvas, inputs, &cancel).await
}

/// Cancellable variant of [`execute_layout_script`] supervised by a Win32 Job Object
/// (killing descendant processes on timeout or cancellation) with `stdin` included
/// inside the same timeout budget.
pub async fn execute_layout_script_cancellable(
    cfg: &LayoutScriptConfig,
    canvas: (u32, u32),
    inputs: &[TileLayoutInput],
    cancel: &CancellationToken,
) -> Result<Vec<TileLayoutInput>, String> {
    let command = cfg.command.trim();
    if command.is_empty() {
        return Err("layout_script.command must not be empty".to_owned());
    }

    let payload = json!({
        "canvas": [canvas.0, canvas.1],
        "tiles": inputs.iter().map(|t| {
            let (sw, sh) = t.transform.source.presented_size();
            json!({
                "id": t.tile.as_str(),
                "ref_kind": t.kind.as_str(),
                "native_size": [sw, sh],
                "rotation": t.transform.source.rotation.degrees(),
                "mode": t.role.as_str(),
                "state": t.status.as_str(),
            })
        }).collect::<Vec<Value>>(),
    });
    let stdin_bytes = serde_json::to_vec(&payload)
        .map_err(|err| format!("failed to serialize layout_script input: {err}"))?;

    let timeout_ms = cfg.timeout_ms.unwrap_or(DEFAULT_LAYOUT_SCRIPT_TIMEOUT_MS);
    let timeout = (timeout_ms > 0).then(|| Duration::from_millis(timeout_ms));
    let output = run_supervised_subprocess(command, &cfg.args, Some(&stdin_bytes), timeout, cancel)
        .await
        .map_err(|err| format!("layout_script {}: {}", err.code, err.message))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "layout_script exited with status {}: {}",
            output.status,
            stderr.trim()
        ));
    }

    let parsed: LayoutScriptOutput = serde_json::from_slice(&output.stdout).map_err(|err| {
        let stdout = String::from_utf8_lossy(&output.stdout);
        format!("layout_script returned invalid JSON: {err} (stdout: {stdout})")
    })?;

    let mut by_id: HashMap<String, LayoutScriptTileOut> = HashMap::new();
    for item in parsed.tiles {
        by_id.insert(item.id.to_ascii_lowercase(), item);
    }

    let mut merged = Vec::with_capacity(inputs.len());
    for orig in inputs {
        let key = orig.tile.as_str().to_ascii_lowercase();
        let Some(spec) = by_id.remove(&key) else {
            return Err(format!(
                "layout_script output omitted tile {:?}",
                orig.tile.as_str()
            ));
        };
        let custom_rect = if let Some(px) = spec.rect_px {
            CustomTileRect::Pixels {
                x: px.x,
                y: px.y,
                w: px.w,
                h: px.h,
            }
        } else if let Some(norm) = spec.rect {
            CustomTileRect::Normalized {
                x: norm.x,
                y: norm.y,
                w: norm.w,
                h: norm.h,
            }
        } else {
            return Err(format!(
                "layout_script tile {:?} missing `rect` or `rect_px`",
                orig.tile.as_str()
            ));
        };
        // Validate eagerly against canvas bounds so invalid script outputs fail loudly.
        custom_rect.resolve(canvas).map_err(|err| {
            format!(
                "layout_script tile {:?} invalid geometry: {err}",
                orig.tile.as_str()
            )
        })?;
        let mut updated = orig.clone();
        updated.custom_rect = Some(custom_rect);
        if let Some(z) = spec.z {
            updated.z = z;
        }
        if let Some(h) = spec.header_px {
            updated.header_px = Some(h);
        }
        merged.push(updated);
    }

    Ok(merged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_brain::skydive::{
        ControlDomain, SceneCompileOptions, SourceGeometry, SurfaceId, SurfaceKind, TileBinding,
        TileId, TileStatus, ViewTransform, compile_scene_map_checked,
    };

    #[test]
    fn shorthand_spec_parses_mixed_and_phone_only_plans() {
        let mixed = SurfacePlan::from_spec_str("display:primary,phone:auto,camera:test:desk")
            .expect("valid mixed spec");
        assert!(mixed.includes_local_desktop());
        assert_eq!(mixed.tiles.len(), 3);
        assert_eq!(mixed.tiles[0].id, "S1");
        assert_eq!(mixed.tiles[1].id, "P1");
        assert_eq!(mixed.tiles[2].id, "CAM1");

        let phone_only = SurfacePlan::from_spec_str("phone:auto").expect("valid phone-only spec");
        assert!(!phone_only.includes_local_desktop());
        assert_eq!(phone_only.tiles.len(), 1);
        assert_eq!(phone_only.tiles[0].id, "P1");
    }

    #[tokio::test]
    async fn layout_script_real_subprocess_produces_valid_scene_and_rejects_errors() {
        let python = if cfg!(windows) { "python" } else { "python3" };
        // Probe python availability; skip gracefully only if missing in exotic CI.
        let mut probe = tokio::process::Command::new(python);
        probe.arg("--version");
        super::super::configure_hidden_command(&mut probe);
        if probe.output().await.is_err() {
            return;
        }

        let inputs = vec![
            TileLayoutInput {
                tile: TileId::new("S1"),
                label: "Desktop".to_owned(),
                kind: SurfaceKind::LocalDesktop,
                binding: TileBinding {
                    surface: SurfaceId::new("display:primary"),
                    domain: ControlDomain::new("local:desktop"),
                    incarnation: 1,
                    geometry_rev: 1,
                },
                role: HitRole::Direct,
                status: TileStatus::Live,
                transform: ViewTransform::new(SourceGeometry::full_screen(1920, 1080)),
                z: 0,
                custom_rect: None,
                header_px: None,
            },
            TileLayoutInput {
                tile: TileId::new("P1"),
                label: "Phone".to_owned(),
                kind: SurfaceKind::AndroidPhone,
                binding: TileBinding {
                    surface: SurfaceId::new("phone:phone-sim-01"),
                    domain: ControlDomain::new("phone:phone-sim-01"),
                    incarnation: 1,
                    geometry_rev: 1,
                },
                role: HitRole::Direct,
                status: TileStatus::Live,
                transform: ViewTransform::new(SourceGeometry::full_screen(1080, 2400)),
                z: 0,
                custom_rect: None,
                header_px: None,
            },
        ];

        // Positive case: real Python script reads stdin JSON and outputs 70/30 custom layout with z-order.
        let good_script = r#"
import json, sys
inp = json.load(sys.stdin)
assert inp["canvas"] == [1280, 720]
assert len(inp["tiles"]) == 2
out = {
  "tiles": [
    {"id": "S1", "rect": {"x": 0.0, "y": 0.0, "w": 0.7, "h": 1.0}, "z": 0, "header_px": 20},
    {"id": "P1", "rect_px": {"x": 896, "y": 0, "w": 384, "h": 720}, "z": 2, "header_px": 16}
  ]
}
json.dump(out, sys.stdout)
"#;
        let cfg = LayoutScriptConfig {
            command: python.to_owned(),
            args: vec!["-c".to_owned(), good_script.to_owned()],
            timeout_ms: Some(5_000),
        };
        let merged = execute_layout_script(&cfg, (1280, 720), &inputs)
            .await
            .expect("layout_script should succeed");
        let mut opts = SceneCompileOptions::new((1280, 720));
        opts.layout = SurfaceLayoutKind::Custom;
        let scene = compile_scene_map_checked(&merged, &opts).expect("valid custom SceneMap");
        assert_eq!(scene.tile("S1").unwrap().outer.width, 896);
        assert_eq!(scene.tile("P1").unwrap().outer.x, 896);
        assert_eq!(scene.tile("P1").unwrap().outer.width, 384);
        assert_eq!(scene.tile("P1").unwrap().z, 2);
        assert_eq!(scene.tile("P1").unwrap().header.height, 16);

        // Negative case 1: non-zero exit produces clear error.
        let bad_exit = LayoutScriptConfig {
            command: python.to_owned(),
            args: vec!["-c".to_owned(), "import sys; sys.stderr.write('boom'); sys.exit(2)".to_owned()],
            timeout_ms: Some(5_000),
        };
        let err = execute_layout_script(&bad_exit, (1280, 720), &inputs)
            .await
            .expect_err("non-zero script must fail");
        assert!(err.contains("boom"), "unexpected error: {err}");

        // Negative case 2: out-of-bounds rectangle from script MUST be rejected.
        let oob_script = r#"
import json, sys
json.dump({"tiles": [
  {"id": "S1", "rect": {"x": 0.0, "y": 0.0, "w": 1.2, "h": 1.0}},
  {"id": "P1", "rect": {"x": 0.0, "y": 0.0, "w": 0.5, "h": 1.0}}
]}, sys.stdout)
"#;
        let bad_oob = LayoutScriptConfig {
            command: python.to_owned(),
            args: vec!["-c".to_owned(), oob_script.to_owned()],
            timeout_ms: Some(5_000),
        };
        assert!(execute_layout_script(&bad_oob, (1280, 720), &inputs).await.is_err());
    }

    #[tokio::test]
    async fn m8_layout_script_timeout_kills_grandchild_tree_and_shorthand_colon_equals() {
        // Shorthand `split@0.7:` prefix and `=` inside source ref must parse accurately.
        let parsed = SurfacePlan::from_spec_str(
            "split@0.7:display:primary,camera:ffmpeg:video=USB",
        )
        .expect("colon prefix + source equals");
        assert_eq!(parsed.layout, SurfaceLayoutKind::Split);
        assert_eq!(parsed.split_ratio, Some(0.7));
        assert_eq!(parsed.tiles.len(), 2);
        assert_eq!(parsed.tiles[1].id, "CAM1");
        assert_eq!(parsed.tiles[1].source_ref, "camera:ffmpeg:video=USB");

        let python = if cfg!(windows) { "python" } else { "python3" };
        let mut probe = tokio::process::Command::new(python);
        probe.arg("--version");
        super::super::configure_hidden_command(&mut probe);
        if probe.output().await.is_err() {
            return;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("grandchild.pid");
        let hanging_script = format!(
            concat!(
                "import subprocess, sys, time\n",
                "p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'])\n",
                "open(r'{}', 'w').write(str(p.pid))\n",
                "p.wait()\n"
            ),
            pid_file.display()
        );
        let inputs = vec![TileLayoutInput {
            tile: TileId::new("A"),
            label: "A".to_owned(),
            kind: SurfaceKind::Custom,
            binding: TileBinding {
                surface: SurfaceId::new("script:a"),
                domain: ControlDomain::new("script:A"),
                incarnation: 1,
                geometry_rev: 1,
            },
            role: HitRole::Direct,
            status: TileStatus::Live,
            transform: ViewTransform::new(SourceGeometry::full_screen(640, 360)),
            z: 0,
            custom_rect: None,
            header_px: None,
        }];
        let cfg = LayoutScriptConfig {
            command: python.to_owned(),
            args: vec!["-c".to_owned(), hanging_script],
            timeout_ms: Some(700),
        };
        let err = execute_layout_script(&cfg, (640, 360), &inputs)
            .await
            .expect_err("hanging layout_script must time out");
        assert!(err.contains("timeout"), "expected timeout error, got: {err}");

        // On Windows, verify via Win32 Job termination that the grandchild PID is dead.
        #[cfg(windows)]
        if let Ok(pid_txt) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = pid_txt.trim().parse::<u32>()
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let mut check = tokio::process::Command::new("tasklist");
            check.args(["/FI", &format!("PID eq {pid}"), "/NH"]);
            super::super::configure_hidden_command(&mut check);
            let out = check.output().await.expect("tasklist");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                !stdout.contains(&pid.to_string()),
                "M8 regression: grandchild PID {pid} survived layout_script timeout: {stdout}"
            );
        }
    }

    #[tokio::test]
    async fn gate_purge_plan_preserves_camera_paths_full_stdout_and_open_split_ratio() {
        // 1. redact_source_ref preserves camera:file full path & camera:ffmpeg params while
        //    still redacting URL credentials (`scheme://user:pass@host`).
        assert_eq!(
            redact_source_ref("camera:file:C:\\Users\\demo\\clips\\desk.png"),
            "camera:file:C:\\Users\\demo\\clips\\desk.png"
        );
        assert_eq!(
            redact_source_ref("camera:ffmpeg:-f dshow -i video=USB Camera"),
            "camera:ffmpeg:-f dshow -i video=USB Camera"
        );
        assert_eq!(
            redact_source_ref("camera:ffmpeg:rtsp://alice:s3cr3t@10.0.0.5:554/stream1"),
            "camera:ffmpeg:rtsp://<redacted>@10.0.0.5:554/stream1"
        );

        // 2. split_ratio accepts open interval (0.0, 1.0) including 0.05 and 0.95, rejects 0.0 and 1.0.
        let narrow = SurfacePlan::from_spec_str("split@0.05:display:primary,camera:test:a")
            .expect("0.05 within (0.0, 1.0)");
        assert_eq!(narrow.split_ratio, Some(0.05));
        let wide = SurfacePlan::from_spec_str("split@0.95:display:primary,camera:test:a")
            .expect("0.95 within (0.0, 1.0)");
        assert_eq!(wide.split_ratio, Some(0.95));
        assert!(SurfacePlan::from_spec_str("split@0.0:display:primary,camera:test:a").is_err());
        assert!(SurfacePlan::from_spec_str("split@1.0:display:primary,camera:test:a").is_err());

        // 3. Invalid layout_script stdout > 240 chars is preserved verbatim (no 240-char truncation).
        let python = if cfg!(windows) { "python" } else { "python3" };
        let mut probe = tokio::process::Command::new(python);
        probe.arg("--version");
        super::super::configure_hidden_command(&mut probe);
        if probe.output().await.is_ok() {
            let tail_marker = "DIAG_TAIL_END_MARKER_400";
            let long_script = format!("print('X' * 320 + '{tail_marker}')");
            let inputs = vec![TileLayoutInput {
                tile: TileId::new("A"),
                label: "A".to_owned(),
                kind: SurfaceKind::Custom,
                binding: TileBinding {
                    surface: SurfaceId::new("script:a"),
                    domain: ControlDomain::new("script:A"),
                    incarnation: 1,
                    geometry_rev: 1,
                },
                role: HitRole::Direct,
                status: TileStatus::Live,
                transform: ViewTransform::new(SourceGeometry::full_screen(640, 360)),
                z: 0,
                custom_rect: None,
                header_px: None,
            }];
            let cfg = LayoutScriptConfig {
                command: python.to_owned(),
                args: vec!["-c".to_owned(), long_script],
                timeout_ms: Some(5_000),
            };
            let err = execute_layout_script(&cfg, (640, 360), &inputs)
                .await
                .expect_err("invalid JSON must fail");
            assert!(
                err.contains(tail_marker),
                "layout_script error must NOT truncate stdout at 240 chars: {err}"
            );
        }
    }
}
