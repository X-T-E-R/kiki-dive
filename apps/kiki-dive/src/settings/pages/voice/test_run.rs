//! Silent self-tests: starting one, following it, stopping it, and what came
//! of it. None of them is heard.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use kiki_dive_contract::voice_hub::{
    CancelVoiceOperationRequest, GetVoiceOperationRequest, VoiceOperation, VoiceOperationEvent, VoiceOperationPhase,
    VoiceTestReceipt,
};
use kiki_desktop_core::DesktopApp;
use nsh_core::prelude::*;

use super::{Voice, api};
use crate::{
    settings::job::failure,
    theme,
    ui::{Tone, badge, button},
};

/// What a test of recognition listens to, unless a file is given.
pub const SAMPLE: &str = "builtin-zh-en-short";
/// What a test of speaking says, unless a text is given.
pub const SENTENCE: &str = "你好，这是本地语音静音自检短句。";

/// That a test is to stop, asked for before the backend has named it too.
#[derive(Clone, Debug, Default)]
struct Stop(Arc<AtomicBool>);

impl PartialEq for Stop {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TestRun {
    operation: Option<String>,
    phase: VoiceOperationPhase,
    revision: u64,
    elapsed_ms: u64,
    receipt: Option<VoiceTestReceipt>,
    error: Option<SharedString>,
    stop: Stop,
}

impl TestRun {
    fn begun() -> Self {
        Self {
            operation: None,
            phase: VoiceOperationPhase::Queued,
            revision: 0,
            elapsed_ms: 0,
            receipt: None,
            error: None,
            stop: Stop::default(),
        }
    }

    fn running(&self) -> bool {
        !self.phase.is_terminal()
    }

    fn badge(&self) -> (&'static str, Tone) {
        match self.phase {
            VoiceOperationPhase::Queued | VoiceOperationPhase::Running => ("运行中", Tone::Neutral),
            VoiceOperationPhase::Cancelling => ("正在停止", Tone::Neutral),
            VoiceOperationPhase::Succeeded if self.receipt.as_ref().is_none_or(|r| r.ok) => ("通过", Tone::Ok),
            VoiceOperationPhase::Succeeded | VoiceOperationPhase::Failed => ("失败", Tone::Danger),
            VoiceOperationPhase::Cancelled => ("已取消", Tone::Neutral),
        }
    }

    /// What was measured, in one line.
    fn measured(&self) -> String {
        let mut parts = Vec::new();
        if self.phase.is_terminal() && self.elapsed_ms > 0 {
            parts.push(format!("耗时 {} ms", self.elapsed_ms));
        }
        if let Some(r) = &self.receipt {
            let mut add = |part: Option<String>| parts.extend(part);
            add(r.first_pcm_ms.map(|ms| format!("首块 {ms} ms")));
            add(r.source_sample_rate_hz.map(|hz| format!("{hz} Hz")));
            add(r.duration_ms.map(|ms| format!("时长 {:.1} 秒", ms as f64 / 1_000.0)));
            add(r.frames.map(|n| format!("{n} 帧")));
            add(r.chunk_count.map(|n| format!("{n} 块")));
            add(r.peak.map(|peak| format!("峰值 {:.0}%", peak.abs() * 100.0)));
            add(r.actual_backend.clone());
            add(r.device.clone());
        }
        parts.join(" · ")
    }

    fn failure(&self) -> Option<SharedString> {
        self.error.clone().or_else(|| {
            let error = self.receipt.as_ref()?.error.as_ref()?;
            Some(api::worded(error).into())
        })
    }

    fn take(&mut self, operation: VoiceOperation) {
        let newer = self.operation.is_none() || operation.revision >= self.revision;
        self.operation = Some(operation.operation_id);
        if !newer || (self.phase.is_terminal() && !operation.phase.is_terminal()) {
            return;
        }
        self.phase = operation.phase;
        self.revision = operation.revision;
        self.elapsed_ms = operation.elapsed_ms;
        self.receipt = operation.test_receipt.or_else(|| self.receipt.take());
        self.error = operation.error.as_ref().map(|e| api::worded(e).into());
    }

