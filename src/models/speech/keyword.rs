//! Raw capture pass-through buffer while the recognizer waits for a response.
//! Acoustic clap-triggered emergency stops are removed: only explicit E-stop
//! hotkeys stop execution.
use super::{Input, Output, Pcm, SpeechEvent};
use futures::{StreamExt, stream};
use tokio::sync::mpsc;

/// Keep reading raw capture while the recognizer waits for a response.
/// A recognizer that falls too far behind loses the backlog, not the microphone: `gap` goes out
/// in its place, because a full queue must never splice unrelated speech into a command.
pub(super) fn monitor(
    mut pcm: Input<Pcm>,
    gap: Pcm,
    open: impl FnOnce(Input<Pcm>) -> Output<SpeechEvent>,
) -> Output<SpeechEvent> {
    let (audio, mut frames) = mpsc::channel(1);
    let events = open(stream::poll_fn(move |cx| frames.poll_recv(cx)).boxed());
    tokio::spawn(async move {
        let mut pending = Vec::new();
        let mut lost = false;
        loop {
            tokio::select! {
                biased;
                _ = audio.closed() => return,
                Ok(permit) = audio.reserve(), if lost || !pending.is_empty() => {
                    permit.send(if std::mem::take(&mut lost) {
                        gap.clone()
                    } else {
                        std::mem::take(&mut pending)
                    });
                }
                next = pcm.next() => {
                    let Some(frame) = next else {
                        if lost { let _ = audio.send(gap).await; }
                        if !pending.is_empty() { let _ = audio.send(pending).await; }
                        return;
                    };
                    // Coalesce bursts by sample count. Packet sizes vary by device.
                    if !pending.is_empty()
                        && pending.len() + frame.len() > super::openai::MAX_SAMPLES
                    {
                        tracing::warn!(
                            "Speech recognition fell {}s behind the microphone, dropping that audio",
                            pending.len() / super::openai::RATE
                        );
                        pending.clear();
                        lost = true;
                    }
                    if pending.is_empty() {
                        pending = frame;
                    } else {
                        pending.extend(frame);
                    }
                    tokio::task::consume_budget().await;
                }
            }
        }
    });
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn three_loud_claps_do_not_trigger_emergency_stop() {
        // Synthesize 3 loud clap bursts separated by quiet intervals (formerly triggered EmergencyStop).
        let mut pcm = Vec::new();
        for _ in 0..3 {
            pcm.extend(std::iter::repeat_n(12_000i16, 160 * 3));
            pcm.extend(std::iter::repeat_n(0i16, 160 * 15));
        }
        let input: Input<Pcm> = stream::iter(vec![pcm]).boxed();
        let mut out = monitor(input, Vec::new(), |mut rx| {
            stream::once(async move {
                while let Some(_frame) = rx.next().await {}
                Ok(SpeechEvent::Final("done".into()))
            })
            .boxed()
        });
        let mut saw_estop = false;
        let mut saw_final = false;
        while let Some(ev) = out.next().await {
            match ev.unwrap() {
                SpeechEvent::EmergencyStop => saw_estop = true,
                SpeechEvent::Final(t) if t == "done" => saw_final = true,
                _ => {}
            }
        }
        assert!(!saw_estop, "claps must never trigger EmergencyStop");
        assert!(saw_final);
    }

    #[tokio::test]
    async fn a_recognizer_that_falls_behind_loses_the_backlog_but_keeps_the_microphone() {
        const SECOND: usize = super::super::openai::RATE;
        let (mic, input) = futures::channel::mpsc::unbounded::<Pcm>();
        let (resume, wait) = tokio::sync::oneshot::channel::<()>();
        let mut out = monitor(input.boxed(), Vec::new(), |rx| {
            let frames = stream::once(async move {
                let _ = wait.await;
                rx.map(|frame| Ok(SpeechEvent::Audio(frame)))
            });
            frames.flatten().boxed()
        });
        mic.unbounded_send(vec![1; SECOND]).unwrap();
        tokio::task::yield_now().await;
        for _ in 0..40 {
            mic.unbounded_send(vec![2; SECOND]).unwrap();
        }
        while !mic.is_empty() {
            tokio::task::yield_now().await;
        }
        mic.unbounded_send(vec![3; SECOND]).unwrap();
        drop(mic);
        resume.send(()).unwrap();

        let mut frames = Vec::new();
        while let Some(event) = out.next().await {
            let SpeechEvent::Audio(frame) = event.expect("the stream must survive") else {
                panic!("unexpected event");
            };
            frames.push(frame);
        }
        assert_eq!(frames[0], vec![1; SECOND]);
        assert!(frames[1].is_empty(), "lost audio must be marked");
        let rest = frames[2..].concat();
        assert!(rest.len() < 30 * SECOND);
        assert_eq!(rest.last(), Some(&3), "newest audio must arrive");
    }
}
