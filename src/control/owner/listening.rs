//! Keeps local listening alive across recognizer and microphone failures.

use super::*;
use crate::control::{SpeechListenFault, SpeechListenState, SpeechListenStatus};

const FAILURE_LIMIT: u32 = 8;
const MAX_BACKOFF: Duration = Duration::from_secs(10);
/// A microphone that delivered audio for this long had recovered.
const STEADY: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct SpeechHealth {
    failures: u32,
    last: Option<(SpeechListenFault, String)>,
    retry_at: Option<Instant>,
    failed: bool,
    opened_at: Option<Instant>,
}

impl SpeechHealth {
    /// Only an explicit user action clears a terminal failure.
    pub(super) fn blocked(&self) -> bool {
        self.failed || self.retry_at.is_some()
    }

    pub(super) fn wakeup(&self) -> Option<Instant> {
        self.retry_at
    }

    pub(super) fn due(&mut self) {
        self.retry_at = None;
    }

    pub(super) fn opened(&mut self) {
        self.opened_at = Some(Instant::now());
    }

    pub(super) fn heard(&mut self) {
        self.failures = 0;
        self.last = None;
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Schedules a retry unless retrying cannot help. Returns whether the user
    /// should be told, which is once per run of failures and once at the end.
    fn record(&mut self, fault: SpeechListenFault, detail: String) -> bool {
        let steady = self.opened_at.take().is_some_and(|at| at.elapsed() >= STEADY);
        if fault == SpeechListenFault::Microphone && steady {
            self.failures = 0;
        }
        self.failures = self.failures.saturating_add(1);
        self.last = Some((fault, detail));
        self.failed =
            fault == SpeechListenFault::Configuration || self.failures >= FAILURE_LIMIT;
        self.retry_at = (!self.failed).then(|| {
            let backoff = Duration::from_millis(250) * 2_u32.pow((self.failures - 1).min(6));
            Instant::now() + backoff.min(MAX_BACKOFF)
        });
        self.failed || self.failures == 1
    }
}

impl Owner {
    pub(super) fn speech_status(&self) -> SpeechListenStatus {
        let health = &self.speech_health;
        let state = if self.speech.is_some() {
            SpeechListenState::Listening
        } else if health.failed {
            SpeechListenState::Failed
        } else if health.retry_at.is_some() {
            SpeechListenState::Recovering
        } else {
            SpeechListenState::Off
        };
        if state == SpeechListenState::Off
            && self.assistant_power_active
            && self.byok_background_enabled
            && !self.muted
            && !self.models.capabilities.speech_input
        {
            return SpeechListenStatus {
                fault: Some(SpeechListenFault::Configuration),
                detail: Some("No speech recognizer is configured".into()),
                wake_enabled: self.config.wake_enabled,
                ..Default::default()
            };
        }
        let last = health
            .last
            .as_ref()
            .filter(|_| state != SpeechListenState::Listening);
        SpeechListenStatus {
            state,
            fault: last.map(|(fault, _)| *fault),
            detail: last.map(|(_, detail)| detail.clone()),
            consecutive_failures: health.failures,
            wake_enabled: self.config.wake_enabled,
        }
    }

    /// Listens again because the user asked for it, forgetting past failures.
    pub(super) fn listen_afresh(&mut self) {
        self.speech_health.reset();
        self.listen();
    }

    pub(super) async fn retry_listening(&mut self) {
        self.speech_health.due();
        if self.speech.is_some() || blocked(self.status.state) && self.status.state != Reviewing {
            return;
        }
        self.listen();
        if self.status.state == Listening {
            let _ = self.present().await;
        }
    }

    pub(super) fn set_speech_input(&mut self, input: crate::control::SpeechInputConfig) {
        let current = crate::control::SpeechInputConfig {
            wake_enabled: self.config.wake_enabled,
            wake_words: std::mem::take(&mut self.config.wake_words),
            early_asr_ms: self.config.early_asr_ms,
            min_silence_ms: self.config.min_silence_ms,
            min_speech_ms: self.config.min_speech_ms,
            // Read as speech starts, so it needs no fresh recognizer.
            barge_in: input.barge_in,
        };
        let changed = current != input;
        self.config.wake_enabled = input.wake_enabled;
        self.config.wake_words = input.wake_words;
        self.config.early_asr_ms = input.early_asr_ms;
        self.config.min_silence_ms = input.min_silence_ms;
        self.config.min_speech_ms = input.min_speech_ms;
        self.config.barge_in = input.barge_in;
        // A recognizer keeps the endpointing it was opened with. A wake word that
        // the recognizer cannot honor also fails there, so give it another try.
        if changed && (self.speech.is_some() || self.speech_health.blocked()) {
            self.speech = None;
            self.partial(String::new());
            self.listen_afresh();
        }
    }

