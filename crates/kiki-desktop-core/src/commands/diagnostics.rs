//! Logs, the redacted diagnostics export and external links.

use std::fs;

use deskdive::config::{SkydiveAccessMethod, SkydiveMediaMode};
use rust_cua::redact::redact_text;
use serde::{Deserialize, Serialize};

use super::{CONFIG_FILE_NAME, DesktopAppState, unix_millis, utc_now_iso8601};
use crate::skydive_oauth;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenExternalUrlReceipt {
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopLogTailReceipt {
    pub ok: bool,
    pub path: String,
    pub lines: Vec<String>,
    pub truncated: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveDiagnosticReceipt {
    pub saved: bool,
    pub path: String,
}

pub async fn export_redacted_diagnostics(
    state: &DesktopAppState,
) -> Result<String, String> {
    let config_dir = state.config_dir.clone();
    tokio::task::spawn_blocking(move || {
        let local = DesktopAppState::with_config_dir(config_dir);
        export_redacted_diagnostics_inner(&local)
    })
    .await
    .map_err(|err| format!("导出诊断信息任务异常：{err}"))?
}

pub fn export_redacted_diagnostics_inner(state: &DesktopAppState) -> Result<String, String> {
    let (config, legacy_fallback, load_err) = state.load_config_checked();
    let (delivery_mode_value, tts_backend_value) = match config.resolve_delivery(None, None, false) {
        Ok(resolved) => (
            serde_json::to_value(resolved.effective.mode).unwrap_or_else(|_| serde_json::json!("unknown")),
            serde_json::to_value(resolved.effective.tts.backend).unwrap_or_else(|_| serde_json::json!("unknown")),
        ),
        Err(_) => (serde_json::json!("unknown"), serde_json::json!("unknown")),
    };
    let media_mode_label = match config.ui.skydive_gateway.media_mode {
        SkydiveMediaMode::CprRelay => "中继传输",
        SkydiveMediaMode::Direct => "直连传输",
        SkydiveMediaMode::ServiceDefault => "跟随服务",
    };
    let access_method_label = match config.skydive.access_method {
        SkydiveAccessMethod::LocalOauth => "本机账号登录",
        SkydiveAccessMethod::Relay => "中转服务",
    };
    let enabled_plugins: Vec<String> = config
        .ui
        .plugins
        .enabled_plugins
        .iter()
        .filter(|id| !id.trim().is_empty())
        .take(32)
        .cloned()
        .collect();
    let oauth_signed_in = config
        .skydive
        .account_ref
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty())
        && skydive_oauth::oauth_token_present(&state.config_dir)
        && skydive_oauth::oauth_signed_in(&state.config_dir);
    let payload = serde_json::json!({
        "schema": "kiki-dive.diagnostics.v1",
        "generatedAt": utc_now_iso8601(),
        "configFile": CONFIG_FILE_NAME,
        "legacyConfigFallback": legacy_fallback,
        "configReadable": load_err.is_none(),
        "skydiveAccessMethod": access_method_label,
        "skydiveMediaMode": media_mode_label,
        "skydiveBaseUrlConfigured": !config.ui.skydive_gateway.base_url.trim().is_empty(),
        "defaultEngine": config.control.default_engine,
        "operationMode": config.control.coexistence.operation_mode,
        "autoYield": config.control.coexistence.auto_yield,
        "deadbandPx": config.control.coexistence.deadband_px,
        "executionMode": config.control.execution_mode,
        "refreshMode": config.ui.feedback.refresh_mode,
        "detectedMonitorHz": cua_hud_overlay::detect_primary_monitor_hz(),
        "deliveryEffectiveMode": delivery_mode_value,
        "ttsBackend": tts_backend_value,
        "mediaTransform": config.ui.media_transform,
        "enabledPlugins": enabled_plugins,
        "providersCount": config.providers.len(),
        "localOnly": config.local_only,
        "oauthSignedIn": oauth_signed_in,
    });
    serde_json::to_string_pretty(&payload).map_err(|_| "导出诊断信息失败。".to_owned())
}

pub async fn save_diagnostic_file(
    state: &DesktopAppState,
    content: Option<String>,
) -> Result<SaveDiagnosticReceipt, String> {
    let _ = content;
    let config_dir = state.config_dir.clone();
    tokio::task::spawn_blocking(move || {
        let local = DesktopAppState::with_config_dir(config_dir);
        save_diagnostic_file_impl(&local)
    })
    .await
    .map_err(|err| format!("保存诊断文件任务异常：{err}"))?
}

/// Writes only the host's authoritative whitelist diagnostic projection;
/// arbitrary caller-provided text is never persisted.
pub fn save_diagnostic_file_impl(state: &DesktopAppState) -> Result<SaveDiagnosticReceipt, String> {
    let projection = export_redacted_diagnostics_inner(state)?;
    let sanitized = redact_text(&projection);
    let dir = state.config_dir.join("diagnostics");
    fs::create_dir_all(&dir).map_err(|err| format!("创建诊断目录失败（{}）", err.kind()))?;
    let stamp = unix_millis();
    let mut path = dir.join(format!("diagnostic-{stamp}.json"));
    let mut suffix = 1u32;
    while path.exists() {
        path = dir.join(format!("diagnostic-{stamp}-{suffix}.json"));
        suffix += 1;
    }
    fs::write(&path, sanitized.as_bytes())
        .map_err(|err| format!("写入诊断文件失败（{}）", err.kind()))?;
    let readback = fs::read_to_string(&path)
        .map_err(|err| format!("校验诊断文件失败（{}）", err.kind()))?;
    if readback != sanitized {
        return Err("诊断文件写入校验未通过。".to_owned());
    }
    Ok(SaveDiagnosticReceipt {
        saved: true,
        path: path.display().to_string(),
    })
}

pub fn open_external_url(url: &str) -> OpenExternalUrlReceipt {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return OpenExternalUrlReceipt {
            ok: false,
            error: Some("链接地址无效。".to_owned()),
        };
    }
    let parsed = match url::Url::parse(trimmed) {
        Ok(u) => u,
        Err(_) => {
            return OpenExternalUrlReceipt {
                ok: false,
                error: Some("仅允许打开有效的 http:// 或 https:// 链接。".to_owned()),
            };
        }
    };
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return OpenExternalUrlReceipt {
            ok: false,
            error: Some("仅允许打开 http:// 或 https:// 链接。".to_owned()),
        };
    }
    if skydive_oauth::browser_launch_disabled() {
        return OpenExternalUrlReceipt {
            ok: false,
            error: Some("当前环境已通过 RUSTCUA_NO_BROWSER 禁用外部浏览器启动。".to_owned()),
        };
    }
    match skydive_oauth::open_url_in_browser(parsed.as_str()) {
        Ok(()) => OpenExternalUrlReceipt {
            ok: true,
            error: None,
        },
        Err(err) => OpenExternalUrlReceipt {
            ok: false,
            error: Some(err),
        },
    }
}

