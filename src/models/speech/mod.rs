mod eot;
mod keyword;
pub(in crate::models) mod openai;

pub use eot::with_eot;

use std::sync::Arc;

use futures::{StreamExt, stream};

use super::{
    Ctx, Input, ModelError, Output, Pcm, ProfileConfig, Speech, SpeechEvent,
    exchange::usage::Billing,
};

/// Already-transcribed input bypasses STT. Speech::open accepts only PCM, so
/// passthrough also forwards raw audio unchanged for an audio-capable brain.
pub fn passthrough(text: impl Into<String>) -> SpeechEvent {
    SpeechEvent::Final(text.into())
}

impl SpeechEvent {
    /// The frozen event contract uses SpeechStarted to interrupt local playback.
    #[allow(non_upper_case_globals)]
    pub const BargeIn: Self = Self::SpeechStarted;
}

pub(crate) struct Disabled;
pub(super) struct Passthrough;

#[cfg(feature = "voice-hub")]
struct UnboundVoiceHubSpeech;

#[cfg(feature = "voice-hub")]
impl Speech for UnboundVoiceHubSpeech {
    fn open(&self, _ctx: Ctx, _pcm: Input<Pcm>) -> Output<SpeechEvent> {
        stream::once(async {
            Err(ModelError::Unavailable(
                "voice-hub speech adapter requires resident VoiceRuntime binding".into(),
            ))
        })
        .boxed()
    }
}

impl Speech for Disabled {
    fn open(&self, _: Ctx, _: Input<Pcm>) -> Output<SpeechEvent> {
        stream::empty().boxed()
    }
}

impl Speech for Passthrough {
    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        capture(ctx, pcm, false, |ctx, pcm, _| {
            futures::stream::unfold(Some((ctx.cancellation_token, pcm)), |state| async move {
                let (cancel, mut pcm) = state?;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Some((Err(ModelError::Cancelled), None)),
                    frame = pcm.next() => {
                        frame.map(|audio| (Ok(SpeechEvent::Audio(audio)), Some((cancel, pcm))))
                    }
                }
            })
            .boxed()
        })
    }
}

pub fn build(
    profile: &ProfileConfig,
    api_key: Option<&str>,
) -> Result<Arc<dyn Speech>, ModelError> {
    bind(profile, api_key, Billing::default())
}

pub(super) fn bind(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    billing: Billing,
) -> Result<Arc<dyn Speech>, ModelError> {
    match profile.adapter.as_str() {
        "disabled" => Ok(Arc::new(Disabled)),
        "passthrough" => Ok(Arc::new(Passthrough)),
        "voice-hub" => {
            #[cfg(feature = "voice-hub")]
            {
                Ok(Arc::new(UnboundVoiceHubSpeech))
            }
            #[cfg(not(feature = "voice-hub"))]
            {
                Err(ModelError::Unavailable(
                    "voice-hub speech adapter requires `deskdive/voice-hub` feature".into(),
                ))
            }
        }
        "gemini-live" => Ok(Arc::new(
            super::brain::gemini_live::Live::new(profile, api_key)?.routed(billing, false),
        )),
        "openai-realtime" => Ok(Arc::new(
            super::wire::realtime::OpenAiRealtime::client(
                profile,
                api_key,
                super::brain::MotorMode::Unspecified,
                true,
            )?
            .routed(billing, false),
        )),
        "openai-transcription" | "openai-transcribe" | "openai-stt" => Ok(Arc::new(
            openai::Transcriber::new(profile, api_key, billing)?,
        )),
        _ => Err(ModelError::Config("Unknown speech adapter".into())),
    }
}

// Speech::open is shared with streaming duplex adapters. Bind the per-owner
// policy only while constructing a stream, never globally across sessions.
pub type TurnCheck = fn(&[i16]) -> bool;

pub(in crate::models) fn loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
    }
}

/// Failed utterances in a row on a live microphone. One of them is not worth the microphone, but
/// a recognizer that is down must not look like a microphone that hears nothing.
#[derive(Default)]
pub(in crate::models) struct FailureStreak(u32);

impl FailureStreak {
    /// Count a failed utterance; `false` once the stream should report the error instead.
    pub(in crate::models) fn tolerates(&mut self) -> bool {
        self.0 += 1;
        self.0 < 3
    }

    pub(in crate::models) fn reset(&mut self) {
        self.0 = 0;
    }
}

/// HTTP errors that will answer every utterance alike: wrong key, wrong address.
pub(in crate::models) fn setup_rejected(error: &str) -> bool {
    ["HTTP 401", "HTTP 403", "HTTP 404"]
        .iter()
        .any(|status| error.starts_with(status))
}

