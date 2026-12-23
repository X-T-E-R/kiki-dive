//! Passive nonblocking audio tap shared between voice backends, operator
//! recording, and bounded real-time audio fan-out consumers (e.g. Skydive uplink
//! or duplex monitor).
//!
//! Recording keeps its dedicated single-subscriber slot (`subscribe`/`unsubscribe`)
//! so real-time consumers (`subscribe_realtime`) never hijack or require recording.

use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    mpsc::{self, Receiver, SyncSender},
};

pub const TAP_MIC_RATE_HZ: u32 = 16_000;
pub const TAP_PLAYBACK_RATE_HZ: u32 = 24_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapSource {
    Mic16k,
    Playback24k,
    SystemLoopback16k,
}

#[derive(Debug)]
pub struct AudioTapFrame {
    pub source: TapSource,
    pub timestamp_ns: u64,
    pub samples: Vec<i16>,
    _slot: Option<Slot>,
}

impl Clone for AudioTapFrame {
    fn clone(&self) -> Self {
        Self {
            source: self.source,
            timestamp_ns: self.timestamp_ns,
            samples: self.samples.clone(),
            _slot: None,
        }
    }
}

impl PartialEq for AudioTapFrame {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
            && self.timestamp_ns == other.timestamp_ns
            && self.samples == other.samples
    }
}

impl Eq for AudioTapFrame {}

#[derive(Debug)]
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Release);
    }
}

struct Subscription {
    tx: SyncSender<AudioTapFrame>,
    available: Arc<AtomicUsize>,
}

struct RealtimeSubscription {
    id: u64,
    tx: SyncSender<AudioTapFrame>,
}

/// Passive nonblocking PCM observer with one dedicated recording slot plus
/// bounded real-time fan-out listeners. Hardware callbacks never block or
/// allocate when inactive.
pub struct AudioTap {
    active: AtomicBool,
    sender: RwLock<Option<Subscription>>,
    realtime: RwLock<Vec<RealtimeSubscription>>,
    realtime_count: AtomicUsize,
    next_realtime_id: AtomicU64,
    dropped: AtomicU64,
    realtime_dropped: AtomicU64,
}

impl Default for AudioTap {
    fn default() -> Self {
        Self {
            active: AtomicBool::new(false),
            sender: RwLock::new(None),
            realtime: RwLock::new(Vec::new()),
            realtime_count: AtomicUsize::new(0),
            next_realtime_id: AtomicU64::new(1),
            dropped: AtomicU64::new(0),
            realtime_dropped: AtomicU64::new(0),
        }
    }
}

