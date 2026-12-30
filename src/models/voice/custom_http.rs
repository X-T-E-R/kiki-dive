//! Zero-gate custom HTTP API ASR/TTS execution adapter.
//!
//! Any HTTP method, any endpoint (localhost, loopback, LAN, public HTTP/HTTPS), any custom
//! header, template, TLS mode, proxy, redirects, and timeout chosen by the user is honored
//! verbatim. No HTTPS-only rule, no private-IP/localhost blacklist, no forced auth header.
//! `timeout_ms == 0` installs no timeout future and never sets a reqwest client timeout.
//! Every non-2xx / connection / parse error is scrubbed with `redact_voice_text` so upstream
//! 401/500 bodies echoing tokens never leak a secret.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use kiki_dive_contract::voice_hub::{
    HttpBodySpec, HttpResponseSpec, HttpSpec, HttpTlsMode, PcmSampleFormat, ScriptAudioFormat,
};
use futures::StreamExt;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::multipart::{Form, Part};
use reqwest::{Client, Method, RequestBuilder, Response};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::models::brain::transport::{SseFrame, SseRecordReader};
use crate::models::tts::{
    TTS_SAMPLE_RATE_HZ, TtsSynthesisRequest, resolve_openai_speech_endpoint,
};
use crate::models::{Ctx, Input, ModelError, Output, Pcm, SpeechEvent};

use super::audio_norm::encode_pcm16_wav;
use super::custom_script::{
    CancelOnDrop, GuardedStream, PcmChunk, PcmChunkStream, StageFailure, Stop, StreamingAudioDecoder,
    decode_whole_chunk, json_pointer_string, pcm16_to_le_bytes, send_chunk, spawn_segmented_asr,
    stop_failure, substitute_placeholders,
};
use super::definitions::redact_voice_text;

const TTS_STREAM_CHANNEL_CAPACITY: usize = 4;

// ───────────────────────── Secret extraction & redaction ─────────────────────────

