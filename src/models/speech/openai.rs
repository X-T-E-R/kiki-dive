//! Split live audio into bounded WAVs. Only a confirmed pause commits the
//! joined utterance. File transcription also flushes its last WAV on EOF.
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use futures::{FutureExt, StreamExt};
use tokio::time::{Duration, Instant, timeout_at};
use uuid::Uuid;

use super::{Ctx, Input, ModelError, Output, Pcm, ProfileConfig, Speech, SpeechEvent};
use crate::models::brain::transport::{Events, Transport, invalid_response, output};
use crate::models::exchange::{
    bounded::{BoundedWire, Reports},
    usage::Billing,
};

pub(super) const RATE: usize = 16_000;
const BLOCK: usize = RATE / 50;
const PRE_ROLL: usize = 4 * BLOCK; // 80 ms, including the first loud block
const MIN_FLOOR: f32 = 160.0;
const MAX_FLOOR: f32 = 512.0;
pub(super) const MAX_SAMPLES: usize = RATE * 30;
const SILENCE: usize = RATE * 2 / 5;
const PREVIEW_CHARS: usize = 512;
const PREVIEW_INTERVAL: Duration = Duration::from_millis(100);

fn stream_rejected(message: &str) -> bool {
    let status = message
        .split_once(" (")
        .map_or(message, |(status, _)| status);
    matches!(status, "HTTP 400" | "HTTP 422" | "HTTP 501")
}

#[derive(Clone)]
pub(super) struct Transcriber {
    billing: Billing,
    local: bool,
    timeout_secs: Option<u64>,
    transport: Transport,
    model: String,
    streaming: Arc<AtomicBool>,
}

impl Transcriber {
    pub fn new(
        profile: &ProfileConfig,
        key: Option<&str>,
        billing: Billing,
    ) -> Result<Self, ModelError> {
        let endpoint = profile.endpoint_url()?;
        let transport = Transport::new(endpoint, key, "authorization")?;
        if transport.websocket() {
            return Err(ModelError::Config(
                "Transcription requires an HTTP endpoint".into(),
            ));
        }
        let model = profile
            .model_id()
            .ok_or_else(|| ModelError::Config("Transcription requires a model".into()))?;
        Ok(Self {
            billing,
            timeout_secs: profile.timeout_secs,
            local: url::Url::parse(endpoint)
                .ok()
                .is_some_and(|url| super::loopback(&url)),
            transport,
            streaming: Arc::new(AtomicBool::new(model != "whisper-1")),
            model,
        })
    }

    async fn transcribe(
        &self,
        ctx: &Ctx,
        pcm: Pcm,
        previews: Option<&Events<SpeechEvent>>,
        controlled: bool,
    ) -> Result<String, ModelError> {
        let try_stream = self.streaming.load(Ordering::Relaxed);
        let send = async |stream| {
            let boundary = Uuid::new_v4().simple().to_string();
            let request = self
                .transport
                .post("/audio/transcriptions")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(multipart(&boundary, &self.model, &pcm, stream));
            BoundedWire::start(
                ctx,
                &self.billing,
                self.timeout_secs,
                Reports::Cumulative(None),
                || request,
            )
            .await
            .map_err(|e| e.error)
        };
        let (mut records, retried_without_streaming) = match send(try_stream).await {
            Ok(records) => (records, false),
            Err(ModelError::Transport(ref msg)) if try_stream && stream_rejected(msg) => {
                (send(false).await?, true)
            }
            Err(error) => return Err(error),
        };
        let mut text = String::new();
        let mut due = None;
        let mut dirty = false;
        loop {
            let mut next = std::pin::pin!(records.next());
            // Coalesce each burst without cancelling the pending record read.
            let record = match (controlled, previews, due) {
                (true, Some(events), Some(at)) => match timeout_at(at, &mut next).await {
                    Ok(record) => record,
                    Err(_) => {
                        events.emit(SpeechEvent::Partial(preview(&text))).await?;
                        due = None;
                        next.await
                    }
                },
                _ => next.await,
            };
            let Some(record) = record.map_err(|e| e.error)? else {
                break;
            };
            match record["type"].as_str() {
                Some("transcript.text.delta") => {
                    let delta = record["delta"].as_str().ok_or_else(invalid_response)?;
                    if let Some(events) = previews
                        && !delta.is_empty()
                    {
                        text.push_str(delta);
                        if text.len() > PREVIEW_CHARS * 4 {
                            text = preview(&text);
                        }
                        let now = Instant::now();
                        if controlled {
                            due.get_or_insert(now + PREVIEW_INTERVAL);
                        } else if due.is_none_or(|at| now >= at) {
                            events.emit(SpeechEvent::Partial(preview(&text))).await?;
                            due = Some(now + PREVIEW_INTERVAL);
                            dirty = false;
                        } else {
                            dirty = true;
                        }
                    }
                }
                Some("transcript.text.done") | None => {
                    let final_text = record["text"].as_str().ok_or_else(invalid_response)?;
                    if retried_without_streaming {
                        self.streaming.store(false, Ordering::Relaxed);
                    }
                    if let Some(events) = previews
                        && dirty
                    {
                        events.emit(SpeechEvent::Partial(preview(&text))).await?;
                    }
                    return Ok(final_text.into());
                }
                _ => {}
            }
        }
        Err(ModelError::Protocol(
            "Transcription ended without final text".into(),
        ))
    }
}