impl AudioTap {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed) || self.realtime_count.load(Ordering::Relaxed) > 0
    }

    pub fn has_recorder(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Dedicated recording subscription. Capacity counts original frames until
    /// dropped, including packets the mixer has received but queued for a future
    /// playback timestamp.
    pub fn subscribe(&self, capacity: usize) -> Receiver<AudioTapFrame> {
        let capacity = capacity.max(1);
        let (tx, rx) = mpsc::sync_channel(capacity);
        *self.sender.write().unwrap() = Some(Subscription {
            tx,
            available: Arc::new(AtomicUsize::new(capacity)),
        });
        self.active.store(true, Ordering::Release);
        rx
    }

    pub fn unsubscribe(&self) {
        self.active.store(false, Ordering::Release);
        *self.sender.write().unwrap() = None;
    }

    /// Subscribe as a bounded real-time fan-out listener without touching or
    /// replacing the recording subscriber.
    pub fn subscribe_realtime(&self, capacity: usize) -> (u64, Receiver<AudioTapFrame>) {
        let capacity = capacity.max(1);
        let (tx, rx) = mpsc::sync_channel(capacity);
        let id = self.next_realtime_id.fetch_add(1, Ordering::Relaxed);
        let mut list = self.realtime.write().unwrap();
        list.push(RealtimeSubscription { id, tx });
        self.realtime_count.store(list.len(), Ordering::Release);
        (id, rx)
    }

    pub fn unsubscribe_realtime(&self, id: u64) {
        let mut list = self.realtime.write().unwrap();
        list.retain(|sub| sub.id != id);
        self.realtime_count.store(list.len(), Ordering::Release);
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn realtime_dropped_frames(&self) -> u64 {
        self.realtime_dropped.load(Ordering::Relaxed)
    }

    pub fn try_push_mic(&self, timestamp_ns: u64, samples: &[i16]) {
        self.try_push(TapSource::Mic16k, timestamp_ns, samples);
    }

    pub fn try_push_playback(&self, timestamp_ns: u64, samples: &[i16]) {
        self.try_push(TapSource::Playback24k, timestamp_ns, samples);
    }

    pub fn try_push_system_loopback(&self, timestamp_ns: u64, samples: &[i16]) {
        self.try_push(TapSource::SystemLoopback16k, timestamp_ns, samples);
    }

    fn try_push(&self, source: TapSource, timestamp_ns: u64, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        if self.active.load(Ordering::Acquire) {
            self.try_push_recorder(source, timestamp_ns, samples);
        }
        if self.realtime_count.load(Ordering::Acquire) > 0 {
            self.try_push_realtime(source, timestamp_ns, samples);
        }
    }

    fn try_push_recorder(&self, source: TapSource, timestamp_ns: u64, samples: &[i16]) {
        let Ok(guard) = self.sender.try_read() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Some(Subscription { tx, available }) = guard.as_ref() else {
            return;
        };
        // Avoid `fetch_update` (deprecated on newer stable) and `try_update` (post-1.89 MSRV).
        let mut current = available.load(Ordering::Relaxed);
        let acquired = loop {
            let Some(next) = current.checked_sub(1) else {
                break false;
            };
            match available.compare_exchange_weak(
                current,
                next,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => break true,
                Err(actual) => current = actual,
            }
        };
        if !acquired {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if tx
            .try_send(AudioTapFrame {
                source,
                timestamp_ns,
                samples: samples.to_vec(),
                _slot: Some(Slot(available.clone())),
            })
            .is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn try_push_realtime(&self, source: TapSource, timestamp_ns: u64, samples: &[i16]) {
        let Ok(guard) = self.realtime.try_read() else {
            self.realtime_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        for sub in guard.iter() {
            if sub
                .tx
                .try_send(AudioTapFrame {
                    source,
                    timestamp_ns,
                    samples: samples.to_vec(),
                    _slot: None,
                })
                .is_err()
            {
                self.realtime_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_original_frames_hold_slots_in_their_own_subscription() {
        let tap = AudioTap::default();
        let old = tap.subscribe(1);
        tap.try_push_mic(0, &[1]);
        let rx = tap.subscribe(1);
        tap.try_push_mic(1, &[2]);
        let frame = rx.try_recv().unwrap();
        let copy = frame.clone();

        drop(old);
        tap.try_push_playback(2, &[3]);
        assert_eq!(tap.dropped_frames(), 1);
        drop(frame);
        tap.try_push_playback(3, &[4]);
        assert_eq!(rx.try_recv().unwrap().timestamp_ns, 3);
        assert_eq!(copy.samples, [2]);
    }

    #[test]
    fn realtime_fanout_does_not_hijack_recording_subscriber() {
        let tap = AudioTap::new();
        let rec_rx = tap.subscribe(4);
        let (rt_id, rt_rx) = tap.subscribe_realtime(2);

        tap.try_push_mic(10, &[42, 43]);
        assert_eq!(rec_rx.try_recv().unwrap().samples, [42, 43]);
        assert_eq!(rt_rx.try_recv().unwrap().samples, [42, 43]);

        // Unsubscribing recording keeps realtime listener active.
        tap.unsubscribe();
        assert!(tap.is_active());
        assert!(!tap.has_recorder());
        tap.try_push_mic(20, &[99]);
        assert_eq!(rt_rx.try_recv().unwrap().samples, [99]);

        tap.unsubscribe_realtime(rt_id);
        assert!(!tap.is_active());
    }
}
