//! Carries physical input from an OS hook callback to the owner without ever
//! blocking the callback.
//!
//! Keys and buttons drive the emergency stop, so they are never shed. Pointer
//! motion and scroll arrive at up to 8 kHz and only feed coarse displacement
//! checks, so a backlog drops those samples instead of failing the stream.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use futures::{StreamExt, stream::BoxStream};
use tokio::sync::mpsc;

use super::{DesktopError, InputEvent, InputKind};

const MAX_QUEUED_SAMPLES: usize = 512;

type Item = Result<InputEvent, DesktopError>;

#[derive(Clone)]
pub(super) struct InputSender {
    tx: mpsc::UnboundedSender<Item>,
    samples: Arc<AtomicUsize>,
}

impl InputSender {
    pub(super) fn send(&self, event: InputEvent) {
        let sample = is_sample(&event);
        if sample {
            if self.samples.load(Ordering::Acquire) >= MAX_QUEUED_SAMPLES {
                return;
            }
            self.samples.fetch_add(1, Ordering::AcqRel);
        }
        if self.tx.send(Ok(event)).is_err() && sample {
            self.samples.fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub(super) fn fail(&self, error: DesktopError) {
        let _ = self.tx.send(Err(error));
    }

    pub(super) fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

fn is_sample(event: &InputEvent) -> bool {
    matches!(event.kind, InputKind::Motion { .. } | InputKind::Scroll { .. })
}

pub(super) type Unread = mpsc::UnboundedReceiver<Item>;

pub(super) fn unread() -> (InputSender, Unread) {
    let (tx, rx) = mpsc::unbounded_channel();
    let samples = Arc::new(AtomicUsize::new(0));
    (InputSender { tx, samples }, rx)
}

pub(super) fn channel() -> (InputSender, BoxStream<'static, Item>) {
    let (sender, rx) = unread();
    let samples = sender.samples.clone();
    let stream = futures::stream::unfold((rx, samples), |(mut rx, samples)| async move {
        let item: Item = rx.recv().await?;
        if item.as_ref().is_ok_and(is_sample) {
            samples.fetch_sub(1, Ordering::AcqRel);
        }
        Some((item, (rx, samples)))
    });
    (sender, stream.boxed())
}

/// Compares wrapping millisecond ticks: did the system receive input well after
/// the newest event that reached our hooks?
#[cfg(any(target_os = "windows", test))]
pub(super) fn hooks_missed_input(last_hook: u32, last_system: u32, tolerance_ms: u32) -> bool {
    let lead = last_system.wrapping_sub(last_hook);
    lead > tolerance_ms && lead < u32::MAX / 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::InputSource;
    use tokio::time::Instant;

    fn event(kind: InputKind) -> InputEvent {
        InputEvent {
            source: InputSource::Physical,
            at: Instant::now(),
            server_time_ms: None,
            kind,
        }
    }

    #[tokio::test]
    async fn motion_flood_sheds_samples_but_keeps_every_key_and_the_stream() {
        let (tx, mut stream) = channel();
        for _ in 0..MAX_QUEUED_SAMPLES * 4 {
            tx.send(event(InputKind::Motion { dx: 1., dy: 0. }));
        }
        for pressed in [true, false] {
            tx.send(event(InputKind::Key {
                key: "Ctrl+Alt+Shift+Backspace".into(),
                pressed,
            }));
        }
        drop(tx);
        let mut keys = 0;
        let mut samples = 0;
        while let Some(item) = stream.next().await {
            match item.expect("a backlog is not a listener failure").kind {
                InputKind::Key { .. } => keys += 1,
                _ => samples += 1,
            }
        }
        assert_eq!((keys, samples), (2, MAX_QUEUED_SAMPLES));
    }

    #[test]
    fn hook_silence_is_measured_across_tick_wraparound() {
        assert!(!hooks_missed_input(1_000, 1_000, 2_000));
        assert!(!hooks_missed_input(1_000, 2_900, 2_000));
        assert!(hooks_missed_input(1_000, 3_100, 2_000));
        // The hook can run before the system tick is updated.
        assert!(!hooks_missed_input(1_016, 1_000, 2_000));
        assert!(hooks_missed_input(u32::MAX - 100, 3_000, 2_000));
    }

    #[tokio::test]
    async fn drained_samples_free_room_for_new_ones() {
        let (tx, mut stream) = channel();
        for _ in 0..3 {
            for _ in 0..MAX_QUEUED_SAMPLES {
                tx.send(event(InputKind::Scroll { delta: 1 }));
            }
            for _ in 0..MAX_QUEUED_SAMPLES {
                assert!(stream.next().await.unwrap().is_ok());
            }
        }
        tx.fail(DesktopError::Backend("hook lost".into()));
        assert!(stream.next().await.unwrap().is_err());
    }
}