pub fn read_desktop_log_tail(
    state: &DesktopAppState,
    max_lines: Option<usize>,
) -> DesktopLogTailReceipt {
    // Sync stored credentials from `<config_dir>/env` so historical log lines are
    // scrubbed against saved secrets in addition to Bearer/header/JSON credential formats.
    rust_cua::redact::sync_redacted_secrets_from_dir(&state.config_dir);
    // `Some(0)` means read the full current log file without an arbitrary line cap;
    // `None` defaults to the trailing 200 lines, counted by real line breaks.
    let read_all = max_lines == Some(0);
    let limit = max_lines.unwrap_or(200);
    let primary = state.config_dir.join("run").join("desktop.log");
    let fallback = state.config_dir.join("desktop.log");
    let target = if primary.exists() {
        primary
    } else if fallback.exists() {
        fallback
    } else {
        primary
    };
    let path_str = target.display().to_string();
    if !target.exists() {
        return DesktopLogTailReceipt {
            ok: true,
            path: path_str,
            lines: Vec::new(),
            truncated: false,
            error: None,
        };
    }
    let mut file = match fs::File::open(&target) {
        Ok(f) => f,
        Err(err) => {
            return DesktopLogTailReceipt {
                ok: false,
                path: path_str,
                lines: Vec::new(),
                truncated: false,
                error: Some(format!("无法读取桌面日志（{}）", err.kind())),
            };
        }
    };
    use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom};
    if read_all {
        let mut reader = BufReader::new(file);
        let mut raw_line = Vec::new();
        let mut lines = Vec::new();
        loop {
            raw_line.clear();
            match reader.read_until(b'\n', &mut raw_line) {
                Ok(0) => break,
                Ok(_) => {
                    while matches!(raw_line.last(), Some(b'\n' | b'\r')) {
                        raw_line.pop();
                    }
                    let text = String::from_utf8_lossy(&raw_line);
                    lines.push(redact_text(&text));
                }
                Err(err) => {
                    return DesktopLogTailReceipt {
                        ok: false,
                        path: path_str,
                        lines: Vec::new(),
                        truncated: false,
                        error: Some(format!("读取桌面日志失败（{}）", err.kind())),
                    };
                }
            }
        }
        return DesktopLogTailReceipt {
            ok: true,
            path: path_str,
            lines,
            truncated: false,
            error: None,
        };
    }

    // Reverse-chunk seek from EOF for `lines > 0` so multi-MiB logs only scan and
    // redact the requested trailing lines instead of scanning the entire file.
    let file_len = match file.metadata() {
        Ok(meta) => meta.len(),
        Err(err) => {
            return DesktopLogTailReceipt {
                ok: false,
                path: path_str,
                lines: Vec::new(),
                truncated: false,
                error: Some(format!("读取桌面日志元数据失败（{}）", err.kind())),
            };
        }
    };
    if file_len == 0 {
        return DesktopLogTailReceipt {
            ok: true,
            path: path_str,
            lines: Vec::new(),
            truncated: false,
            error: None,
        };
    }

    const CHUNK_SIZE: u64 = 64 * 1024;
    let mut scan_end = file_len;
    if let Err(err) = file.seek(SeekFrom::Start(file_len - 1)) {
        return DesktopLogTailReceipt {
            ok: false,
            path: path_str,
            lines: Vec::new(),
            truncated: false,
            error: Some(format!("定位桌面日志尾部失败（{}）", err.kind())),
        };
    }
    let mut last_byte = [0u8; 1];
    if let Err(err) = file.read_exact(&mut last_byte) {
        return DesktopLogTailReceipt {
            ok: false,
            path: path_str,
            lines: Vec::new(),
            truncated: false,
            error: Some(format!("读取桌面日志尾部失败（{}）", err.kind())),
        };
    }
    if last_byte[0] == b'\n' {
        scan_end -= 1;
    }

    let mut newlines_found = 0usize;
    let mut tail_start = 0u64;
    let mut truncated = false;
    let mut pos = scan_end;
    let mut chunk = Vec::new();
    while pos > 0 {
        let start = pos.saturating_sub(CHUNK_SIZE);
        let len = (pos - start) as usize;
        chunk.resize(len, 0);
        if let Err(err) = file.seek(SeekFrom::Start(start)) {
            return DesktopLogTailReceipt {
                ok: false,
                path: path_str,
                lines: Vec::new(),
                truncated: false,
                error: Some(format!("倒读桌面日志定位失败（{}）", err.kind())),
            };
        }
        if let Err(err) = file.read_exact(&mut chunk) {
            return DesktopLogTailReceipt {
                ok: false,
                path: path_str,
                lines: Vec::new(),
                truncated: false,
                error: Some(format!("倒读桌面日志失败（{}）", err.kind())),
            };
        }
        let mut found_boundary = false;
        for idx in (0..len).rev() {
            if chunk[idx] == b'\n' {
                newlines_found += 1;
                if newlines_found == limit {
                    tail_start = start + idx as u64 + 1;
                    truncated = tail_start > 0;
                    found_boundary = true;
                    break;
                }
            }
        }
        if found_boundary {
            break;
        }
        pos = start;
    }

    if let Err(err) = file.seek(SeekFrom::Start(tail_start)) {
        return DesktopLogTailReceipt {
            ok: false,
            path: path_str,
            lines: Vec::new(),
            truncated: false,
            error: Some(format!("定位桌面日志起始行失败（{}）", err.kind())),
        };
    }
    let mut reader = BufReader::new(file.take(file_len - tail_start));
    let mut raw_line = Vec::new();
    let mut lines = Vec::with_capacity(limit.min(4096));
    loop {
        raw_line.clear();
        match reader.read_until(b'\n', &mut raw_line) {
            Ok(0) => break,
            Ok(_) => {
                while matches!(raw_line.last(), Some(b'\n' | b'\r')) {
                    raw_line.pop();
                }
                let text = String::from_utf8_lossy(&raw_line);
                lines.push(redact_text(&text));
            }
            Err(err) => {
                return DesktopLogTailReceipt {
                    ok: false,
                    path: path_str,
                    lines: Vec::new(),
                    truncated: false,
                    error: Some(format!("读取桌面日志失败（{}）", err.kind())),
                };
            }
        }
    }
    DesktopLogTailReceipt {
        ok: true,
        path: path_str,
        lines,
        truncated,
        error: None,
    }
}