fn preview(text: &str) -> String {
    if let Some((index, ch)) = text.char_indices().rev().nth(PREVIEW_CHARS - 1)
        && index > 0
    {
        format!("…{}", &text[index + ch.len_utf8()..])
    } else {
        text.into()
    }
}

fn append_segment(text: &mut String, segment: &str) {
    if !text.is_empty()
        && !segment.is_empty()
        && !text.ends_with(char::is_whitespace)
        && !segment.starts_with(char::is_whitespace)
    {
        text.push(' ');
    }
    text.push_str(segment);
}

// Zero padding can share a block with a short clip. Keep it in the WAV
// and count the trailing samples toward the pause without diluting the RMS.
fn block_level(block: &[i16]) -> (f32, usize) {
    let Some(last) = block.iter().rposition(|&s| s != 0) else {
        return (0.0, block.len());
    };
    let first = block.iter().take_while(|&&s| s == 0).count();
    let signal = &block[first..=last];
    let energy: i64 = signal.iter().map(|&s| i64::from(s).pow(2)).sum();
    let rms = (energy as f32 / signal.len() as f32).sqrt();
    (rms, block.len() - last - 1)
}

struct VoiceGate {
    floor: f32,
    pre_roll: VecDeque<i16>,
    controlled: bool,
    pending_samples: usize,
    in_speech: bool,
    quiet: usize,
    samples: Vec<i16>,
}

impl VoiceGate {
    fn new() -> Self {
        Self {
            floor: MIN_FLOOR,
            controlled: false,
            pre_roll: VecDeque::with_capacity(PRE_ROLL),
            pending_samples: 0,
            in_speech: false,
            quiet: 0,
            samples: Vec::new(),
        }
    }

    // A clip consisting of just one loud block can also be confirmed by
    // digital silence or EOF. A lone spike amid mic noise doesn't qualify.
    fn isolated_burst(&self) -> bool {
        self.pending_samples != 0 && self.pending_samples == self.pre_roll.len()
    }

    fn starts(&mut self, block: &[i16], level: f32) -> bool {
        let loud = level >= 3.0 * self.floor;
        if (loud && self.pending_samples != 0) || (level == 0.0 && self.isolated_burst()) {
            self.pending_samples = 0;
            return true;
        }

        self.pending_samples = if loud { block.len() } else { 0 };
        // At startup the onset threshold can be below MAX_FLOOR. Let even
        // an unconfirmed peak in the ambient range inform the next block.
        if !loud || level <= MAX_FLOOR {
            // Adapt upward quickly within the ambient cap so a short warm-up noise
            // raises the noise floor before speech starts, while decaying slowly.
            let alpha = if level > self.floor { 0.40 } else { 0.05 };
            self.floor = (self.floor + alpha * (level - self.floor)).clamp(MIN_FLOOR, MAX_FLOOR);
        }
        if level == 0.0 && !self.controlled {
            self.pre_roll.clear();
        } else {
            let excess = (self.pre_roll.len() + block.len()).saturating_sub(if self.controlled {
                RATE / 10 + BLOCK
            } else {
                PRE_ROLL
            });
            self.pre_roll.drain(..excess);
            self.pre_roll.extend(block);
        }
        false
    }
}

pub(in crate::models) enum SpeechSegment {
    Start,
    Early(Pcm),
    Retract,
    Upload { samples: Pcm, finish: bool },
    /// Part of the utterance never reached the recognizer; none of it may commit.
    Lost,
}