    fn take_event(&mut self, event: &VoiceOperationEvent) {
        if event.revision < self.revision || self.phase.is_terminal() {
            return;
        }
        self.phase = event.phase;
        self.revision = event.revision;
        self.elapsed_ms = event.elapsed_ms;
        self.error = event.error.as_ref().map(|e| api::worded(e).into());
    }

    fn fail(&mut self, message: String) {
        self.phase = VoiceOperationPhase::Failed;
        self.error = Some(message.into());
    }
}

fn update(voice: Voice, key: &SharedString, change: impl FnOnce(&mut TestRun)) {
    voice.tests.update(|tests| {
        if let Some(run) = tests.get_mut(key) {
            change(run);
        }
    });
}

/// Listens to how the tests go.
pub fn follow(voice: Voice) {
    effect(move || {
        let Some(event) = voice.store.voice_operation.get() else {
            return;
        };
        untracked(move || {
            let key = voice.tests.with(|tests| {
                tests
                    .iter()
                    .find(|(_, run)| run.operation.as_ref() == Some(&event.operation_id))
                    .map(|(key, _)| key.clone())
            });
            let Some(key) = key else {
                return;
            };
            let ended = event.phase.is_terminal();
            update(voice, &key, |run| run.take_event(&event));
            if ended {
                read(voice, key, event.operation_id);
            }
        });
    });
}

/// Reads what an event does not carry: the test's receipt.
fn read(voice: Voice, key: SharedString, operation_id: String) {
    let read = voice
        .store
        .call(move |app| api::get_voice_operation(app, GetVoiceOperationRequest { operation_id }));
    voice.spawn(async move {
        if let Ok(operation) = read.await {
            update(voice, &key, |run| {
                if run.operation.as_ref() == Some(&operation.operation_id) {
                    run.take(operation);
                }
            });
        }
    });
}

/// Starts the test `command` begins, under `key`. One at a time per key.
pub fn start<C, F>(voice: Voice, key: SharedString, command: C)
where
    C: FnOnce(DesktopApp) -> F + Send + 'static,
    F: Future<Output = Result<VoiceOperation, String>> + Send + 'static,
{
    let running = voice
        .tests
        .with_untracked(|t| t.get(&key).is_some_and(TestRun::running));
    if running {
        return;
    }
    let run = TestRun::begun();
    let stop = run.stop.0.clone();
    voice.tests.update(|t| {
        t.insert(key.clone(), run);
    });
    // Stopping is seen to with the command itself: the page may be gone by then.
    let done = voice.store.call_saved(move |app| async move {
        let operation = command(app.clone()).await?;
        if stop.load(Ordering::SeqCst) && !operation.phase.is_terminal() {
            let operation_id = operation.operation_id;
            return api::cancel_voice_operation(app, CancelVoiceOperationRequest { operation_id }).await;
        }
        Ok(operation)
    });
    voice.spawn(async move {
        match done.await {
            Ok(operation) => {
                let id = operation.operation_id.clone();
                update(voice, &key, |run| run.take(operation));
                // It may have ended before its events could be told from others'.
                read(voice, key, id);
            }
            Err(message) => update(voice, &key, |run| run.fail(message)),
        }
    });
}

pub fn stop(voice: Voice, key: &SharedString) {
    let Some(run) = voice.tests.with_untracked(|t| t.get(key).cloned()) else {
        return;
    };
    if !run.running() || run.stop.0.swap(true, Ordering::SeqCst) {
        return;
    }
    update(voice, key, |run| run.phase = VoiceOperationPhase::Cancelling);
    let Some(operation_id) = run.operation else {
        return;
    };
    let stopped = voice
        .store
        .call(move |app| api::cancel_voice_operation(app, CancelVoiceOperationRequest { operation_id }));
    let key = key.clone();
    voice.spawn(async move {
        match stopped.await {
            Ok(operation) => update(voice, &key, |run| run.take(operation)),
            Err(message) => update(voice, &key, |run| run.fail(message)),
        }
    });
}

pub fn stop_all(voice: Voice) {
    let keys: Vec<SharedString> = voice.tests.with_untracked(|t| t.keys().cloned().collect());
    for key in keys {
        stop(voice, &key);
    }
}

/// Starts the test of `key`, and stops it while it runs.
pub fn test_button(
    voice: Voice,
    key: impl Fn() -> SharedString + Clone + 'static,
    disabled: impl IntoReactive<bool>,
    begin: impl Fn() + 'static,
) -> impl IntoElement {
    let running = {
        let key = key.clone();
        computed(move || {
            let key = key();
            voice.tests.with(|t| t.get(&key).is_some_and(TestRun::running))
        })
    };
    let disabled = disabled.into_reactive();
    button()
        .label(move || if running.get() { "停止自检" } else { "静音自检" })
        .small(true)
        .disabled(move || !running.get() && disabled.get())
        .on_press(move || {
            if running.get_untracked() {
                stop(voice, &untracked(&key));
            } else {
                begin();
            }
        })
}

/// How the last test of `key` went, once there was one.
pub fn result(voice: Voice, key: impl Fn() -> SharedString + 'static) -> impl IntoElement {
    let run = computed(move || {
        let key = key();
        voice.tests.with(|t| t.get(&key).cloned())
    });
    let line = move |words: String, ink: AdaptiveColor| {
        text(words)
            .selectable(true)
            .text_size(px(12.0))
            .line_height(px(17.0))
            .text_color(ink)
    };
    when(
        move || run.with(Option::is_some),
        move || {
            view()
                .gap(px(6.0))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            badge()
                                .label(move || {
                                    let label = run.with(|r| r.as_ref().map(|r| r.badge().0));
                                    SharedString::from(label.unwrap_or_default())
                                })
                                .tone(move || run.with(|r| r.as_ref().map(|r| r.badge().1)).unwrap_or_default()),
                        )
                        .child(
                            text(move || run.with(|r| r.as_ref().map(TestRun::measured)).unwrap_or_default())
                                .flex_shrink_1()
                                .min_w(px(0.0))
                                .text_size(px(12.0))
                                .line_height(px(17.0))
                                .text_color(theme::INK_SECONDARY),
                        ),
                )
                .child(dynamic(move || {
                    let heard = run.with(|r| r.as_ref()?.receipt.as_ref()?.transcript.clone());
                    heard.map(|heard| line(format!("转写结果：{heard}"), theme::INK))
                }))
                .child(failure(move || {
                    run.with(|r| r.as_ref().and_then(TestRun::failure))
                }))
        },
    )
}

