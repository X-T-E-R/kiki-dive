//! OpenAI-compatible HTTP TTS backend (`POST /v1/audio/speech`).
//!
//! Reuses `nb-speak` endpoint normalization, supports streaming `pcm` (24 kHz
//! mono s16le) with odd-byte residual preservation across network chunks and
//! whole-body `wav` validation, and rejects JSON error bodies, empty streams,
//! trailing odd PCM bytes, and oversize payloads.

use kiki_dive_contract::TtsResponseFormat;
use futures::StreamExt;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::json;

use super::{
    TTS_SAMPLES_PER_MS, TtsSynthesisRequest, decode_s16le_streaming_chunk, decode_wav_pcm16_to_24k,
    resolve_openai_speech_endpoint,
};
use crate::config::is_strict_loopback_http_url;
use crate::models::{Ctx, ModelError, Output, Pcm};
use std::net::IpAddr;

/// Returns true for loopback, private LAN (RFC1918 / ULA / link-local / CGNAT),
/// and local domain names (`.local` / `.lan` / `.internal` / single-label hosts).
fn is_local_or_private_tts_url(endpoint: &str) -> bool {
    if is_strict_loopback_http_url(endpoint) {
        return true;
    }
    let Ok(parsed) = url::Url::parse(endpoint) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let trimmed = host.trim_matches(['[', ']']);
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unique_local()
                    || v6.is_unicast_link_local()
            }
        };
    }
    let lower = trimmed.to_ascii_lowercase();
    lower == "localhost"
        || lower.ends_with(".local")
        || lower.ends_with(".lan")
        || lower.ends_with(".internal")
        || !lower.contains('.')
}

/// OpenAI-compatible HTTP speech synthesizer.
#[derive(Clone)]
pub struct OpenAiCompatibleTts {
    client: reqwest::Client,
    api_key: Option<String>,
}

impl OpenAiCompatibleTts {
    pub fn new(api_key: Option<String>) -> Result<Self, ModelError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| ModelError::Transport(e.to_string()))?;
        Ok(Self { client, api_key })
    }

    pub fn with_client(client: reqwest::Client, api_key: Option<String>) -> Self {
        Self { client, api_key }
    }
}

impl super::Synthesize for OpenAiCompatibleTts {
    fn open(&self, ctx: Ctx, safe_text: String, profile: TtsSynthesisRequest) -> Output<Pcm> {
        let client = self.client.clone();
        let api_key = self.api_key.clone();
        Box::pin(async_stream(ctx, client, api_key, safe_text, profile))
    }
}

fn async_stream(
    ctx: Ctx,
    client: reqwest::Client,
    api_key: Option<String>,
    safe_text: String,
    profile: TtsSynthesisRequest,
) -> impl futures::Stream<Item = Result<Pcm, ModelError>> + Send + 'static {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Pcm, ModelError>>(8);
    tokio::spawn(async move {
        let result = run_request(&ctx, &client, api_key.as_deref(), &safe_text, &profile, &tx).await;
        if let Err(err) = result {
            let _ = tx.send(Err(err)).await;
        }
    });
    futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