pub(in crate::models) fn speech_segments(
    ctx: Ctx,
    mut pcm: Input<Pcm>,
    mut policy: Option<super::CapturePolicy>,
    local: bool,
) -> Output<SpeechSegment> {
    output(ctx, move |events| async move {
        let mut gate = VoiceGate::new();
        gate.controlled = policy.is_some();
        let eot = policy.as_mut().and_then(|p| p.eot.take());
        let mut previous_tail = Vec::new();
        let mut extended = false;
        let (early, silence, minimum, check) = policy.map_or((SILENCE, SILENCE, 0, None), |cfg| {
            (cfg.early, cfg.silence, cfg.minimum, cfg.check)
        });
        let mut block = Vec::with_capacity(BLOCK);
        let mut speculative = false;
        let mut rolled = false;
        let mut voiced = 0;
        let mut frame = Vec::new().into_iter();
        // Set from a gap in the audio to the next pause: whether Start was sent for it.
        let mut lost: Option<bool> = None;
        loop {
            let mut eof = false;
            let mut gap = false;
            while block.len() < BLOCK {
                if let Some(sample) = frame.next() {
                    block.push(sample);
                    if gate.samples.len() + block.len() == MAX_SAMPLES {
                        break;
                    }
                    if gate.in_speech
                        && [
                            early,
                            if extended {
                                silence.saturating_mul(2)
                            } else {
                                silence
                            },
                        ]
                        .contains(&(gate.quiet + block.len()))
                        && block_level(&block).0 < 2.0 * gate.floor
                    {
                        break;
                    }
                } else if let Some(next) = pcm.next().await {
                    tokio::task::consume_budget().await;
                    if gate.controlled && next.is_empty() {
                        gap = true;
                        break;
                    }
                    frame = next.into_iter();
                } else {
                    eof = true;
                    break;
                }
            }
            if gap {
                // Speech on either side may be half a command. Listen on, but
                // commit nothing until the speaker pauses.
                if speculative {
                    events.emit(SpeechSegment::Retract).await?;
                    speculative = false;
                }
                let started = rolled || (gate.in_speech && voiced >= minimum);
                lost = Some(lost.unwrap_or(false) || started);
                block.clear();
                gate.samples.clear();
                gate.pre_roll.clear();
                gate.pending_samples = 0;
                gate.quiet = 0;
                gate.in_speech = true;
                voiced = 0;
                rolled = false;
                extended = false;
                previous_tail.clear();
                continue;
            }
            let (level, padding) = block_level(&block);
            if !gate.in_speech {
                let pending = gate.pending_samples;
                if !gate.starts(&block, level) {
                    gate.quiet = padding;
                    block.clear();
                    if !eof {
                        continue;
                    }
                    if !gate.isolated_burst() || minimum > 0 {
                        break;
                    }
                }
                voiced = pending;
                gate.samples.extend(gate.pre_roll.drain(..));
                if voiced >= minimum {
                    events.emit(SpeechSegment::Start).await?;
                }
            }
            gate.samples.extend_from_slice(&block);
            if level < 2.0 * gate.floor {
                gate.quiet += block.len();
            } else {
                let previous = voiced;
                voiced += block.len() - padding;
                if previous < minimum && voiced >= minimum && lost.is_none() {
                    events.emit(SpeechSegment::Start).await?;
                }
                gate.quiet = padding;
                extended = false;
                if speculative {
                    events.emit(SpeechSegment::Retract).await?;
                    speculative = false;
                }
            }
            block.clear();
            let full = gate.samples.len() >= MAX_SAMPLES;
            let mut pause = gate.quiet >= silence && check.is_none_or(|test| test(&gate.samples));
            if pause
                && lost.is_none()
                && voiced >= minimum
                && let Some(sidecar) = &eot
            {
                // A low probability can extend this pause once, never shorten
                // the configured silence or defer an utterance indefinitely.
                if !extended {
                    extended = !sidecar.complete(&previous_tail, &gate.samples).await;
                }
                pause = !extended || gate.quiet >= silence.saturating_mul(2);
            }
            gate.in_speech = !pause;
            if let Some(started) = lost {
                if pause || full {
                    gate.samples.clear();
                }
                if pause || eof {
                    lost = None;
                    if started {
                        events.emit(SpeechSegment::Lost).await?;
                    }
                }
                if eof {
                    break;
                }
                continue;
            }
            if gate.controlled && full && !pause {
                if eot.is_some() {
                    previous_tail =
                        gate.samples[MAX_SAMPLES - crate::models::wire::turn::WINDOW..].to_vec();
                }
                events
                    .emit(SpeechSegment::Upload {
                        samples: std::mem::take(&mut gate.samples),
                        finish: false,
                    })
                    .await?;
                rolled = true;
                speculative = false;
            } else if eof || full || pause {
                if gate.controlled && pause {
                    let keep = gate.quiet.min(RATE / 10).min(gate.samples.len());
                    gate.pre_roll
                        .extend(&gate.samples[gate.samples.len() - keep..]);
                }
                // Only a real pause can commit a live utterance. A quiet tail
                // across the WAV boundary needs no additional transcription.
                let has_voice = gate.samples.len() > gate.quiet;
                if (!gate.controlled || pause) && (rolled || has_voice) && voiced >= minimum {
                    if !has_voice {
                        gate.samples.clear();
                    }
                    events
                        .emit(SpeechSegment::Upload {
                            samples: std::mem::take(&mut gate.samples),
                            finish: true,
                        })
                        .await?;
                } else if speculative || rolled {
                    events.emit(SpeechSegment::Retract).await?;
                }
                gate.samples.clear();
                speculative = false;
                rolled = false;
                extended = false;
                previous_tail.clear();
            } else if !speculative
                && local
                && early < silence
                && gate.quiet >= early.max(1)
                && voiced >= minimum
                && gate.samples.len() > gate.quiet
            {
                speculative = true;
                events.emit(SpeechSegment::Early(gate.samples.clone())).await?;
            }
            if eof {
                break;
            }
        }
        Ok(())
    })
}

