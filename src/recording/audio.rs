//! Passive, timestamped mono mix. The controller owns the tap subscription lifetime.

use std::{
    collections::VecDeque,
    sync::{LazyLock, mpsc::Receiver},
    time::Instant,
};

use crate::audio::{AudioTap, AudioTapFrame, TapSource};

pub const MIX_RATE_HZ: u32 = 48_000;

/// Shared monotonic clock for both device streams and the recording timeline.
/// CPAL's input and output stream clocks need not share an origin.
pub fn timestamp_ns() -> u64 {
    static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
    ORIGIN.elapsed().as_nanos() as u64
}

pub struct AudioMixer {
    frames: Receiver<AudioTapFrame>,
    origin_ns: u64,
    cursor: u64,
    next: [u64; 2],
    queued: VecDeque<AudioTapFrame>,
    pending: VecDeque<i16>,
    has_audio: bool,
}

impl AudioMixer {
    pub fn subscribe(tap: &AudioTap, origin_ns: u64) -> Self {
        Self {
            frames: tap.subscribe(64),
            origin_ns,
            cursor: 0,
            next: [0; 2],
            queued: VecDeque::new(),
            pending: VecDeque::new(),
            has_audio: false,
        }
    }

    pub fn has_audio(&self) -> bool {
        self.has_audio || !self.queued.is_empty()
    }

    fn position(&self, ns: u64) -> u64 {
        (u128::from(ns.saturating_sub(self.origin_ns)) * u128::from(MIX_RATE_HZ) / 1_000_000_000)
            as u64
    }

    /// Emit up to 20 ms at a time, with the first sample's index relative to
    /// video start. No output before the first real packet, even during pauses.
    pub fn drain(&mut self, until_ns: u64, muted: bool, mut emit: impl FnMut(u64, &[i16])) {
        let end = self.position(until_ns);
        if muted {
            self.frames.try_iter().for_each(drop);
            self.queued.clear();
            self.pending.clear();
            self.next = [0; 2];
        } else {
            // Playback is timestamped in the future. Keep it queued until the
            // mic has had a chance to deliver the preceding samples.
            self.queued.extend(self.frames.try_iter());
            self.queued
                .make_contiguous()
                .sort_by_key(|f| f.timestamp_ns);
            while let Some(frame) = self.queued.pop_front() {
                if frame.timestamp_ns >= until_ns {
                    self.queued.push_front(frame);
                    break;
                }
                self.mix(frame);
            }
        }
        if !self.has_audio {
            // The normal mix has a short delay. Never rewind past a muted interval.
            self.cursor = self.cursor.max(end);
            return;
        }
        let mut chunk = [0; 960];
        while self.cursor < end {
            let count = chunk.len().min((end - self.cursor) as usize);
            for sample in &mut chunk[..count] {
                *sample = self.pending.pop_front().unwrap_or_default();
            }
            emit(self.cursor, &chunk[..count]);
            self.cursor += count as u64;
        }
    }

    fn mix(&mut self, frame: AudioTapFrame) {
        let (channel, factor) = match frame.source {
            TapSource::Mic16k => (0, 3),
            TapSource::Playback24k => (1, 2),
            // System loopback frames are routed only to realtime fan-out consumers,
            // never mixed implicitly into operator mic+playback recordings.
            TapSource::SystemLoopback16k => return,
        };
        let mut start = self.position(frame.timestamp_ns);
        let next = self.next[channel];
        // Keep adjacent device packets contiguous across small callback jitter.
        if next != 0 && start.abs_diff(next) < u64::from(MIX_RATE_HZ / 200) {
            start = next;
        }
        let end = start + (frame.samples.len() * factor) as u64;
        if end <= self.cursor {
            return;
        }
        self.next[channel] = end;
        if !self.has_audio {
            self.cursor = start.max(self.cursor);
            self.has_audio = true;
        }
        let len = (end - self.cursor) as usize;
        self.pending.resize(self.pending.len().max(len), 0);
        let skipped = self.cursor.saturating_sub(start) as usize;
        let offset = start.saturating_sub(self.cursor) as usize;
        for (i, dest) in self.pending.range_mut(offset..len).enumerate() {
            let index = (skipped + i) / factor;
            let phase = ((skipped + i) % factor) as i32;
            let a = frame.samples[index];
            let b = frame.samples.get(index + 1).copied().unwrap_or(a);
            let interpolated = i32::from(a) + (i32::from(b) - i32::from(a)) * phase / factor as i32;
            *dest = dest.saturating_add(interpolated as i16);
        }
    }
}