async fn run_request(
    ctx: &Ctx,
    client: &reqwest::Client,
    api_key: Option<&str>,
    safe_text: &str,
    profile: &TtsSynthesisRequest,
    tx: &tokio::sync::mpsc::Sender<Result<Pcm, ModelError>>,
) -> Result<(), ModelError> {
    if ctx.cancellation_token.is_cancelled() {
        return Err(ModelError::Cancelled);
    }
    ctx.check_budget()?;
    if safe_text.trim().is_empty() {
        return Err(ModelError::Config("TTS input text is empty".into()));
    }
    let raw_endpoint = profile
        .endpoint
        .as_deref()
        .ok_or_else(|| ModelError::Config("OpenAI-compatible TTS requires an endpoint".into()))?;
    let url = resolve_openai_speech_endpoint(raw_endpoint)
        .ok_or_else(|| ModelError::Config("Invalid TTS endpoint".into()))?;
    if profile.local_only && !is_local_or_private_tts_url(&url) {
        return Err(ModelError::Config(
            "local_only forbids public non-private TTS endpoints".into(),
        ));
    }

    // Stream raw PCM when verified as 24 kHz mono s16le; otherwise negotiate WAV
    // (including when a profile specifies `mp3`, rather than hard-rejecting MP3 configs).
    let effective_format = match profile.format {
        TtsResponseFormat::Pcm if profile.verified_pcm_24k_stream => TtsResponseFormat::Pcm,
        TtsResponseFormat::Pcm | TtsResponseFormat::Wav | TtsResponseFormat::Mp3 => {
            TtsResponseFormat::Wav
        }
    };
    let format_str = match effective_format {
        TtsResponseFormat::Pcm => "pcm",
        TtsResponseFormat::Wav => "wav",
        TtsResponseFormat::Mp3 => unreachable!(),
    };

    let body = json!({
        "model": profile.model,
        "input": safe_text,
        "voice": profile.voice,
        "response_format": format_str,
    });

    let mut req = client.post(&url).header(CONTENT_TYPE, "application/json").json(&body);
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        req = req.header(AUTHORIZATION, format!("Bearer {key}"));
    }

    let resp = tokio::select! {
        biased;
        _ = ctx.cancellation_token.cancelled() => return Err(ModelError::Cancelled),
        res = req.send() => res.map_err(|e| ModelError::Transport(e.to_string()))?,
    };

    if !resp.status().is_success() {
        return Err(ModelError::Transport(format!(
            "TTS HTTP status {}",
            resp.status().as_u16()
        )));
    }
    if let Some(ct) = resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("application/json") || lower.contains("text/html") || lower.contains("text/plain") {
            return Err(ModelError::Protocol(format!(
                "TTS endpoint returned non-audio content-type '{ct}'"
            )));
        }
    }

    let max_bytes = profile.max_response_bytes;
    let max_samples = (profile.max_audio_ms as usize).saturating_mul(TTS_SAMPLES_PER_MS);
    let mut byte_stream = resp.bytes_stream();

    match effective_format {
        TtsResponseFormat::Pcm => {
            let mut total_bytes: usize = 0;
            let mut total_samples: usize = 0;
            let mut residual: Option<u8> = None;
            let mut checked_header = false;

            loop {
                let next = tokio::select! {
                    biased;
                    _ = ctx.cancellation_token.cancelled() => return Err(ModelError::Cancelled),
                    chunk = byte_stream.next() => chunk,
                };
                let Some(chunk_res) = next else {
                    break;
                };
                let bytes = chunk_res.map_err(|e| ModelError::Transport(e.to_string()))?;
                if bytes.is_empty() {
                    continue;
                }
                total_bytes = total_bytes.saturating_add(bytes.len());
                if max_bytes > 0 && total_bytes > max_bytes {
                    return Err(ModelError::Protocol(format!(
                        "TTS response exceeded max_response_bytes ({max_bytes})"
                    )));
                }
                if !checked_header {
                    checked_header = true;
                    // Guard against JSON error pages or RIFF/ID3/Ogg containers masquerading as raw PCM.
                    let trimmed = bytes.iter().copied().skip_while(u8::is_ascii_whitespace).take(4).collect::<Vec<_>>();
                    if trimmed.starts_with(b"{")
                        || trimmed.starts_with(b"<")
                        || bytes.starts_with(b"RIFF")
                        || bytes.starts_with(b"ID3")
                        || bytes.starts_with(b"OggS")
                    {
                        return Err(ModelError::Protocol(
                            "TTS endpoint returned JSON/container payload instead of raw PCM".into(),
                        ));
                    }
                }
                let samples = decode_s16le_streaming_chunk(&bytes, &mut residual);
                if !samples.is_empty() {
                    total_samples = total_samples.saturating_add(samples.len());
                    if max_samples > 0 && total_samples > max_samples {
                        return Err(ModelError::Protocol(format!(
                            "TTS audio exceeded max_audio_ms ({} ms)",
                            profile.max_audio_ms
                        )));
                    }
                    if tx.send(Ok(samples)).await.is_err() {
                        return Ok(());
                    }
                }
            }

            if residual.is_some() {
                return Err(ModelError::Protocol(
                    "TTS raw PCM stream ended with unpaired odd byte".into(),
                ));
            }
            if total_samples == 0 {
                return Err(ModelError::Protocol("TTS returned empty audio stream".into()));
            }
            Ok(())
        }
        TtsResponseFormat::Wav => {
            let mut full = Vec::new();
            loop {
                let next = tokio::select! {
                    biased;
                    _ = ctx.cancellation_token.cancelled() => return Err(ModelError::Cancelled),
                    chunk = byte_stream.next() => chunk,
                };
                let Some(chunk_res) = next else {
                    break;
                };
                let bytes = chunk_res.map_err(|e| ModelError::Transport(e.to_string()))?;
                if max_bytes > 0 && full.len().saturating_add(bytes.len()) > max_bytes {
                    return Err(ModelError::Protocol(format!(
                        "TTS WAV response exceeded max_response_bytes ({max_bytes})"
                    )));
                }
                full.extend_from_slice(&bytes);
            }
            if full.is_empty() {
                return Err(ModelError::Protocol("TTS returned empty WAV body".into()));
            }
            let pcm = decode_wav_pcm16_to_24k(&full)?;
            if max_samples > 0 && pcm.len() > max_samples {
                return Err(ModelError::Protocol(format!(
                    "TTS WAV audio exceeded max_audio_ms ({} ms)",
                    profile.max_audio_ms
                )));
            }
            let _ = tx.send(Ok(pcm)).await;
            Ok(())
        }
        TtsResponseFormat::Mp3 => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::tts::Synthesize;
    use kiki_dive_contract::TtsBackendKind;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    fn test_ctx() -> Ctx {
        Ctx {
            budget: None,
            memory: crate::config::MemoryConfig::default(),
            execution_mode: crate::control::ExecutionMode::default(),
            command_origin: None,
            session_id: "test-tts".into(),
            generation_id: 1,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(10),
            cancellation_token: CancellationToken::new(),
        }
    }

    async fn spawn_one_shot_http(status: &str, content_type: &str, chunks: Vec<Vec<u8>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_owned();
        let content_type = content_type.to_owned();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = vec![0u8; 4096];
            let _ = socket.read(&mut req_buf).await;
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(header.as_bytes()).await;
            for chunk in chunks {
                let prefix = format!("{:x}\r\n", chunk.len());
                let _ = socket.write_all(prefix.as_bytes()).await;
                let _ = socket.write_all(&chunk).await;
                let _ = socket.write_all(b"\r\n").await;
                let _ = socket.flush().await;
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
            let _ = socket.flush().await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn openai_pcm_streams_across_odd_byte_chunk_boundaries() {
        let expected: Vec<i16> = vec![1000, -2000, 3000, -4000, 5000];
        let raw: Vec<u8> = expected.iter().flat_map(|s| s.to_le_bytes()).collect();
        let base = spawn_one_shot_http(
            "200 OK",
            "application/octet-stream",
            vec![raw[0..3].to_vec(), raw[3..6].to_vec(), raw[6..10].to_vec()],
        )
        .await;

        let tts = OpenAiCompatibleTts::new(None).unwrap();
        let mut req = TtsSynthesisRequest::default();
        req.backend = TtsBackendKind::OpenAiCompatible;
        req.endpoint = Some(base);
        req.format = TtsResponseFormat::Pcm;
        req.verified_pcm_24k_stream = true;
        req.local_only = true;

        let mut stream = tts.open(test_ctx(), "你好".into(), req);
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            out.extend(item.unwrap());
        }
        assert_eq!(out, expected);
    }

    #[tokio::test]
    async fn openai_pcm_rejects_json_error_page_and_trailing_odd_byte() {
        let base_json = spawn_one_shot_http(
            "200 OK",
            "application/octet-stream",
            vec![br#"{"error":"bad"}"#.to_vec()],
        )
        .await;
        let tts = OpenAiCompatibleTts::new(None).unwrap();
        let mut req = TtsSynthesisRequest::default();
        req.backend = TtsBackendKind::OpenAiCompatible;
        req.endpoint = Some(base_json);
        let mut s = tts.open(test_ctx(), "hi".into(), req.clone());
        let first = s.next().await.unwrap();
        assert!(matches!(first, Err(ModelError::Protocol(_))));

        // Trailing odd byte
        let base_odd = spawn_one_shot_http(
            "200 OK",
            "application/octet-stream",
            vec![vec![1, 2, 3]],
        )
        .await;
        req.endpoint = Some(base_odd);
        let mut s2 = tts.open(test_ctx(), "hi".into(), req);
        let mut got_err = false;
        while let Some(item) = s2.next().await {
            if matches!(item, Err(ModelError::Protocol(_))) {
                got_err = true;
            }
        }
        assert!(got_err);
    }

    #[tokio::test]
    async fn openai_tts_allows_mp3_negotiation_private_lan_and_zero_unlimited_caps() {
        assert!(is_local_or_private_tts_url("http://127.0.0.1:8880/v1/audio/speech"));
        assert!(is_local_or_private_tts_url("http://192.168.1.50:8880/v1/audio/speech"));
        assert!(is_local_or_private_tts_url("http://10.0.0.5:8000/v1/audio/speech"));
        assert!(is_local_or_private_tts_url("http://voice.local:8000/v1/audio/speech"));
        assert!(!is_local_or_private_tts_url("https://api.openai.com/v1/audio/speech"));

        // Verify max_response_bytes == 0 and max_audio_ms == 0 impose no hard cap on raw PCM.
        let expected: Vec<i16> = vec![500, -500, 1000, -1000];
        let raw: Vec<u8> = expected.iter().flat_map(|s| s.to_le_bytes()).collect();
        let base_pcm = spawn_one_shot_http("200 OK", "application/octet-stream", vec![raw]).await;
        let tts = OpenAiCompatibleTts::new(None).unwrap();
        let mut req = TtsSynthesisRequest::default();
        req.backend = TtsBackendKind::OpenAiCompatible;
        req.endpoint = Some(base_pcm);
        req.format = TtsResponseFormat::Pcm;
        req.verified_pcm_24k_stream = true;
        req.max_response_bytes = 0;
        req.max_audio_ms = 0;
        let mut out = Vec::new();
        let mut s = tts.open(test_ctx(), "你好".into(), req);
        while let Some(item) = s.next().await {
            out.extend(item.unwrap());
        }
        assert_eq!(out, expected);

        // Verify TtsResponseFormat::Mp3 negotiates WAV cleanly instead of hard-failing config.
        let mut wav_buf = std::io::Cursor::new(Vec::new());
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 24_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::new(&mut wav_buf, spec).unwrap();
            for &sample in &expected {
                writer.write_sample(sample).unwrap();
            }
            writer.finalize().unwrap();
        }
        let base_mp3 = spawn_one_shot_http("200 OK", "audio/wav", vec![wav_buf.into_inner()]).await;
        let mut mp3_req = TtsSynthesisRequest::default();
        mp3_req.backend = TtsBackendKind::OpenAiCompatible;
        mp3_req.endpoint = Some(base_mp3);
        mp3_req.format = TtsResponseFormat::Mp3;
        mp3_req.max_response_bytes = 0;
        mp3_req.max_audio_ms = 0;
        let mut mp3_out = Vec::new();
        let mut s_mp3 = tts.open(test_ctx(), "你好".into(), mp3_req);
        while let Some(item) = s_mp3.next().await {
            mp3_out.extend(item.unwrap());
        }
        assert_eq!(mp3_out, expected);
    }
}