// Keep the microphone draining even while a committed upload or a Decider
// is pending. Bound the queue by utterance events, not by tiny PCM packets.
pub(in crate::models) fn continuous_segments(
    mut segments: Output<SpeechSegment>,
) -> Output<SpeechSegment> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = tx.closed() => break,
                next = segments.next() => {
                    let Some(event) = next else { break };
                    if tx.send(event).await.is_err() { break; }
                }
            }
        }
    });
    futures::stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed()
}

impl Speech for Transcriber {
    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        super::capture_segmented(ctx, pcm, self.local, |ctx, pcm, policy| {
            self.recognize(ctx, pcm, policy)
        })
    }
}

impl Transcriber {
    fn recognize(
        &self,
        ctx: Ctx,
        pcm: Input<Pcm>,
        policy: Option<super::CapturePolicy>,
    ) -> Output<SpeechEvent> {
        let controlled = policy.is_some();
        let free = self.local
            && self
                .billing
                .route()
                .is_none_or(|r| matches!(r.tariff, None | Some(crate::models::Tariff::FreeLocal)));
        let chunks = speech_segments(ctx.clone(), pcm, policy, free);
        let mut chunks = if controlled {
            continuous_segments(chunks)
        } else {
            chunks
        };
        let client = self.clone();
        output(ctx.clone(), move |events| async move {
            let request = |samples, preview: bool| {
                client
                    .transcribe(&ctx, samples, preview.then_some(&events), controlled)
                    .boxed()
            };
            let mut failures = super::FailureStreak::default();
            // Dropping this single speculative future cancels its HTTP request.
            let mut active = None;
            let mut text: Option<String> = None;
            let mut prefix = String::new();
            let mut discard = false;
            loop {
                tokio::select! {
                    biased;
                    chunk = chunks.next() => match chunk.transpose()? {
                        None => return Ok(()),
                        Some(SpeechSegment::Start) => events.emit(SpeechEvent::SpeechStarted).await?,
                        Some(SpeechSegment::Early(samples)) => {
                            if !discard { active = Some(request(samples, prefix.is_empty())); }
                        }
                        Some(SpeechSegment::Retract) => {
                            active = None;
                            text = None;
                            events.emit(SpeechEvent::Partial(String::new())).await?;
                        }
                        Some(SpeechSegment::Lost) => {
                            active = None;
                            text = None;
                            prefix.clear();
                            discard = false;
                            events.emit(SpeechEvent::SpeechEnded).await?;
                        }
                        Some(SpeechSegment::Upload { samples, finish }) => {
                            if let Some(done) = text.take() {
                                append_segment(&mut prefix, &done);
                            } else if !discard && !samples.is_empty() {
                                let show_preview = finish && prefix.is_empty();
                                let upload = active.take().unwrap_or_else(|| request(samples, show_preview));
                                match upload.await {
                                    Ok(done) => {
                                        failures.reset();
                                        append_segment(&mut prefix, &done);
                                    }
                                    Err(error)
                                        if controlled
                                            && one_off(&error)
                                            && failures.tolerates() =>
                                    {
                                        // A missing segment invalidates the whole command.
                                        // Keep draining the same mic through its next pause.
                                        tracing::warn!(
                                            "Speech upload failed, dropping incomplete utterance: {error}"
                                        );
                                        prefix.clear();
                                        discard = true;
                                    }
                                    Err(error) => return Err(error),
                                }
                            }
                            if finish {
                                if !discard {
                                    events.emit(SpeechEvent::Final(std::mem::take(&mut prefix))).await?;
                                }
                                discard = false;
                                events.emit(SpeechEvent::SpeechEnded).await?;
                            }
                        }
                    },
                    result = async { active.as_mut().unwrap().await }, if active.is_some() => {
                        active = None;
                        // Retry a failed speculative upload only at commit.
                        if let Ok(done) = result {
                            let mut hypothesis = preview(&prefix);
                            append_segment(&mut hypothesis, &done);
                            events.emit(SpeechEvent::Partial(preview(&hypothesis))).await?;
                            text = Some(done);
                        }
                    }
                }
            }
        })
    }
}

