//! Screenshots stored with a session.

use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
};

use base64::Engine as _;
use serde_json::Value;

use super::{
    SessionMediaPayload, TraceMediaRef, describe::describe_media_source, run_dir_from_state,
    validate_safe_id,
};
use crate::commands::DesktopAppState;

const MEDIA_MISSING: &str = "这张截图已不在磁盘上。";

pub(super) fn parse_media_ref_from_event(run_dir: &Path, ev: &Value, seq: u64, ts: u64) -> TraceMediaRef {
    let rel_path = ev
        .get("rel_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let persist_error = ev
        .get("persist_error")
        .and_then(Value::as_str)
        .map(|_| "这张截图没有保存成功".to_owned());
    let source = ev
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("desktop_observe");
    let persisted_flag = ev.get("persisted").and_then(Value::as_bool);
    let available_on_disk = persisted_flag != Some(false)
        && !rel_path.is_empty()
        && run_dir
            .join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR))
            .is_file();
    TraceMediaRef {
        media_id: ev
            .get("media_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        rel_path,
        mime_type: ev
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or("image/jpeg")
            .to_owned(),
        width: ev
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0),
        height: ev
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0),
        bytes: ev.get("bytes").and_then(Value::as_u64).unwrap_or(0),
        observation_id: ev.get("observation_id").and_then(Value::as_u64),
        monitor_id: ev
            .get("monitor_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        source: source.to_owned(),
        roi: ev.get("roi").filter(|v| !v.is_null()).cloned(),
        source_bounds: ev
            .get("source_bounds")
            .filter(|v| !v.is_null())
            .cloned(),
        turn_id: ev
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        tool_call_id: ev
            .get("tool_call_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        label: describe_media_source(source).to_owned(),
        seq,
        timestamp_ms: ts,
        available_on_disk,
        persist_error,
        click_point: None,
    }
}

pub fn read_agent_session_media_in_dir(
    run_dir: &Path,
    session_id: &str,
    media_id: &str,
) -> Result<SessionMediaPayload, String> {
    validate_safe_id(session_id.trim())?;
    validate_safe_id(media_id.trim())?;
    let session_id = session_id.trim();
    let media_id = media_id.trim();

    let session_media_dir = run_dir.join("media").join(session_id);
    let canonical_dir =
        fs::canonicalize(&session_media_dir).map_err(|_| MEDIA_MISSING.to_owned())?;

    let mut candidate: Option<PathBuf> = None;
    for ext in ["jpg", "jpeg", "png", "webp"] {
        let p = canonical_dir.join(format!("{media_id}.{ext}"));
        if p.is_file() {
            candidate = Some(p);
            break;
        }
    }
    if candidate.is_none()
        && let Ok(entries) = fs::read_dir(&canonical_dir)
    {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.file_stem().and_then(|s| s.to_str()) == Some(media_id)
            {
                candidate = Some(p);
                break;
            }
        }
    }
    let path = candidate.ok_or_else(|| MEDIA_MISSING.to_owned())?;

    let canonical_file = fs::canonicalize(&path)
        .map_err(|err| format!("无法读取这张截图：{err}"))?;
    if !canonical_file.starts_with(&canonical_dir) {
        return Err("这张截图不在会话目录里，没有打开。".to_owned());
    }
    let raw_bytes = fs::read(&canonical_file)
        .map_err(|err| format!("无法读取这张截图：{err}"))?;
    // S0-2: Reuse the locked `image` crate for header-only format & dimension inspection.
    let reader = image::ImageReader::new(Cursor::new(&raw_bytes))
        .with_guessed_format()
        .map_err(|err| format!("认不出这张截图的格式：{err}"))?;
    let mime_type = reader
        .format()
        .map(|fmt| fmt.to_mime_type().to_owned())
        .unwrap_or_else(|| {
            if canonical_file
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("png"))
            {
                "image/png".to_owned()
            } else {
                "image/jpeg".to_owned()
            }
        });
    let (width, height) = reader.into_dimensions().unwrap_or((0, 0));
    let encoded = base64::engine::general_purpose::STANDARD.encode(&raw_bytes);
    let data_url = format!("data:{mime_type};base64,{encoded}");

    Ok(SessionMediaPayload {
        media_id: media_id.to_owned(),
        mime_type,
        data_url,
        width,
        height,
        bytes: raw_bytes.len() as u64,
    })
}

pub async fn read_agent_session_media(
    state: &DesktopAppState,
    session_id: String,
    media_id: String,
) -> Result<SessionMediaPayload, String> {
    let run_dir = run_dir_from_state(state);
    tokio::task::spawn_blocking(move || {
        read_agent_session_media_in_dir(&run_dir, &session_id, &media_id)
    })
    .await
    .map_err(|err| format!("读取截图中断：{err}"))?
}
