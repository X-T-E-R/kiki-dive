use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

use super::*;

/// Deterministic, device-free audio. One capture stream is active at a time.
///
/// By default (`auto_render_first_audible == false`), submitting PCM via
/// `play_keyed_24k` queues packets without firing [`FirstAudibleSlot`] so tests
/// can verify that `sync_with_audio` waits for actual render callbacks rather
/// than `enqueue Ok`. Call [`MockAudio::render_next_packet`] or enable
/// [`MockAudio::set_auto_render`] to simulate hardware consumption.
#[derive(Default)]
pub struct MockAudio {
    capture: Mutex<Option<mpsc::Sender<Result<Pcm, AudioError>>>>,
    output: Mutex<Output>,
}

#[derive(Default)]
struct Output {
    pending: Vec<(Option<PlaybackKey>, Pcm)>,
    rendered_log: Vec<(Option<PlaybackKey>, Pcm)>,
    key: Option<PlaybackKey>,
    position: Option<PlaybackPosition>,
    interrupted: Option<PlaybackPosition>,
    flushes: usize,
    muted_immediately: bool,
    auto_render_first_audible: bool,
    unavailable_reason: Option<String>,
    first_audible: BTreeMap<(u64, u64), Arc<FirstAudibleSlot>>,
    cancelled_keys: BTreeSet<(u64, u64)>,
    output_device_id: Option<String>,
    input_device_id: Option<String>,
}

impl MockAudio {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_auto_render(&self, enabled: bool) {
        self.output.lock().unwrap().auto_render_first_audible = enabled;
    }

    pub fn set_unavailable(&self, reason: Option<String>) {
        self.output.lock().unwrap().unavailable_reason = reason;
    }

    pub fn configured_output_device(&self) -> Option<String> {
        self.output.lock().unwrap().output_device_id.clone()
    }

    pub fn configured_input_device(&self) -> Option<String> {
        self.output.lock().unwrap().input_device_id.clone()
    }

    /// Inject a microphone frame into the open capture stream.
    pub fn push_capture(&self, pcm: Pcm) -> Result<(), AudioError> {
        self.capture
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(|| AudioError::Capture(std::io::ErrorKind::NotConnected.to_string()))?
            .try_send(Ok(pcm))
            .map_err(|error| AudioError::Capture(error.to_string()))
    }

    pub fn set_playback_position(&self, position: Option<PlaybackPosition>) {
        self.output.lock().unwrap().position = position;
    }
    pub fn playback_key(&self) -> Option<PlaybackKey> {
        self.output.lock().unwrap().key
    }
    pub fn heard_prefix(&self) -> Option<PlaybackPosition> {
        self.output.lock().unwrap().interrupted
    }

    pub fn playback(&self) -> Vec<Pcm> {
        self.output
            .lock()
            .unwrap()
            .pending
            .iter()
            .map(|(_, pcm)| pcm.clone())
            .collect()
    }

    pub fn keyed_playback(&self) -> Vec<(Option<PlaybackKey>, Pcm)> {
        self.output.lock().unwrap().pending.clone()
    }

    pub fn rendered_log(&self) -> Vec<(Option<PlaybackKey>, Pcm)> {
        self.output.lock().unwrap().rendered_log.clone()
    }

    /// Simulate the hardware renderer consuming the next queued packet at
    /// `playback_ns`, firing [`FirstAudibleSlot`] strictly when a sample
    /// exceeds [`AUDIBLE_SAMPLE_THRESHOLD`] and the packet's key has not been
    /// cancelled.
    pub fn render_next_packet(&self, playback_ns: u64) -> Option<(Option<PlaybackKey>, Pcm)> {
        let mut output = self.output.lock().unwrap();
        while !output.pending.is_empty() {
            let (key, pcm) = output.pending.remove(0);
            if output.muted_immediately {
                continue;
            }
            if let Some(k) = key {
                if output.cancelled_keys.contains(&(k.epoch.0, k.output_id.0)) {
                    // Cancelled key produces zero non-silent samples on the renderer.
                    continue;
                }
                if pcm
                    .iter()
                    .any(|&s| s.saturating_abs() >= AUDIBLE_SAMPLE_THRESHOLD)
                {
                    if let Some(slot) = output.first_audible.get(&(k.epoch.0, k.output_id.0)) {
                        slot.notify_audible(playback_ns, PlaybackPrecision::Confirmed);
                    }
                }
            }
            output.rendered_log.push((key, pcm.clone()));
            return Some((key, pcm));
        }
        None
    }