#[cfg(test)]
mod tests {
    use kiki_dive_contract::voice_hub::{VoiceOperationKind, VoiceSlot};

    use super::*;

    fn operation(phase: VoiceOperationPhase, revision: u64) -> VoiceOperation {
        VoiceOperation {
            operation_id: "op".to_owned(),
            kind: VoiceOperationKind::Test,
            phase,
            revision,
            elapsed_ms: 12,
            stage: None,
            test_receipt: None,
            receipt: None,
            error: None,
        }
    }

    #[test]
    fn a_late_answer_does_not_bring_an_ended_test_back() {
        let mut run = TestRun::begun();
        run.take(operation(VoiceOperationPhase::Succeeded, 3));
        run.take(operation(VoiceOperationPhase::Running, 3));
        assert_eq!(run.badge().0, "通过");
        run.take_event(&VoiceOperationEvent {
            operation_id: "op".to_owned(),
            revision: 4,
            phase: VoiceOperationPhase::Running,
            elapsed_ms: 1,
            stage: None,
            error: None,
        });
        assert!(!run.running());
    }

    #[test]
    fn a_receipt_that_is_not_ok_is_a_failure() {
        let mut run = TestRun::begun();
        let mut ended = operation(VoiceOperationPhase::Succeeded, 1);
        ended.test_receipt = Some(VoiceTestReceipt {
            slot: VoiceSlot::Tts,
            provider_kind: "script".to_owned(),
            ok: false,
            stage: "decode".to_owned(),
            elapsed_ms: 12,
            transcript: None,
            expected_keywords: None,
            first_pcm_ms: Some(8),
            source_sample_rate_hz: Some(24_000),
            normalized_sample_rate_hz: None,
            frames: None,
            duration_ms: None,
            peak: None,
            chunk_count: None,
            audio_observed: false,
            actual_backend: None,
            device: None,
            error: None,
        });
        run.take(ended);
        assert_eq!(run.badge().0, "失败");
        assert_eq!(run.measured(), "耗时 12 ms · 首块 8 ms · 24000 Hz");
    }
}
