//! Deterministic mock synthesizer for falsifying delivery & timing tests.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use futures::stream;
use tokio::sync::Notify;

use super::TtsSynthesisRequest;
use crate::models::{Ctx, ModelError, Output, Pcm};

/// Scripted behavior for one synthesis invocation.
#[derive(Clone)]
pub enum MockSynthBehavior {
    /// Never becomes ready until the cancellation token fires (0 ms admission proof).
    PendingForever,
    /// Immediately yields the given PCM chunks.
    Immediate(Vec<Pcm>),
    /// Waits on `gate` before yielding the given PCM chunks.
    Gated { gate: Arc<Notify>, chunks: Vec<Pcm> },
    /// Waits on per-chunk barriers before yielding each chunk.
    StepGated(Vec<(Arc<Notify>, Pcm)>),
    /// Yields pure silence samples and closes (EOF with zero audible energy).
    SilentEof(usize),
    /// Fails immediately with a protocol/transport error.
    Fail(String),
}

/// Deterministic [`super::Synthesize`] implementation for tests.
pub struct MockSynthesizer {
    queue: Mutex<VecDeque<MockSynthBehavior>>,
    by_text: Mutex<BTreeMap<String, MockSynthBehavior>>,
    default_behavior: Mutex<MockSynthBehavior>,
    open_count: AtomicUsize,
    opened_texts: Mutex<Vec<String>>,
}

impl Default for MockSynthesizer {
    fn default() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            by_text: Mutex::new(BTreeMap::new()),
            default_behavior: Mutex::new(MockSynthBehavior::Immediate(vec![vec![1_000i16; 960]])),
            open_count: AtomicUsize::new(0),
            opened_texts: Mutex::new(Vec::new()),
        }
    }
}

impl MockSynthesizer {
    pub fn new(default_behavior: MockSynthBehavior) -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            by_text: Mutex::new(BTreeMap::new()),
            default_behavior: Mutex::new(default_behavior),
            open_count: AtomicUsize::new(0),
            opened_texts: Mutex::new(Vec::new()),
        })
    }

    pub fn push(&self, behavior: MockSynthBehavior) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(behavior);
    }

    /// Bind a deterministic behavior to an exact input text (immune to task scheduling order).
    pub fn insert_for_text(&self, text: impl Into<String>, behavior: MockSynthBehavior) {
        self.by_text
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(text.into(), behavior);
    }

    pub fn set_default(&self, behavior: MockSynthBehavior) {
        *self
            .default_behavior
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = behavior;
    }

    pub fn open_count(&self) -> usize {
        self.open_count.load(Ordering::Acquire)
    }

    pub fn opened_texts(&self) -> Vec<String> {
        self.opened_texts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl super::Synthesize for MockSynthesizer {
    fn open(&self, ctx: Ctx, safe_text: String, _profile: TtsSynthesisRequest) -> Output<Pcm> {
        self.open_count.fetch_add(1, Ordering::AcqRel);
        self.opened_texts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(safe_text.clone());

        let behavior = self
            .by_text
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&safe_text)
            .cloned()
            .or_else(|| {
                self.queue
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pop_front()
            })
            .unwrap_or_else(|| {
                self.default_behavior
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            });

        let cancel = ctx.cancellation_token;
        match behavior {
            MockSynthBehavior::PendingForever => Box::pin(stream::once(async move {
                cancel.cancelled().await;
                Err(ModelError::Cancelled)
            })),
            MockSynthBehavior::Immediate(chunks) => {
                Box::pin(stream::iter(chunks.into_iter().map(Ok)))
            }
            MockSynthBehavior::Gated { gate, chunks } => {
                let (tx, rx) = tokio::sync::mpsc::channel(chunks.len().max(1));
                tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            let _ = tx.send(Err(ModelError::Cancelled)).await;
                        }
                        _ = gate.notified() => {
                            for chunk in chunks {
                                if cancel.is_cancelled() {
                                    let _ = tx.send(Err(ModelError::Cancelled)).await;
                                    return;
                                }
                                if tx.send(Ok(chunk)).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
                Box::pin(stream::unfold(rx, |mut rx| async move {
                    rx.recv().await.map(|item| (item, rx))
                }))
            }
            MockSynthBehavior::StepGated(steps) => {
                let (tx, rx) = tokio::sync::mpsc::channel(2);
                tokio::spawn(async move {
                    for (gate, chunk) in steps {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                let _ = tx.send(Err(ModelError::Cancelled)).await;
                                return;
                            }
                            _ = gate.notified() => {
                                if tx.send(Ok(chunk)).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
                Box::pin(stream::unfold(rx, |mut rx| async move {
                    rx.recv().await.map(|item| (item, rx))
                }))
            }
            MockSynthBehavior::SilentEof(samples) => {
                Box::pin(stream::once(async move { Ok(vec![0i16; samples]) }))
            }
            MockSynthBehavior::Fail(reason) => {
                Box::pin(stream::once(async move { Err(ModelError::Transport(reason)) }))
            }
        }
    }
}