/// Failures the next upload may well not repeat.
fn one_off(error: &ModelError) -> bool {
    match error {
        ModelError::Transport(message) => !super::setup_rejected(message),
        ModelError::DeadlineExceeded | ModelError::Protocol(_) => true,
        _ => false,
    }
}

// The frozen reqwest feature set omits multipart. Each upload has a fresh
// boundary, a model field, an optional stream field, and a little-endian PCM WAV.
fn multipart(boundary: &str, model: &str, pcm: &[i16], stream: bool) -> Vec<u8> {
    let field =
        |name: &str| format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"");
    let mut bytes = format!("{}\r\n\r\n{model}\r\n", field("model")).into_bytes();
    if stream {
        bytes.extend(format!("{}\r\n\r\ntrue\r\n", field("stream")).bytes());
    }
    bytes.extend(
        format!(
            "{}; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
            field("file")
        )
        .bytes(),
    );

    let size = (pcm.len() * 2) as u32;
    bytes.extend(b"RIFF");
    bytes.extend((36 + size).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16_u32.to_le_bytes());
    bytes.extend(1_u16.to_le_bytes()); // PCM
    bytes.extend(1_u16.to_le_bytes()); // mono
    bytes.extend((RATE as u32).to_le_bytes());
    bytes.extend((RATE as u32 * 2).to_le_bytes());
    bytes.extend(2_u16.to_le_bytes());
    bytes.extend(16_u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(size.to_le_bytes());
    bytes.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
    bytes.extend(format!("\r\n--{boundary}--\r\n").bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::{Ctx, RATE, SpeechSegment, speech_segments, stream_rejected};
    use crate::models::speech::CapturePolicy;
    use futures::StreamExt;

    #[tokio::test]
    async fn speech_around_lost_audio_is_dropped_and_the_next_utterance_uploads() {
        let voice = vec![6_000i16; RATE / 2];
        let pause = vec![0i16; RATE];
        let policy = CapturePolicy::plain(RATE / 5, RATE / 4, RATE / 20);
        let frames = [
            voice.clone(),
            Vec::new(),
            voice.clone(),
            pause.clone(),
            voice.clone(),
            pause,
        ];
        let segments: Vec<_> = speech_segments(
            Ctx {
                budget: None,
                memory: Default::default(),
                execution_mode: Default::default(),
                command_origin: None,
                session_id: "test".into(),
                generation_id: 1,
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(10),
                cancellation_token: Default::default(),
            },
            futures::stream::iter(frames).boxed(),
            Some(policy),
            true,
        )
        .map(|segment| match segment.unwrap() {
            SpeechSegment::Start => "start",
            SpeechSegment::Early(_) => "early",
            SpeechSegment::Retract => "retract",
            SpeechSegment::Lost => "lost",
            SpeechSegment::Upload { finish: true, .. } => "upload",
            SpeechSegment::Upload { finish: false, .. } => "partial upload",
        })
        .filter(|segment| futures::future::ready(!matches!(*segment, "early" | "retract")))
        .collect()
        .await;
        assert_eq!(segments, ["start", "lost", "start", "upload"]);
    }

    #[test]
    fn retry_only_recognized_http_statuses_with_or_without_details() {
        for status in ["HTTP 400", "HTTP 422", "HTTP 501"] {
            assert!(stream_rejected(status));
            assert!(stream_rejected(&format!("{status} (unsupported stream)")));
        }
        for other in [
            "HTTP 4000",
            "HTTP 401",
            "HTTP 503 (HTTP 422)",
            "HTTP request failed",
        ] {
            assert!(!stream_rejected(other));
        }
    }
}