fn extract_spec_secrets(spec: &HttpSpec) -> Vec<String> {
    fn push_secret(out: &mut Vec<String>, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.len() >= 4
            && !(trimmed.starts_with('{') && trimmed.ends_with('}'))
            && !out.iter().any(|existing| existing == trimmed)
        {
            out.push(trimmed.to_owned());
        }
    }
    fn collect_json_strings(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::String(text) => {
                let trimmed = text.trim();
                push_secret(out, trimmed);
                let lower = trimmed.to_ascii_lowercase();
                for scheme in ["bearer ", "basic ", "token "] {
                    if lower.starts_with(scheme) {
                        push_secret(out, &trimmed[scheme.len()..]);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    collect_json_strings(item, out);
                }
            }
            Value::Object(map) => {
                for (_, nested) in map {
                    collect_json_strings(nested, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for header in &spec.headers {
        let value = header.value.trim();
        push_secret(&mut out, value);
        let lower = value.to_ascii_lowercase();
        for scheme in ["bearer ", "basic ", "token "] {
            if lower.starts_with(scheme) {
                push_secret(&mut out, &value[scheme.len()..]);
            }
        }
    }
    if let Ok(url) = url::Url::parse(&spec.endpoint) {
        if let Some(password) = url.password() {
            push_secret(&mut out, password);
        }
        for (_, value) in url.query_pairs() {
            push_secret(&mut out, &value);
        }
    }
    if let Some(proxy) = &spec.proxy
        && let Ok(url) = url::Url::parse(proxy)
        && let Some(password) = url.password()
    {
        push_secret(&mut out, password);
    }
    match &spec.body {
        HttpBodySpec::Json { template } => collect_json_strings(template, &mut out),
        HttpBodySpec::Multipart { fields, .. } | HttpBodySpec::Form { fields } => {
            for value in fields.values() {
                push_secret(&mut out, value);
            }
        }
        HttpBodySpec::Raw { template, .. } | HttpBodySpec::Text { template, .. } => {
            if let Ok(parsed) = serde_json::from_str::<Value>(template) {
                collect_json_strings(&parsed, &mut out);
            }
        }
    }
    if let Some(extra) = &spec.extra_json {
        collect_json_strings(extra, &mut out);
    }
    out
}

fn redact_failure(failure: StageFailure, secrets: &[String]) -> StageFailure {
    StageFailure {
        message: redact_voice_text(&failure.message, secrets),
        ..failure
    }
}

fn effective_secrets(caller: &[String], spec: &HttpSpec, extra: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let add = |out: &mut Vec<String>, value: &str| {
        if !value.is_empty() && !out.iter().any(|existing| existing == value) {
            out.push(value.to_owned());
        }
    };
    for secret in caller {
        add(&mut out, secret);
    }
    for secret in extract_spec_secrets(spec) {
        add(&mut out, &secret);
    }
    for secret in extra {
        add(&mut out, secret);
    }
    out
}

// ───────────────────────── Request construction ─────────────────────────

#[derive(Clone, Default)]
struct HttpBindings {
    text: String,
    model: String,
    voice: String,
    sample_rate: u32,
    channels: u16,
    audio_base64: Option<String>,
}

impl HttpBindings {
    fn placeholders(&self) -> BTreeMap<&'static str, String> {
        BTreeMap::from([
            ("audio_base64", self.audio_base64.clone().unwrap_or_default()),
            ("text", self.text.clone()),
            ("model", self.model.clone()),
            ("voice", self.voice.clone()),
            ("sample_rate", self.sample_rate.to_string()),
            ("channels", self.channels.to_string()),
            ("audio_path", String::new()),
            ("output_path", String::new()),
        ])
    }
}

#[derive(Clone)]
struct AudioInputs {
    wav_bytes: Vec<u8>,
    pcm_bytes: Vec<u8>,
}

impl AudioInputs {
    fn from_pcm_16k(pcm: &[i16]) -> Result<Self, StageFailure> {
        let wav_bytes = encode_pcm16_wav(pcm, 16_000).map_err(|err| {
            StageFailure::new("decode", "encode_failed", err.to_string(), false)
        })?;
        Ok(Self {
            wav_bytes,
            pcm_bytes: pcm16_to_le_bytes(pcm),
        })
    }
}

fn response_audio_spec(response: &HttpResponseSpec) -> (Option<u32>, Option<u16>) {
    match response {
        HttpResponseSpec::Audio {
            sample_rate_hz,
            channels,
            ..
        }
        | HttpResponseSpec::JsonBase64Audio {
            sample_rate_hz,
            channels,
            ..
        }
        | HttpResponseSpec::SseBase64Audio {
            sample_rate_hz,
            channels,
            ..
        } => (*sample_rate_hz, *channels),
        _ => (None, None),
    }
}

fn resolve_openai_transcription_endpoint(base_url: &str) -> String {
    let clean = base_url.trim().trim_end_matches('/');
    if clean.is_empty() {
        return base_url.to_owned();
    }
    if clean.ends_with("/audio/transcriptions") {
        return clean.to_owned();
    }
    if clean.ends_with("/v1") {
        return format!("{clean}/audio/transcriptions");
    }
    format!("{clean}/v1/audio/transcriptions")
}

fn resolve_endpoint(spec: &HttpSpec, for_tts: bool) -> String {
    let preset_openai = spec
        .preset
        .as_deref()
        .is_some_and(|preset| preset.eq_ignore_ascii_case("openai"));
    if preset_openai {
        if for_tts {
            if let Some(resolved) = resolve_openai_speech_endpoint(&spec.endpoint) {
                return resolved;
            }
        } else {
            let resolved = resolve_openai_transcription_endpoint(&spec.endpoint);
            if !resolved.is_empty() {
                return resolved;
            }
        }
    }
    spec.endpoint.clone()
}

fn build_client(
    spec: &HttpSpec,
    base_dir: Option<&Path>,
    secrets: &[String],
) -> Result<Client, StageFailure> {
    // Never set a default request timeout on the client: `timeout_ms == 0` must have no limit,
    // and positive timeouts are driven by the per-call Stop deadline across body reading.
    let mut builder = Client::builder();
    match spec.tls.mode {
        HttpTlsMode::System => {}
        HttpTlsMode::CustomCa => {
            let raw = spec.tls.ca_pem_path.as_deref().ok_or_else(|| {
                StageFailure::config("customCa TLS requires caPemPath")
            })?;
            let path = if Path::new(raw).is_absolute() {
                PathBuf::from(raw)
            } else if let Some(dir) = base_dir {
                dir.join(raw)
            } else {
                PathBuf::from(raw)
            };
            let pem = std::fs::read(&path).map_err(|err| {
                StageFailure::config(redact_voice_text(
                    &format!("failed to read custom CA PEM file: {err}"),
                    secrets,
                ))
            })?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|err| {
                StageFailure::config(redact_voice_text(
                    &format!("invalid custom CA PEM file: {err}"),
                    secrets,
                ))
            })?;
            if certs.is_empty() {
                return Err(StageFailure::config(
                    "custom CA PEM file contained no certificates",
                ));
            }
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
        }
        HttpTlsMode::Insecure => {
            builder = builder.danger_accept_invalid_certs(true);
        }
    }
    if let Some(proxy) = &spec.proxy {
        let proxy = proxy.trim();
        if !proxy.is_empty() {
            let proxy = reqwest::Proxy::all(proxy).map_err(|err| {
                StageFailure::config(redact_voice_text(
                    &format!("invalid HTTP proxy URL: {err}"),
                    secrets,
                ))
            })?;
            builder = builder.proxy(proxy);
        }
    }
    if let Some(redirects) = spec.redirects {
        if redirects == 0 {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        } else {
            builder = builder.redirect(reqwest::redirect::Policy::limited(redirects as usize));
        }
    }
    builder.build().map_err(|err| {
        StageFailure::new(
            "connect",
            "client_build_failed",
            redact_voice_text(&format!("failed to build HTTP client: {err}"), secrets),
            false,
        )
    })
}

fn substitute_json_value(value: &mut Value, placeholders: &BTreeMap<&'static str, String>) {
    match value {
        Value::String(text) => {
            *text = substitute_placeholders(text, placeholders);
        }
        Value::Array(items) => {
            for item in items {
                substitute_json_value(item, placeholders);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                substitute_json_value(item, placeholders);
            }
        }
        _ => {}
    }
}

fn merge_json_value(base: &mut Value, extra: &Value) {
    match (base, extra) {
        (Value::Object(base_map), Value::Object(extra_map)) => {
            for (key, extra_value) in extra_map {
                match base_map.get_mut(key) {
                    Some(existing) => merge_json_value(existing, extra_value),
                    None => {
                        base_map.insert(key.clone(), extra_value.clone());
                    }
                }
            }
        }
        (base_slot, extra_value) => {
            *base_slot = extra_value.clone();
        }
    }
}

fn build_request(
    client: &Client,
    spec: &HttpSpec,
    bindings: &HttpBindings,
    audio: Option<&AudioInputs>,
    for_tts: bool,
    secrets: &[String],
) -> Result<RequestBuilder, StageFailure> {
    let method_str = spec.method.trim().to_ascii_uppercase();
    if method_str.is_empty() {
        return Err(StageFailure::config("HTTP method must not be empty"));
    }
    let method = Method::from_bytes(method_str.as_bytes()).map_err(|err| {
        StageFailure::config(redact_voice_text(
            &format!("invalid HTTP method '{}': {err}", spec.method),
            secrets,
        ))
    })?;
    let endpoint = resolve_endpoint(spec, for_tts);
    let url = url::Url::parse(&endpoint).map_err(|err| {
        StageFailure::config(redact_voice_text(
            &format!("invalid endpoint URL: {err}"),
            secrets,
        ))
    })?;
    let mut builder = client.request(method, url);
    let placeholders = bindings.placeholders();
    match &spec.body {
        HttpBodySpec::Multipart {
            file_field,
            file_format,
            fields,
        } => {
            let mut form = Form::new();
            if let Some(audio) = audio {
                let (bytes, filename, mime) = match file_format {
                    ScriptAudioFormat::Pcm => (
                        audio.pcm_bytes.clone(),
                        "audio.pcm",
                        "application/octet-stream",
                    ),
                    ScriptAudioFormat::Wav | ScriptAudioFormat::Auto => {
                        (audio.wav_bytes.clone(), "audio.wav", "audio/wav")
                    }
                };
                let part = Part::bytes(bytes)
                    .file_name(filename.to_owned())
                    .mime_str(mime)
                    .map_err(|err| {
                        StageFailure::config(redact_voice_text(
                            &format!("invalid multipart MIME type: {err}"),
                            secrets,
                        ))
                    })?;
                form = form.part(file_field.clone(), part);
            }
            for (name, value) in fields {
                form = form.text(name.clone(), substitute_placeholders(value, &placeholders));
            }
            builder = builder.multipart(form);
        }
        HttpBodySpec::Json { template } => {
            let mut value = template.clone();
            substitute_json_value(&mut value, &placeholders);
            if let Some(extra) = &spec.extra_json {
                merge_json_value(&mut value, extra);
            }
            let body = serde_json::to_vec(&value).map_err(|err| {
                StageFailure::config(redact_voice_text(
                    &format!("failed to serialize JSON body: {err}"),
                    secrets,
                ))
            })?;
            builder = builder.header(CONTENT_TYPE, "application/json").body(body);
        }
        HttpBodySpec::Raw {
            content_type,
            template,
        } => {
            let (bytes, default_ct) = match audio {
                Some(audio) if template.is_empty() => {
                    let wants_pcm = content_type.as_deref().is_some_and(|ct| {
                        let lower = ct.to_ascii_lowercase();
                        lower.contains("pcm")
                            || lower.contains("s16le")
                            || lower.contains("raw")
                    });
                    let bytes = if wants_pcm {
                        audio.pcm_bytes.clone()
                    } else {
                        audio.wav_bytes.clone()
                    };
                    let default_ct = if wants_pcm { "audio/pcm" } else { "audio/wav" };
                    (bytes, default_ct)
                }
                _ => {
                    let body = substitute_placeholders(template, &placeholders);
                    (body.into_bytes(), "application/octet-stream")
                }
            };
            let content_type = content_type.as_deref().unwrap_or(default_ct);
            builder = builder.header(CONTENT_TYPE, content_type).body(bytes);
        }
        HttpBodySpec::Text {
            content_type,
            template,
        } => {
            let body = substitute_placeholders(template, &placeholders);
            let content_type = content_type
                .as_deref()
                .unwrap_or("text/plain; charset=utf-8");
            builder = builder
                .header(CONTENT_TYPE, content_type)
                .body(body.into_bytes());
        }
        HttpBodySpec::Form { fields } => {
            let mut serializer = url::form_urlencoded::Serializer::new(String::new());
            for (key, value) in fields {
                serializer.append_pair(key, &substitute_placeholders(value, &placeholders));
            }
            let encoded = serializer.finish();
            builder = builder
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(encoded.into_bytes());
        }
    }
    // Custom headers are applied after preset defaults via `headers()` so they override
    // matching defaults (e.g. content-type) while preserving duplicate custom header names.
    // Authorization is never appended automatically.
    if !spec.headers.is_empty() {
        let mut map = HeaderMap::new();
        for header in &spec.headers {
            let name = HeaderName::from_bytes(header.name.trim().as_bytes()).map_err(|_| {
                StageFailure::config(redact_voice_text(
                    &format!("invalid HTTP header name '{}'", header.name),
                    secrets,
                ))
            })?;
            let value = HeaderValue::from_str(&header.value).map_err(|_| {
                StageFailure::config(redact_voice_text(
                    &format!("invalid value for HTTP header '{}'", header.name),
                    secrets,
                ))
            })?;
            map.append(name, value);
        }
        builder = builder.headers(map);
    }
    Ok(builder)
}

// ───────────────────────── Response helpers ─────────────────────────

fn http_transport_failure(
    prefix: &str,
    err: &reqwest::Error,
    secrets: &[String],
) -> StageFailure {
    let raw = format!("{prefix}: {err}");
    let clean = redact_voice_text(&raw, secrets);
    let timed_out = err.is_timeout();
    let (stage, code) = if timed_out {
        ("timeout", "timeout")
    } else {
        ("connect", "connect_failed")
    };
    StageFailure::new(stage, code, clean, true)
}

fn map_sse_error(err: ModelError, secrets: &[String]) -> StageFailure {
    let message = redact_voice_text(&err.to_string(), secrets);
    match err {
        ModelError::Cancelled => StageFailure::cancelled("custom HTTP request"),
        ModelError::DeadlineExceeded => {
            StageFailure::new("timeout", "timeout", message, true)
        }
        ModelError::Transport(_) => {
            StageFailure::new("connect", "stream_error", message, true)
        }
        ModelError::Protocol(_) => StageFailure::new("parse", "parse_failed", message, false),
        _ => StageFailure::new("connect", "stream_error", message, false),
    }
}

async fn read_whole_body(
    response: Response,
    stop: &Stop,
    cancel: &CancellationToken,
    timeout_ms: u64,
    what: &str,
    secrets: &[String],
) -> Result<Vec<u8>, StageFailure> {
    let mut out = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let next = tokio::select! {
            biased;
            reason = stop.wait(cancel) => return Err(stop_failure(reason, what, timeout_ms)),
            next = stream.next() => next,
        };
        match next {
            Some(Ok(chunk)) => out.extend_from_slice(&chunk),
            Some(Err(err)) => {
                return Err(http_transport_failure(
                    "HTTP response body failed",
                    &err,
                    secrets,
                ));
            }
            None => break,
        }
    }
    Ok(out)
}

fn status_failure(
    status: reqwest::StatusCode,
    what: &'static str,
    secrets: &[String],
) -> StageFailure {
    let reason = status.canonical_reason().unwrap_or("upstream error");
    let raw = format!(
        "HTTP {} {reason} during {what} (upstream response body withheld)",
        status.as_u16()
    );
    let message = redact_voice_text(&raw, secrets);
    let retryable = status.is_server_error()
        || status.as_u16() == 429
        || status.as_u16() == 408;
    StageFailure::new("status", "http_status", message, retryable)
}

fn decode_base64_audio(encoded: &str, secrets: &[String]) -> Result<Vec<u8>, StageFailure> {
    let cleaned: String = encoded.chars().filter(|ch| !ch.is_whitespace()).collect();
    if cleaned.is_empty() {
        return Err(StageFailure::new(
            "decode",
            "empty_audio",
            "audio base64 payload was empty",
            false,
        ));
    }
    match base64::engine::general_purpose::STANDARD.decode(cleaned.as_bytes()) {
        Ok(bytes) => Ok(bytes),
        Err(first_err) => {
            let trimmed = cleaned.trim_end_matches('=');
            base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(trimmed.as_bytes())
                .map_err(|_| {
                    StageFailure::new(
                        "decode",
                        "decode_failed",
                        format!(
                            "invalid base64 audio payload: {}",
                            redact_voice_text(&first_err.to_string(), secrets)
                        ),
                        false,
                    )
                })
        }
    }
}

// ───────────────────────── ASR execution ─────────────────────────

async fn decode_http_asr_response(
    response: Response,
    spec: &HttpResponseSpec,
    stop: &Stop,
    cancel: &CancellationToken,
    timeout_ms: u64,
    secrets: &[String],
) -> Result<String, StageFailure> {
    let what = "custom HTTP ASR";
    match spec {
        HttpResponseSpec::Text => {
            let bytes =
                read_whole_body(response, stop, cancel, timeout_ms, what, secrets).await?;
            let text = std::str::from_utf8(&bytes).map_err(|err| {
                StageFailure::parse(redact_voice_text(
                    &format!("HTTP ASR response was not valid UTF-8: {err}"),
                    secrets,
                ))
            })?;
            Ok(text.trim_end_matches(['\r', '\n']).to_owned())
        }
        HttpResponseSpec::Json { pointer } => {
            let bytes =
                read_whole_body(response, stop, cancel, timeout_ms, what, secrets).await?;
            let value: Value = serde_json::from_slice(&bytes).map_err(|err| {
                StageFailure::parse(redact_voice_text(
                    &format!("HTTP ASR response was not valid JSON: {err}"),
                    secrets,
                ))
            })?;
            json_pointer_string(&value, pointer).map_err(|failure| redact_failure(failure, secrets))
        }
        HttpResponseSpec::SseText {
            pointer,
            done_sentinel,
        } => {
            let strict_sentinel = done_sentinel.as_deref().is_some_and(|s| !s.is_empty());
            let sentinel = done_sentinel
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "[DONE]".to_owned());
            let mut reader = SseRecordReader::from_response(response, sentinel);
            let mut text = String::new();
            let mut saw_done = false;
            loop {
                let frame = tokio::select! {
                    biased;
                    reason = stop.wait(cancel) => return Err(stop_failure(reason, what, timeout_ms)),
                    frame = reader.next_frame() => frame.map_err(|err| map_sse_error(err, secrets))?,
                };
                match frame {
                    Some(SseFrame::Done) => {
                        saw_done = true;
                        break;
                    }
                    Some(SseFrame::Data { data, .. }) => match pointer.as_deref() {
                        Some(pointer) => {
                            let value: Value = serde_json::from_str(&data).map_err(|err| {
                                StageFailure::parse(redact_voice_text(
                                    &format!("SSE text event was not valid JSON: {err}"),
                                    secrets,
                                ))
                            })?;
                            let extracted = json_pointer_string(&value, pointer)
                                .map_err(|failure| redact_failure(failure, secrets))?;
                            text.push_str(&extracted);
                        }
                        None => text.push_str(&data),
                    },
                    None => break,
                }
            }
            if strict_sentinel && !saw_done {
                return Err(StageFailure::parse(
                    "SSE text stream ended before the configured done sentinel",
                ));
            }
            Ok(text)
        }
        _ => Err(StageFailure::config(
            "custom HTTP ASR requires a text, json, or sseText response spec",
        )),
    }
}

pub(crate) async fn run_http_asr_once_staged(
    spec: &HttpSpec,
    secrets: &[String],
    pcm_16k: &[i16],
    cancel: &CancellationToken,
    base_dir: Option<&Path>,
) -> Result<String, StageFailure> {
    let what = "custom HTTP ASR";
    let timeout_ms = spec.timeout_ms;
    let all_secrets = effective_secrets(secrets, spec, &[]);
    let audio = AudioInputs::from_pcm_16k(pcm_16k)?;
    let audio_base64 = base64::engine::general_purpose::STANDARD.encode(&audio.wav_bytes);
    let bindings = HttpBindings {
        text: String::new(),
        model: spec.model.clone().unwrap_or_default(),
        voice: spec.voice.clone().unwrap_or_default(),
        sample_rate: 16_000,
        channels: 1,
        audio_base64: Some(audio_base64),
    };
    let client = build_client(spec, base_dir, &all_secrets)?;
    let request = build_request(&client, spec, &bindings, Some(&audio), false, &all_secrets)?;
    let stop = Stop::new(timeout_ms);
    let response = tokio::select! {
        biased;
        reason = stop.wait(cancel) => return Err(stop_failure(reason, what, timeout_ms)),
        res = request.send() => res.map_err(|err| http_transport_failure("HTTP request failed", &err, &all_secrets))?,
    };
    let status = response.status();
    if !status.is_success() {
        return Err(status_failure(status, what, &all_secrets));
    }
    decode_http_asr_response(response, &spec.response, &stop, cancel, timeout_ms, &all_secrets)
        .await
}

/// Run one custom HTTP ASR request over 16 kHz mono PCM and return the decoded transcript.
pub async fn run_http_asr_once(
    spec: &HttpSpec,
    secrets: &[String],
    pcm_16k: &[i16],
    cancel: &CancellationToken,
) -> Result<String, ModelError> {
    run_http_asr_once_staged(spec, secrets, pcm_16k, cancel, None)
        .await
        .map_err(|failure| failure.to_model_error())
}

/// Only a server on this machine may hear audio before the wake word.
pub(crate) fn is_local(spec: &HttpSpec) -> bool {
    let loopback = |url: &str| {
        url::Url::parse(url.trim()).is_ok_and(|url| crate::models::speech::loopback(&url))
    };
    loopback(&spec.endpoint)
        && spec
            .proxy
            .as_deref()
            .is_none_or(|proxy| proxy.trim().is_empty() || loopback(proxy))
}

pub fn open_http_asr(
    spec: HttpSpec,
    secrets: Vec<String>,
    ctx: Ctx,
    pcm: Input<Pcm>,
) -> Output<SpeechEvent> {
    crate::models::speech::capture_segmented(ctx, pcm, is_local(&spec), move |ctx, pcm, policy| {
        let cancel = ctx.cancellation_token.child_token();
        let recognize = move |samples: Vec<i16>, call_cancel: CancellationToken| {
            let spec = spec.clone();
            let secrets = secrets.clone();
            async move {
                run_http_asr_once_staged(&spec, &secrets, &samples, &call_cancel, None).await
            }
        };
        spawn_segmented_asr(ctx, pcm, policy, "custom HTTP ASR", cancel, recognize)
    })
}

// ───────────────────────── TTS execution ─────────────────────────

#[allow(clippy::too_many_arguments)]
async fn stream_http_audio_response(
    response: Response,
    format: ScriptAudioFormat,
    sample_rate_hz: Option<u32>,
    channels: Option<u16>,
    sample_format: Option<PcmSampleFormat>,
    stop: &Stop,
    cancel: &CancellationToken,
    timeout_ms: u64,
    what: &'static str,
    secrets: &[String],
    tx: &mpsc::Sender<Result<PcmChunk, StageFailure>>,
) -> Result<(), StageFailure> {
    let mut decoder =
        StreamingAudioDecoder::new(format, sample_rate_hz, channels, sample_format)?;
    let mut stream = response.bytes_stream();
    loop {
        let next = tokio::select! {
            biased;
            reason = stop.wait(cancel) => return Err(stop_failure(reason, what, timeout_ms)),
            next = stream.next() => next,
        };
        match next {
            Some(Ok(bytes)) => {
                let pcm = decoder.push(&bytes)?;
                if !pcm.is_empty() {
                    let source_hz = decoder
                        .source_hz()
                        .or(sample_rate_hz)
                        .unwrap_or(TTS_SAMPLE_RATE_HZ);
                    send_chunk(
                        tx,
                        PcmChunk {
                            pcm,
                            source_sample_rate_hz: source_hz,
                        },
                        stop,
                        cancel,
                        timeout_ms,
                        what,
                    )
                    .await?;
                }
            }
            Some(Err(err)) => {
                return Err(http_transport_failure(
                    "HTTP response body failed",
                    &err,
                    secrets,
                ));
            }
            None => break,
        }
    }
    let trailing = decoder.finish()?;
    if !trailing.is_empty() {
        let source_hz = decoder
            .source_hz()
            .or(sample_rate_hz)
            .unwrap_or(TTS_SAMPLE_RATE_HZ);
        send_chunk(
            tx,
            PcmChunk {
                pcm: trailing,
                source_sample_rate_hz: source_hz,
            },
            stop,
            cancel,
            timeout_ms,
            what,
        )
        .await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn stream_http_sse_base64_audio(
    response: Response,
    audio_field: &str,
    event_type: Option<&str>,
    done_event_type: Option<&str>,
    done_sentinel: Option<&str>,
    format: ScriptAudioFormat,
    sample_rate_hz: Option<u32>,
    channels: Option<u16>,
    sample_format: Option<PcmSampleFormat>,
    stop: &Stop,
    cancel: &CancellationToken,
    timeout_ms: u64,
    what: &'static str,
    secrets: &[String],
    tx: &mpsc::Sender<Result<PcmChunk, StageFailure>>,
) -> Result<(), StageFailure> {
    let strict_sentinel = done_sentinel.is_some_and(|s| !s.is_empty());
    let sentinel = done_sentinel
        .filter(|s| !s.is_empty())
        .unwrap_or("[DONE]")
        .to_owned();
    let mut reader = SseRecordReader::from_response(response, sentinel);
    let mut decoder =
        StreamingAudioDecoder::new(format, sample_rate_hz, channels, sample_format)?;
    let mut saw_done_sentinel = false;
    let mut saw_done_event = done_event_type.is_none();
    loop {
        let frame = tokio::select! {
            biased;
            reason = stop.wait(cancel) => return Err(stop_failure(reason, what, timeout_ms)),
            frame = reader.next_frame() => frame.map_err(|err| map_sse_error(err, secrets))?,
        };
        let Some(frame) = frame else {
            break;
        };
        match frame {
            SseFrame::Done => {
                saw_done_sentinel = true;
                break;
            }
            SseFrame::Data { event, data } => {
                let value: Value = serde_json::from_str(&data).map_err(|err| {
                    StageFailure::parse(redact_voice_text(
                        &format!("SSE audio event was not valid JSON: {err}"),
                        secrets,
                    ))
                })?;
                let frame_type = value.get("type").and_then(Value::as_str);
                if frame_type == Some("error") || event.as_deref() == Some("error") {
                    return Err(StageFailure::new(
                        "parse",
                        "sse_error",
                        "SSE audio stream reported an error".to_owned(),
                        false,
                    ));
                }
                if let Some(done_type) = done_event_type
                    && (frame_type == Some(done_type) || event.as_deref() == Some(done_type))
                {
                    saw_done_event = true;
                    continue;
                }
                if done_event_type.is_none()
                    && frame_type.is_some_and(|kind| {
                        kind == "done" || kind.ends_with(".done")
                    })
                {
                    saw_done_event = true;
                    continue;
                }
                if let Some(expected_type) = event_type {
                    let matches_type = frame_type == Some(expected_type)
                        || event.as_deref() == Some(expected_type);
                    if !matches_type {
                        continue;
                    }
                }
                let encoded = match value.get(audio_field) {
                    Some(Value::String(text)) => text.as_str(),
                    Some(_) => {
                        return Err(StageFailure::parse(redact_voice_text(
                            &format!("SSE audio field '{audio_field}' was not a string"),
                            secrets,
                        )));
                    }
                    None => {
                        return Err(StageFailure::parse(redact_voice_text(
                            &format!("SSE audio event missing string field '{audio_field}'"),
                            secrets,
                        )));
                    }
                };
                if encoded.trim().is_empty() {
                    return Err(StageFailure::new(
                        "decode",
                        "empty_audio",
                        "SSE audio event contained an empty audio field",
                        false,
                    ));
                }
                let audio_bytes = decode_base64_audio(encoded, secrets)?;
                if audio_bytes.is_empty() {
                    return Err(StageFailure::new(
                        "decode",
                        "empty_audio",
                        "SSE audio event decoded to zero bytes",
                        false,
                    ));
                }
                let pcm = decoder.push(&audio_bytes)?;
                if !pcm.is_empty() {
                    let source_hz = decoder
                        .source_hz()
                        .or(sample_rate_hz)
                        .unwrap_or(TTS_SAMPLE_RATE_HZ);
                    send_chunk(
                        tx,
                        PcmChunk {
                            pcm,
                            source_sample_rate_hz: source_hz,
                        },
                        stop,
                        cancel,
                        timeout_ms,
                        what,
                    )
                    .await?;
                }
            }
        }
    }
    if strict_sentinel && !saw_done_sentinel {
        return Err(StageFailure::parse(
            "SSE audio stream ended before the configured done sentinel",
        ));
    }
    if !saw_done_event {
        return Err(StageFailure::parse(
            "SSE audio stream ended before the configured done event type",
        ));
    }
    let trailing = decoder.finish()?;
    if !trailing.is_empty() {
        let source_hz = decoder
            .source_hz()
            .or(sample_rate_hz)
            .unwrap_or(TTS_SAMPLE_RATE_HZ);
        send_chunk(
            tx,
            PcmChunk {
                pcm: trailing,
                source_sample_rate_hz: source_hz,
            },
            stop,
            cancel,
            timeout_ms,
            what,
        )
        .await?;
    }
    Ok(())
}

async fn drive_http_tts(
    spec: HttpSpec,
    secrets: Vec<String>,
    text: String,
    cancel: CancellationToken,
    base_dir: Option<PathBuf>,
    tx: &mpsc::Sender<Result<PcmChunk, StageFailure>>,
) -> Result<(), StageFailure> {
    let what = "custom HTTP TTS";
    let timeout_ms = spec.timeout_ms;
    let all_secrets = effective_secrets(&secrets, &spec, &[text.clone()]);
    let (sample_rate_hz, channels) = response_audio_spec(&spec.response);
    let bindings = HttpBindings {
        text: text.clone(),
        model: spec.model.clone().unwrap_or_default(),
        voice: spec.voice.clone().unwrap_or_default(),
        sample_rate: sample_rate_hz.unwrap_or(TTS_SAMPLE_RATE_HZ),
        channels: channels.unwrap_or(1),
        audio_base64: None,
    };
    let client = build_client(&spec, base_dir.as_deref(), &all_secrets)?;
    let request = build_request(&client, &spec, &bindings, None, true, &all_secrets)?;
    let stop = Stop::new(timeout_ms);
    let response = tokio::select! {
        biased;
        reason = stop.wait(&cancel) => return Err(stop_failure(reason, what, timeout_ms)),
        res = request.send() => res.map_err(|err| http_transport_failure("HTTP request failed", &err, &all_secrets))?,
    };
    let status = response.status();
    if !status.is_success() {
        return Err(status_failure(status, what, &all_secrets));
    }
    match &spec.response {
        HttpResponseSpec::Audio {
            format,
            streaming,
            sample_rate_hz,
            channels,
            sample_format,
        } => {
            if *streaming {
                stream_http_audio_response(
                    response,
                    *format,
                    *sample_rate_hz,
                    *channels,
                    *sample_format,
                    &stop,
                    &cancel,
                    timeout_ms,
                    what,
                    &all_secrets,
                    tx,
                )
                .await
            } else {
                let bytes =
                    read_whole_body(response, &stop, &cancel, timeout_ms, what, &all_secrets)
                        .await?;
                let chunk =
                    decode_whole_chunk(&bytes, *format, *sample_rate_hz, *channels, *sample_format)?;
                send_chunk(tx, chunk, &stop, &cancel, timeout_ms, what).await
            }
        }
        HttpResponseSpec::JsonBase64Audio {
            pointer,
            format,
            sample_rate_hz,
            channels,
            sample_format,
        } => {
            let bytes =
                read_whole_body(response, &stop, &cancel, timeout_ms, what, &all_secrets).await?;
            let value: Value = serde_json::from_slice(&bytes).map_err(|err| {
                StageFailure::parse(redact_voice_text(
                    &format!("HTTP TTS response was not valid JSON: {err}"),
                    &all_secrets,
                ))
            })?;
            let encoded = json_pointer_string(&value, pointer)
                .map_err(|failure| redact_failure(failure, &all_secrets))?;
            let audio_bytes = decode_base64_audio(&encoded, &all_secrets)?;
            if audio_bytes.is_empty() {
                return Err(StageFailure::new(
                    "decode",
                    "empty_audio",
                    "HTTP base64 audio field decoded to zero bytes",
                    false,
                ));
            }
            let chunk =
                decode_whole_chunk(&audio_bytes, *format, *sample_rate_hz, *channels, *sample_format)?;
            send_chunk(tx, chunk, &stop, &cancel, timeout_ms, what).await
        }
        HttpResponseSpec::SseBase64Audio {
            audio_field,
            event_type,
            done_event_type,
            done_sentinel,
            format,
            sample_rate_hz,
            channels,
            sample_format,
        } => {
            stream_http_sse_base64_audio(
                response,
                audio_field,
                event_type.as_deref(),
                done_event_type.as_deref(),
                done_sentinel.as_deref(),
                *format,
                *sample_rate_hz,
                *channels,
                *sample_format,
                &stop,
                &cancel,
                timeout_ms,
                what,
                &all_secrets,
                tx,
            )
            .await
        }
        _ => Err(StageFailure::config(
            "custom HTTP TTS requires an audio, jsonBase64Audio, or sseBase64Audio response spec",
        )),
    }
}

pub(crate) fn open_http_tts_stream_staged(
    spec: HttpSpec,
    secrets: Vec<String>,
    text: String,
    cancel: CancellationToken,
    base_dir: Option<PathBuf>,
) -> PcmChunkStream {
    let (tx, rx) = mpsc::channel::<Result<PcmChunk, StageFailure>>(TTS_STREAM_CHANNEL_CAPACITY);
    let stream_cancel = cancel.child_token();
    let guard = CancelOnDrop(stream_cancel.clone());
    tokio::spawn(async move {
        let result = drive_http_tts(
            spec,
            secrets,
            text,
            stream_cancel,
            base_dir,
            &tx,
        )
        .await;
        if let Err(failure) = result {
            let _ = tx.send(Err(failure)).await;
        }
    });
    Box::pin(GuardedStream { rx, _guard: guard })
}

/// Run one custom HTTP TTS request and stream normalized 24 kHz mono PCM chunks.
pub fn open_http_tts_stream(
    spec: HttpSpec,
    secrets: Vec<String>,
    text: String,
    cancel: CancellationToken,
) -> Output<Pcm> {
    let stream = open_http_tts_stream_staged(spec, secrets, text, cancel, None);
    Box::pin(
        stream.map(|item| {
            item.map(|chunk| chunk.pcm)
                .map_err(|failure| failure.to_model_error())
        }),
    )
}

pub fn open_http_tts(
    spec: HttpSpec,
    secrets: Vec<String>,
    ctx: Ctx,
    safe_text: String,
    _profile: TtsSynthesisRequest,
) -> Output<Pcm> {
    // Only the cancellation token applies; `ctx.deadline` and profile caps never truncate.
    let cancel = ctx.cancellation_token.clone();
    let stream = open_http_tts_stream_staged(spec, secrets, safe_text, cancel, None);
    Box::pin(
        stream.map(|item| {
            item.map(|chunk| chunk.pcm)
                .map_err(|failure| failure.to_model_error())
        }),
    )
}