    /// Simulate the device finishing every pending frame.
    pub fn take_playback(&self) -> Vec<Pcm> {
        std::mem::take(&mut self.output.lock().unwrap().pending)
            .into_iter()
            .map(|(_, pcm)| pcm)
            .collect()
    }

    pub fn flush_count(&self) -> usize {
        self.output.lock().unwrap().flushes
    }

    pub fn was_muted_immediately(&self) -> bool {
        self.output.lock().unwrap().muted_immediately
    }
}

impl AudioBackend for MockAudio {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        *self.capture.lock().unwrap() = Some(tx);
        capture_stream(rx)
    }

    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        let generation = self.flush_count();
        Box::pin(async move {
            let mut output = self.output.lock().unwrap();
            if let Some(reason) = &output.unavailable_reason {
                return Err(AudioError::Unavailable(reason.clone()));
            }
            if !pcm.is_empty() && generation == output.flushes {
                let key = output.key;
                if let Some(k) = key {
                    if output.cancelled_keys.contains(&(k.epoch.0, k.output_id.0)) {
                        return Ok(());
                    }
                }
                output.muted_immediately = false;
                if output.auto_render_first_audible {
                    if let Some(k) = key {
                        if pcm
                            .iter()
                            .any(|&s| s.saturating_abs() >= AUDIBLE_SAMPLE_THRESHOLD)
                        {
                            if let Some(slot) =
                                output.first_audible.get(&(k.epoch.0, k.output_id.0))
                            {
                                slot.notify_audible(0, PlaybackPrecision::Confirmed);
                            }
                        }
                    }
                    output.rendered_log.push((key, pcm));
                } else {
                    output.pending.push((key, pcm));
                }
            }
            Ok(())
        })
    }

    fn play_keyed_24k(&self, key: PlaybackKey, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.output.lock().unwrap().key = Some(key);
        self.play_24k(pcm)
    }

    fn observe_first_audible(&self, key: PlaybackKey) -> Option<Arc<FirstAudibleSlot>> {
        let mut output = self.output.lock().unwrap();
        let slot = output
            .first_audible
            .entry((key.epoch.0, key.output_id.0))
            .or_insert_with(|| FirstAudibleSlot::new(key))
            .clone();
        Some(slot)
    }

    fn mute_immediately(&self) {
        self.output.lock().unwrap().muted_immediately = true;
    }

    fn cancel_playback_key(&self, key: PlaybackKey) {
        let mut output = self.output.lock().unwrap();
        let id = (key.epoch.0, key.output_id.0);
        output.cancelled_keys.insert(id);
        output.first_audible.remove(&id);
        output.pending.retain(|(k, _)| *k != Some(key));
    }

    fn set_output_device(&self, device_id: Option<String>) -> Result<(), AudioError> {
        self.output.lock().unwrap().output_device_id = device_id;
        Ok(())
    }

    fn set_input_device(&self, device_id: Option<String>) -> Result<(), AudioError> {
        self.output.lock().unwrap().input_device_id = device_id;
        Ok(())
    }

    fn playback_position(&self) -> Option<PlaybackPosition> {
        self.output.lock().unwrap().position
    }

    fn interrupted(&self, prefix: PlaybackPosition) {
        let mut output = self.output.lock().unwrap();
        output.interrupted = Some(prefix);
        output
            .first_audible
            .remove(&(prefix.key.epoch.0, prefix.key.output_id.0));
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            let mut output = self.output.lock().unwrap();
            output.pending.clear();
            output.position = None;
            output.key = None;
            output.first_audible.clear();
            output.cancelled_keys.clear();
            output.muted_immediately = false;
            output.flushes += 1;
            Ok(())
        })
    }

    fn is_playing(&self) -> bool {
        !self.output.lock().unwrap().pending.is_empty()
    }

    fn is_playing_key(&self, key: PlaybackKey) -> bool {
        self.output
            .lock()
            .unwrap()
            .pending
            .iter()
            .any(|(k, _)| *k == Some(key))
    }
}