/// Wake words are matched on the transcript, so everything the microphone hears has to be
/// recognized first. That may only happen on this machine.
pub(crate) const WAKE_NEEDS_LOCAL_ASR: &str =
    "已启用唤醒词，此时语音只能在本机识别。请改用本地模型、自定义脚本或本机地址的 HTTP 识别，或者关闭唤醒词";

pub(in crate::models) struct CapturePolicy {
    pub(super) eot: Option<eot::Sidecar>,
    pub(in crate::models) early: usize,
    pub(in crate::models) silence: usize,
    pub(in crate::models) minimum: usize,
    pub(in crate::models) check: Option<TurnCheck>,
    // When wake is required, only a verified local recognizer can take PCM.
    local_only: Option<Input<Pcm>>,
}

#[cfg(test)]
impl CapturePolicy {
    pub(super) fn plain(early: usize, silence: usize, minimum: usize) -> Self {
        Self {
            eot: None,
            early,
            silence,
            minimum,
            check: None,
            local_only: None,
        }
    }
}

tokio::task_local! {
    static POLICY: std::cell::RefCell<Option<CapturePolicy>>;
}

pub fn open_controlled(
    speech: &dyn Speech,
    ctx: Ctx,
    pcm: Input<Pcm>,
    config: &crate::control::ControlConfig,
) -> Output<SpeechEvent> {
    open_with_turncheck(speech, ctx, pcm, config, None)
}

/// A local end-of-turn check may extend a pause, never shorten it.
pub fn open_with_turncheck(
    speech: &dyn Speech,
    ctx: Ctx,
    pcm: Input<Pcm>,
    config: &crate::control::ControlConfig,
    check: Option<TurnCheck>,
) -> Output<SpeechEvent> {
    let (pcm, local_only) = if config.wake_enabled {
        (stream::pending().boxed(), Some(pcm))
    } else {
        (pcm, None)
    };
    let samples = |ms: u64| (ms as usize).saturating_mul(16);
    let policy = CapturePolicy {
        early: samples(config.early_asr_ms),
        silence: samples(config.min_silence_ms),
        minimum: samples(config.min_speech_ms),
        check,
        eot: None,
        local_only,
    };
    POLICY.sync_scope(std::cell::RefCell::new(Some(policy)), || {
        speech.open(ctx, pcm)
    })
}

/// Only built-in live microphone streams outlive the caller's request
/// deadline. Files and third-party Speech implementations keep their context.
/// Audio lost to a stalled recognizer is replaced with a second of silence.
pub(in crate::models) fn capture(
    ctx: Ctx,
    pcm: Input<Pcm>,
    loopback_stt: bool,
    open: impl FnOnce(Ctx, Input<Pcm>, Option<CapturePolicy>) -> Output<SpeechEvent>,
) -> Output<SpeechEvent> {
    capture_with_gap(ctx, pcm, loopback_stt, vec![0; openai::RATE], open)
}

/// [`capture`] for recognizers that split utterances themselves. They get an
/// empty frame where audio was lost and drop the utterance around it.
pub(in crate::models) fn capture_segmented(
    ctx: Ctx,
    pcm: Input<Pcm>,
    loopback_stt: bool,
    open: impl FnOnce(Ctx, Input<Pcm>, Option<CapturePolicy>) -> Output<SpeechEvent>,
) -> Output<SpeechEvent> {
    capture_with_gap(ctx, pcm, loopback_stt, Vec::new(), open)
}

fn capture_with_gap(
    mut ctx: Ctx,
    pcm: Input<Pcm>,
    loopback_stt: bool,
    gap: Pcm,
    open: impl FnOnce(Ctx, Input<Pcm>, Option<CapturePolicy>) -> Output<SpeechEvent>,
) -> Output<SpeechEvent> {
    let Some(mut policy) = POLICY.try_with(|slot| slot.take()).ok().flatten() else {
        return open(ctx, pcm, None);
    };
    let pcm = match policy.local_only.take() {
        Some(local) if loopback_stt => local,
        Some(_) => {
            return stream::once(async {
                Err(ModelError::Config(WAKE_NEEDS_LOCAL_ASR.into()))
            })
            .boxed();
        }
        None => pcm,
    };
    // An empty frame means lost audio here, so a device must not send its own.
    let pcm = pcm
        .filter(|frame| futures::future::ready(!frame.is_empty()))
        .boxed();
    // Match the owner's warm dialogue horizon. Cancellation owns capture,
    // and each HTTP upload gets a fresh deadline in BoundedWire.
    ctx.deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(u32::MAX.into());
    keyword::monitor(pcm, gap, |pcm| open(ctx, pcm, Some(policy)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_passthrough_preserves_whitespace_and_unicode() {
        assert_eq!(
            passthrough("  你好\n"),
            SpeechEvent::Final("  你好\n".into())
        );
    }
}