    /// Drops the current utterance and schedules another attempt.
    pub(super) async fn speech_failed(&mut self, error: Option<ModelError>) {
        self.partial(String::new());
        let captured = self
            .speech
            .take()
            .and_then(|mic| mic.capture_error.lock().ok()?.take());
        // A stream that just ends said nothing went wrong, so nobody is alerted
        // before retries run out. The surface still shows it.
        let quiet = captured.is_none() && error.is_none();
        let (fault, detail) = match (captured, error) {
            (Some(detail), _) => (SpeechListenFault::Microphone, detail),
            (None, Some(error @ (ModelError::Config(_) | ModelError::MissingEnv { .. }))) => {
                (SpeechListenFault::Configuration, error.to_string())
            }
            (None, Some(error)) => (SpeechListenFault::Recognition, error.to_string()),
            (None, None) => (
                SpeechListenFault::Microphone,
                "Microphone stream ended".into(),
            ),
        };
        self.end_listening(fault, detail, quiet).await;
    }

    pub(super) async fn stop_listening(&mut self, fault: SpeechListenFault, detail: String) {
        self.end_listening(fault, detail, false).await;
    }

    async fn end_listening(&mut self, fault: SpeechListenFault, detail: String, quiet: bool) {
        self.speech = None;
        tracing::warn!("Voice input interrupted. {detail}");
        let news = self.speech_health.record(fault, detail.clone());
        if news && (!quiet || self.speech_health.failed) {
            self.report_error(detail);
        }
        if self.status.state == Listening {
            self.status.state = Ready;
            let _ = self.present().await;
        }
    }

    /// The desktop conversation owns everything the user says while it is
    /// attached. Answering here as well would be a second assistant without its
    /// history.
    pub(super) fn speech_belongs_to_client(&self) -> bool {
        #[cfg(feature = "voice-hub")]
        let attached = self
            .runtime
            .voice_runtime
            .as_ref()
            .is_some_and(|voice| voice.speech_subscriber_count() > 0);
        #[cfg(not(feature = "voice-hub"))]
        let attached = false;
        self.speech_text_forward_only || attached
    }

    pub(super) fn forward_speech(&self, text: String) {
        #[cfg(feature = "voice-hub")]
        if !self
            .runtime
            .voice_runtime
            .as_ref()
            .is_some_and(|voice| voice.publish_speech_final(None, None, text).is_some())
        {
            tracing::warn!("Recognized speech was dropped: the voice runtime is off");
        }
        #[cfg(not(feature = "voice-hub"))]
        let _ = text;
    }

    pub(super) fn audio_playing(&self) -> bool {
        self.audio.as_ref().is_some_and(|audio| audio.is_playing())
    }

    /// Ends speech and the current task but keeps the session on. Only the
    /// hotkey is an emergency stop.
    pub(super) async fn stop_by_voice(&mut self) {
        #[cfg(feature = "audio")]
        if let Some(gate) = &self.runtime.duplex_gate {
            gate.bump_playback_generation(crate::audio::PlaybackStopReason::LocalBargeIn);
        }
        if matches!(self.status.state, Paused | Terminated | Editing) {
            self.stop_playback().await;
        } else {
            self.interrupt_speech().await;
        }
    }
}

/// Phrases that end the current speech and task without a model round trip.
pub(super) fn is_stop_phrase(command: &str) -> bool {
    matches!(
        command
            .trim()
            .trim_end_matches(['.', '!', '。', '！'])
            .to_lowercase()
            .as_str(),
        "stop"
            | "emergency stop"
            | "停止"
            | "停"
            | "стоп"
            | "остановись"
            | "экстренная остановка"
            | "cancel"
            | "取消"
            | "отмена"
            | "отмени"
            | "отменить"
    )
}