pub async fn open_desktop_log_dir(state: &DesktopAppState) -> Result<(), String> {
    let dir = state.config_dir.join("run");
    fs::create_dir_all(&dir).map_err(|err| format!("创建日志目录失败（{}）", err.kind()))?;
    if skydive_oauth::browser_launch_disabled() {
        return Err("当前环境已通过 RUSTCUA_NO_BROWSER 禁用打开外部目录。".to_owned());
    }
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut cmd = std::process::Command::new("explorer.exe");
        cmd.arg(&dir);
        cmd
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut cmd = std::process::Command::new("open");
        cmd.arg(&dir);
        cmd
    };
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let mut command = {
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(&dir);
        cmd
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|_| "无法打开日志目录，请手动前往该目录。".to_owned())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use deskdive::config::AppConfig;

    use super::*;
    use crate::commands::save_secret_impl;

    #[test]
    fn save_diagnostic_file_redacts_secrets_and_writes_to_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        let key_name = format!(
            "DESKDIVE_TEST_DIAG_KEY_{}_{}",
            std::process::id(),
            unix_millis()
        );
        let mut cfg = AppConfig::default();
        cfg.ui.skydive_gateway.key_env = Some(key_name);
        state.save_config(&cfg).expect("seed config");
        let stored_secret = "sk-live-sentinel-stored-9f3a2b7c";
        save_secret_impl(&state, "skydive_relay", stored_secret).expect("save secret");

        let export = export_redacted_diagnostics_inner(&state).expect("export diagnostics");
        assert!(export.contains("kiki-dive.diagnostics.v1"));
        assert!(export.contains("\"providersCount\""));
        assert!(!export.contains(stored_secret), "diagnostics export leaked stored secret");

        let receipt = save_diagnostic_file_impl(&state).expect("save diagnostic");
        assert!(receipt.saved);
        let path = PathBuf::from(&receipt.path);
        assert!(path.exists(), "diagnostic file must exist at {}", receipt.path);
        assert!(path.starts_with(state.config_dir.join("diagnostics")));
        let file_name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
        assert!(file_name.starts_with("diagnostic-") && file_name.ends_with(".json"));

        let readback = fs::read_to_string(&path).expect("read diagnostic");
        assert!(readback.contains("kiki-dive.diagnostics.v1"));
        assert!(readback.contains("\"providersCount\""));
        assert!(!readback.contains(stored_secret), "stored secret leaked into diagnostic file");
        assert!(!readback.contains("sk-live-sentinel"), "diagnostic must come from whitelist projection only");
        let parsed: serde_json::Value = serde_json::from_str(&readback).expect("valid JSON");
        assert_eq!(
            parsed.get("schema").and_then(|value| value.as_str()),
            Some("kiki-dive.diagnostics.v1")
        );
    }
}
