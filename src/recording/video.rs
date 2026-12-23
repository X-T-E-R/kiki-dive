//! One blocking coordinator owns the session. Idle controllers wait for commands
//! without a timer, and dropping the last controller also finishes the movie.

use std::{
    fs,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant, SystemTime},
};

use tokio::sync::{oneshot, watch};

use super::{
    ActiveRecordingSession, RecordingBackend, RecordingError, RecordingErrorCode as Code,
    RecordingStartRequest, RecordingState as State, RecordingStatus, storage::RecordingFile,
};
use crate::{audio::AudioTap, config::RecordingSettings};

type Reply = oneshot::Sender<Result<RecordingStatus, RecordingError>>;

enum Command {
    Start(Reply),
    Stop(Reply),
}

pub(crate) struct ControllerInner {
    commands: mpsc::Sender<Command>,
    status: watch::Receiver<RecordingStatus>,
    worker: Arc<Coordinator>,
}

struct Coordinator {
    settings: Mutex<RecordingSettings>,
    monitor_id: Option<String>,
    tap: Option<Arc<AudioTap>>,
    backend: Arc<dyn RecordingBackend>,
    status: watch::Sender<RecordingStatus>,
}

struct Active {
    session: Box<dyn ActiveRecordingSession>,
    file: RecordingFile,
    started: Instant,
}

fn already_active() -> RecordingError {
    RecordingError::new(Code::AlreadyActive, "Recording already active")
}

impl ControllerInner {
    pub(crate) fn new(
        settings: RecordingSettings,
        monitor_id: Option<String>,
        tap: Option<Arc<AudioTap>>,
        backend: Arc<dyn RecordingBackend>,
    ) -> Self {
        let (status_tx, status) = watch::channel(RecordingStatus {
            output_dir: settings.resolved_dir().map(|p| p.display().to_string()),
            include_hud: settings.include_hud,
            ..Default::default()
        });
        let worker = Arc::new(Coordinator {
            settings: Mutex::new(settings),
            monitor_id,
            tap,
            backend,
            status: status_tx,
        });
        let (commands, rx) = mpsc::channel();
        let coordinator = worker.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("recording".into())
            .spawn(move || coordinator.run(rx))
        {
            worker.fail(&RecordingError::new(Code::Unavailable, e.to_string()));
        }
        Self {
            commands,
            status,
            worker,
        }
    }

    pub(crate) fn status(&self) -> RecordingStatus {
        self.status.borrow().clone()
    }

    pub(crate) fn probe(&self) -> Result<String, RecordingError> {
        let settings = self.worker.settings.lock().unwrap().clone();
        self.worker.backend.probe(&settings)
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<RecordingStatus> {
        self.worker.status.subscribe()
    }

    pub(crate) fn update_settings(&self, settings: RecordingSettings) {
        *self.worker.settings.lock().unwrap() = settings.clone();
        self.worker.status.send_modify(|status| {
            if !status.is_active() {
                status.output_dir = settings.resolved_dir().map(|p| p.display().to_string());
                status.include_hud = settings.include_hud;
            }
        });
    }

    async fn request(
        &self,
        command: fn(Reply) -> Command,
    ) -> Result<RecordingStatus, RecordingError> {
        let (tx, rx) = oneshot::channel();
        let _ = self.commands.send(command(tx));
        rx.await
            .map_err(|_| RecordingError::new(Code::Unavailable, "Recording worker stopped"))?
    }

    pub(crate) async fn start(&self) -> Result<RecordingStatus, RecordingError> {
        if self.status.borrow().is_active() {
            return Err(already_active());
        }
        self.request(Command::Start).await
    }

    pub(crate) async fn stop(&self) -> Result<RecordingStatus, RecordingError> {
        self.request(Command::Stop).await
    }

    pub(crate) async fn shutdown(&self) {
        let _ = self.stop().await;
    }
}

impl Coordinator {
    fn run(&self, rx: mpsc::Receiver<Command>) {
        for command in &rx {
            match command {
                Command::Stop(reply) => {
                    let _ = reply.send(Err(RecordingError::new(
                        Code::NotActive,
                        "No active recording",
                    )));
                }
                Command::Start(reply) => match self.begin() {
                    Ok(active) => {
                        let _ = reply.send(Ok(self.status.borrow().clone()));
                        self.record(active, &rx);
                    }
                    Err(error) => {
                        self.fail(&error);
                        let _ = reply.send(Err(error));
                    }
                },
            }
        }
    }

    fn record(&self, active: Active, rx: &mpsc::Receiver<Command>) {
        let mut tick = Duration::from_secs(1);
        loop {
            match rx.recv_timeout(tick.saturating_sub(active.started.elapsed())) {
                Ok(Command::Start(reply)) => {
                    let _ = reply.send(Err(already_active()));
                }
                Ok(Command::Stop(reply)) => {
                    let _ = reply.send(self.finish(active, None));
                    return;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = self.finish(active, None);
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let limit = self.settings.lock().unwrap().max_disk_mb;
                    let error = active.file.check_limit(limit).err();
                    if error.is_some() || self.status.borrow().error_code.is_some() {
                        let _ = self.finish(active, error);
                        return;
                    }
                    let elapsed = active.started.elapsed().as_secs();
                    tick = Duration::from_secs(elapsed + 1);
                    self.status.send_modify(|s| s.elapsed_secs = Some(elapsed));
                }
            }
        }
    }

    fn begin(&self) -> Result<Active, RecordingError> {
        let settings = self.settings.lock().unwrap().clone();
        let file = RecordingFile::prepare(&settings, SystemTime::now())?;
        let encoder = self.backend.probe(&settings)?;
        let req = RecordingStartRequest {
            settings: settings.clone(),
            monitor_id: self.monitor_id.clone(),
        };
        let session = self
            .backend
            .start(
                req,
                file.temp_path().to_owned(),
                self.tap.clone(),
                self.status.clone(),
            )
            .inspect_err(|_| {
                self.unsubscribe();
                let _ = fs::remove_file(file.temp_path());
            })?;
        self.status.send_modify(|s| {
            if !s.is_active() {
                s.state = State::Recording;
                s.encoder = Some(encoder);
                s.has_audio = false;
                s.error_code = None;
                s.error_detail = None;
            }
            s.elapsed_secs = Some(0);
            s.output_dir = settings.resolved_dir().map(|p| p.display().to_string());
            s.include_hud = settings.include_hud;
        });
        Ok(Active {
            session,
            file,
            started: Instant::now(),
        })
    }

    fn unsubscribe(&self) {
        if let Some(tap) = &self.tap {
            tap.unsubscribe();
        }
    }

    fn fail(&self, error: &RecordingError) {
        self.status.send_modify(|s| {
            s.state = match error.code {
                Code::Unavailable
                | Code::NoFfmpeg
                | Code::CleanUnsupported
                | Code::PermissionDenied => State::Unavailable,
                _ => State::Failed,
            };
            s.elapsed_secs = None;
            s.error_code = Some(error.code);
            s.error_detail = Some(error.detail.clone());
        });
    }

    fn finish(
        &self,
        active: Active,
        reason: Option<RecordingError>,
    ) -> Result<RecordingStatus, RecordingError> {
        let reason = reason.or_else(|| {
            let status = self.status.borrow();
            status.error_code.map(|code| {
                RecordingError::new(code, status.error_detail.clone().unwrap_or_default())
            })
        });
        self.status.send_modify(|s| s.state = State::Stopping);
        self.unsubscribe();
        let outcome = active.session.stop();
        let file = if outcome.is_ok() {
            Some(active.file.finalize().inspect_err(|e| self.fail(e))?)
        } else {
            let _ = fs::remove_file(active.file.temp_path());
            None
        };
        let settings = self.settings.lock().unwrap().clone();
        self.status.send_modify(|s| {
            s.elapsed_secs = None;
            s.output_dir = settings.resolved_dir().map(|p| p.display().to_string());
            s.include_hud = settings.include_hud;
            if let Some(path) = file {
                s.last_file = Some(path.display().to_string());
            }
            if let Ok(outcome) = &outcome {
                s.has_audio = outcome.has_audio;
                s.encoder = Some(outcome.encoder.clone());
            }
            s.state =
                if outcome.is_err() || reason.as_ref().is_some_and(|e| e.code != Code::DiskFull) {
                    State::Failed
                } else {
                    State::Idle
                };
            let error = outcome.as_ref().err().or(reason.as_ref());
            s.error_code = error.map(|e| e.code);
            s.error_detail = error.map(|e| e.detail.clone());
        });
        outcome.map(|_| self.status.borrow().clone())
    }
}
