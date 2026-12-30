//! The UI's view of the backend: signals that follow its events, and the one
//! way pages change settings.

use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
    sync::Arc,
};

use kiki_dive_contract::{
    RuntimeEvent, UserMessageWindow,
    voice_hub::{DownloadJob, VoiceOperationEvent, VoiceState},
};
use kiki_dive_runtime::config::{AppConfig, InvalidField};
use kiki_desktop_core::{
    DesktopApp, DesktopEvent, Received, SettingsTarget,
    assistant_power::AssistantSnapshot,
    capsule::{CapsuleStateEvent, layout::CapsuleState},
    commands::{
        self, ConfigChangeReceipt, ControlHealth, DaemonHealthDto, DaemonLifecycleDto,
        DesktopConfigSnapshot, PendingConfirmation, ProviderSummary, SettingApplicability, SettingsEngine,
        TurnProgress,
    },
    mic_test::MicLevelEvent,
    session_trace::SessionsChangedEvent,
    skydive_oauth::SkydiveAuthEvent,
};
use nsh_core::prelude::*;
use tokio::sync::{mpsc, watch};

use crate::nav::Nav;

const CONFIG_LOCKED: &str = "本机配置文件读取异常，为防止覆盖原件已锁定写入。请先在顶部点击「保留原件备份并重置配置」。";

type EditFn = Box<dyn Fn(&mut AppConfig) -> Result<(), String> + Send + Sync>;

/// One change to the saved settings, waiting its turn.
struct Edit {
    /// The setting's row, where its error shows.
    field: SharedString,
    apply: EditFn,
}

/// One `user.message` window frame received from the resident delivery service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageFrame {
    pub session_id: String,
    pub window: UserMessageWindow,
    /// `true` for initial subscribe / lag-recovery snapshots that restore
    /// historical state without re-triggering live floating bubbles.
    pub snapshot: bool,
}

/// Something that went wrong, for the banner over the page.
#[derive(Clone, Debug, PartialEq)]
pub enum Problem {
    /// What the user asked for did not happen.
    Failed(SharedString),
    /// The settings are saved, but the running service did not take all of them.
    NotApplied(Vec<String>),
    /// The settings are saved while the local service is offline; will apply on next start.
    Deferred(SharedString),
}

/// The state every window shares. `Copy`: closures capture it as they do a signal.
#[derive(Clone, Copy)]
pub struct Store {
    /// What asks for something may be gone before the answer is there.
    owner: Owner,
    app: Stored<DesktopApp>,
    edits: Stored<mpsc::UnboundedSender<Edit>>,
    /// How many edits are shown but not yet saved.
    unsaved: Stored<watch::Sender<usize>>,
    pub snapshot: Signal<Arc<DesktopConfigSnapshot>>,
    /// Whether things keep still: the system asks for less motion, or the user
    /// does here.
    pub still: Memo<bool>,
    /// Why a setting was not saved, by its row's id. A row reads its own with
    /// [`Self::error_of`].
    pub field_errors: Signal<HashMap<SharedString, SharedString>>,
    /// The rows there are, each as often as it is there.
    rows: Stored<HashMap<SharedString, usize>>,
    pub problem: Signal<Option<Problem>>,
    /// Why the settings could not be written, while some wait to be.
    pub unwritten: Signal<Option<SharedString>>,
    /// Which saved settings an engine changes or never reads.
    pub applicability: Signal<Vec<SettingApplicability>>,
    pub assistant: Signal<AssistantSnapshot>,
    pub lifecycle: Signal<DaemonLifecycleDto>,
    pub health: Signal<Option<DaemonHealthDto>>,
    /// Whether the shortcuts, listening and the on-screen hints work. `None`
    /// while no service is connected.
    pub control_health: Signal<Option<ControlHealth>>,
    /// The action that waits for the user's permission.
    pub confirmation: Signal<Option<PendingConfirmation>>,
    /// The latest turn of the conversation.
    pub turn: Signal<Option<TurnProgress>>,
    /// The assistant's messages, with the session they are of and whether the
    /// frame is a subscription recovery snapshot.
    pub messages: Signal<Option<MessageFrame>>,
    /// Whether the resident daemon's delivery `AudioDuplexGate` holds an active
    /// TTS playback lease (embedded, external, SkyDive, and independent CLI).
    pub daemon_speaking: Signal<bool>,
    /// What the assistant did last.
    pub operation: Signal<Option<RuntimeEvent>>,
    /// The model services.
    pub providers: Signal<Vec<ProviderSummary>>,
    pub capsule: Signal<CapsuleStateEvent>,
    /// The plugins whose overlays the assistant's screenshots show.
    pub overlays_in_screenshots: Signal<HashSet<String>>,
    pub mic_level: Signal<Option<MicLevelEvent>>,
    pub skydive_auth: Signal<Option<SkydiveAuthEvent>>,
    pub voice_runtime: Signal<Option<VoiceState>>,
    pub voice_operation: Signal<Option<VoiceOperationEvent>>,
    pub voice_download: Signal<Option<DownloadJob>>,
    /// Counts the changes of the installed voice models: read it to follow them.
    pub voice_inventory: Signal<u64>,
    /// Counts the conversations started over: read it to follow them.
    pub conversation: Signal<u64>,
    /// The session records that changed last, `None` for any of them: read it to
    /// follow them, while a `watch_sessions` is held.
    pub sessions: Signal<Option<SessionsChangedEvent>>,
    pub nav: Nav,
}

impl Store {
    /// The store over `app`, following its events while the current owner lives.
    pub fn new(app: DesktopApp) -> Self {
        let events = app.subscribe();
        let (edits, waiting) = mpsc::unbounded_channel();
        let snapshot = signal_with(Arc::new(read_snapshot(&app)), SignalEquals::Never);
        let store = Self {
            owner: Owner::current(),
            snapshot,
            still: computed(move || reduce_motion() || snapshot.with(|s| s.config.ui.feedback.reduced_motion)),
            assistant: signal_with(commands::get_assistant_state(&app), SignalEquals::Never),
            lifecycle: signal(read_lifecycle(&app)),
            control_health: signal_with(commands::control_health(&app), SignalEquals::Never),
            confirmation: signal(commands::pending_confirmation(&app)),
            turn: signal(commands::current_turn(&app)),
            messages: signal_with(None, SignalEquals::Never),
            daemon_speaking: signal(app.assistant_power.daemon_speaking()),
            operation: signal_with(None, SignalEquals::Never),
            providers: signal(Vec::new()),
            capsule: signal(kiki_desktop_core::capsule::current_state(&app)),
            overlays_in_screenshots: signal(HashSet::new()),
            app: stored(app),
            edits: stored(edits),
            unsaved: stored(watch::Sender::new(0)),
            field_errors: signal(HashMap::new()),
            rows: stored(HashMap::new()),
            problem: signal(None),
            unwritten: signal(None),
            applicability: signal(Vec::new()),
            health: signal(None),
            mic_level: signal_with(None, SignalEquals::Never),
            skydive_auth: signal_with(None, SignalEquals::Never),
            voice_runtime: signal_with(None, SignalEquals::Never),
            voice_operation: signal_with(None, SignalEquals::Never),
            voice_download: signal_with(None, SignalEquals::Never),
            voice_inventory: signal(0),
            conversation: signal(0),
            sessions: signal_with(None, SignalEquals::Never),
            nav: Nav::new(),
        };
        spawn(store.follow(events));
        spawn(store.save_edits(waiting));
        store.read_providers();
        store.read_applicability();
        store
    }

    /// The backend.
    pub fn app(&self) -> DesktopApp {
        self.app.with(|app| app.clone())
    }

    /// What `read` finds in the settings, following every change of it.
    pub fn setting<T: PartialEq + Clone + 'static>(
        &self,
        read: impl Fn(&AppConfig) -> T + 'static,
    ) -> Memo<T> {
        let snapshot = self.snapshot;
        computed(move || snapshot.with(|s| read(&s.config)))
    }

    /// What becomes of the setting `key`, a dotted key of the file, when `engine`
    /// runs. `None` when it applies as it is saved.
    pub fn applicability_of(
        &self,
        key: &'static str,
        engine: SettingsEngine,
    ) -> Memo<Option<SettingApplicability>> {
        let all = self.applicability;
        computed(move || {
            all.with(|all| {
                all.iter()
                    .find(|a| a.field == key && a.engine == engine)
                    .cloned()
            })
        })
    }

    /// Whether settings can be saved: not while the file on disk is unreadable.
    pub fn locked(&self) -> bool {
        self.snapshot
            .with(|s| s.config_read_error.is_some() && !s.can_overwrite_config)
    }

    /// Changes the settings: shown at once, then saved and applied, in the order
    /// asked. `field` is the row it is about, where an error shows. `edit` sets
    /// only the fields it is about; it runs more than once.
    pub fn change(
        &self,
        field: impl Into<SharedString>,
        edit: impl Fn(&mut AppConfig) -> Result<(), String> + Send + Sync + 'static,
    ) {
        let field = field.into();
        if self.snapshot.with_untracked(|s| s.config_read_error.is_some() && !s.can_overwrite_config) {
            self.fail(CONFIG_LOCKED);
            return;
        }
        let mut shown = self.snapshot.with_untracked(|s| (**s).clone());
        if let Err(message) = edit(&mut shown.config) {
            self.field_failed(&field, message);
            return;
        }
        self.field_errors.update(|e| {
            e.remove(&field);
        });
        self.snapshot.set(Arc::new(shown));
        self.unsaved.with(|n| n.send_modify(|n| *n += 1));
        let edit = Edit {
            field,
            apply: Box::new(edit),
        };
        if self.edits.with(|e| e.send(edit).is_err()) {
            self.fail("设置暂时无法保存，请重新打开 Kiki Dive。");
        }
    }

    /// [`Self::change`] with an edit that cannot fail.
    pub fn set(
        &self,
        field: impl Into<SharedString>,
        edit: impl Fn(&mut AppConfig) + Send + Sync + 'static,
    ) {
        self.change(field, move |config| {
            edit(config);
            Ok(())
        });
    }

    /// Runs `command` on the backend's runtime. Await it in a `spawn`, or in
    /// [`Self::task`] when its outcome matters after the page is left.
    pub fn call<C, F, T>(
        &self,
        command: C,
    ) -> impl Future<Output = Result<T, String>> + use<C, F, T>
    where
        C: FnOnce(DesktopApp) -> F + Send + 'static,
        F: Future<Output = Result<T, String>> + Send + 'static,
        T: Send + 'static,
    {
        let app = self.app();
        let task = app.clone().spawn(async move { command(app).await });
        async move {
            task.await
                .unwrap_or_else(|err| Err(format!("操作异常中止：{err}")))
        }
    }

    /// [`Self::call`] once the changes made so far are saved and applied: for what
    /// tries the settings or puts them back.
    pub fn call_saved<C, F, T>(
        &self,
        command: C,
    ) -> impl Future<Output = Result<T, String>> + use<C, F, T>
    where
        C: FnOnce(DesktopApp) -> F + Send + 'static,
        F: Future<Output = Result<T, String>> + Send + 'static,
        T: Send + 'static,
    {
        let mut unsaved = self.unsaved.with(|n| n.subscribe());
        self.call(move |app| async move {
            // It fails once the store is gone, with nothing left to wait for.
            let _ = unsaved.wait_for(|n| *n == 0).await;
            command(app).await
        })
    }

    /// Runs `command` and shows its error over the page. For buttons whose
    /// effect arrives as an event.
    pub fn run<F, T>(&self, command: impl FnOnce(DesktopApp) -> F + Send + 'static)
    where
        F: Future<Output = Result<T, String>> + Send + 'static,
        T: Send + 'static,
    {
        self.tell_failure(self.call(command));
    }

    /// [`Self::run`] by way of [`Self::call_saved`].
    pub fn run_saved<F, T>(&self, command: impl FnOnce(DesktopApp) -> F + Send + 'static)
    where
        F: Future<Output = Result<T, String>> + Send + 'static,
        T: Send + 'static,
    {
        self.tell_failure(self.call_saved(command));
    }

    /// Does `work` for as long as the store lives: what asks for it may be gone
    /// before it is done.
    pub fn task(&self, work: impl Future<Output = ()> + 'static) {
        self.owner.run(|| {
            spawn(work);
        });
    }

    /// Waits for `call`, which does what the user asked for, and has `tell` show how
    /// it went on `page`. With the page gone only a failure is told, over the window:
    /// `undone` says what did not happen.
    pub fn finish<T, E>(
        &self,
        page: Owner,
        undone: &'static str,
        call: impl Future<Output = Result<T, E>> + 'static,
        tell: impl FnOnce(Result<T, E>) + 'static,
    ) where
        T: 'static,
        E: Display + 'static,
    {
        let store = *self;
        self.task(async move {
            let done = call.await;
            batch(|| match done {
                done if page.is_live() => tell(done),
                Ok(_) => {}
                Err(why) => store.fail(format!("{undone}：{why}")),
            });
        });
    }

    fn tell_failure<T: 'static>(&self, call: impl Future<Output = Result<T, String>> + 'static) {
        let store = *self;
        self.task(async move {
            if let Err(message) = call.await {
                store.fail(message);
            }
        });
    }

    /// Shows `message` over the page until dismissed.
    pub fn fail(&self, message: impl Into<SharedString>) {
        self.problem.set(Some(Problem::Failed(message.into())));
    }

    /// Reads the settings and what depends on them (keys, sign-in) again.
    pub fn refresh(&self) {
        let store = *self;
        let read = self.call(|app| async move { commands::get_config_snapshot(&app).await });
        self.task(async move {
            match read.await {
                Ok(snapshot) => store.take_snapshot(Arc::new(snapshot)),
                Err(message) => store.fail(message),
            }
        });
    }

    fn read_providers(&self) {
        let store = *self;
        let read = self.call(|app| async move { commands::list_providers(&app) });
        self.task(async move {
            // Why the file cannot be read is over every page already.
            if let Ok(providers) = read.await {
                store.providers.set(providers);
            }
        });
    }

    fn read_applicability(&self) {
        let store = *self;
        let read = self.call(|app| async move { commands::get_settings_applicability(&app) });
        self.task(async move {
            if let Ok(applicability) = read.await {
                store.applicability.set(applicability);
            }
        });
    }

    /// Why the row `field` was not saved. While the current owner lives, the
    /// error shows there and not over the page.
    pub fn error_of(&self, field: impl Into<SharedString>) -> Memo<Option<SharedString>> {
        let field = field.into();
        let (rows, errors) = (self.rows, self.field_errors);
        if !field.is_empty() {
            rows.with(|r| *r.entry(field.clone()).or_default() += 1);
            let field = field.clone();
            cleanup(move || {
                rows.with(|r| {
                    if let Some(there) = r.get_mut(&field) {
                        *there -= 1;
                        if *there == 0 {
                            r.remove(&field);
                        }
                    }
                });
            });
        }
        computed(move || errors.with(|e| e.get(&field).cloned()))
    }

    fn field_failed(&self, field: &SharedString, message: String) {
        // The user may have left the page since.
        if !self.rows.with(|r| r.contains_key(field)) {
            self.fail(format!("设置未保存：{message}"));
        }
        self.mark_field(field, message.into());
    }

    fn mark_field(&self, field: &SharedString, message: SharedString) {
        if !field.is_empty() {
            self.field_errors.update(|e| {
                e.insert(field.clone(), message);
            });
        }
    }

    /// The saved settings, unless newer edits are on their way there.
    fn take_snapshot(&self, snapshot: Arc<DesktopConfigSnapshot>) {
        if snapshot.unsaved.is_empty() {
            self.unwritten.set(None);
        } else if self.unwritten.with_untracked(Option::is_none) {
            // By a command: why is on what called it.
            self.unwritten
                .set(Some("配置文件现在写不进去。".into()));
        }
        if self.unsaved.with(|n| *n.borrow() == 0) {
            self.snapshot.set(snapshot);
            self.read_applicability();
            // Who uses which service, and which have a key, may be different now.
            self.read_providers();
        }
    }

    /// Writes what could not be written before, and has everything running read
    /// the settings again.
    pub fn retry(&self) {
        let store = *self;
        self.problem.set(None);
        let call = self.call(|app| async move { commands::retry_unsaved_changes(&app).await });
        self.task(async move {
            match call.await {
                Ok(receipt) => {
                    store.field_errors.update(HashMap::clear);
                    store.take_receipt(receipt);
                }
                Err(message) if store.unwritten.with_untracked(Option::is_some) => {
                    store.unwritten.set(Some(message.into()));
                }
                Err(message) => store.fail(message),
            }
        });
    }

    /// Gives up what could not be written.
    pub fn give_up_unwritten(&self) {
        self.field_errors.update(HashMap::clear);
        // Tells the settings as they are on disk.
        self.run(|app| async move {
            commands::discard_unsaved_changes(&app);
            Ok(())
        });
    }

    /// Has the entries of the file at `keys`, which are not valid, say what is
    /// used instead of them: the defaults.
    pub fn replace_invalid(&self, keys: Vec<String>) {
        let store = *self;
        let call = self.call(move |app| async move {
            let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
            commands::change_config_fields(&app, &keys, |_| Ok(())).await
        });
        self.task(async move {
            match call.await {
                Ok(receipt) => store.take_receipt(receipt),
                Err(message) => store.fail(message),
            }
        });
    }

    /// What a change that names no row left to tell.
    pub fn take_receipt(&self, receipt: ConfigChangeReceipt) {
        if !receipt.rejected.is_empty() {
            let refused = describe(&receipt.rejected);
            self.fail(format!("部分设置未保存：{refused}"));
        } else if !receipt.not_applied.is_empty() {
            self.problem
                .set(Some(Problem::NotApplied(receipt.not_applied)));
        } else if let Some(notice) = receipt.deferred_notice {
            self.problem
                .set(Some(Problem::Deferred(SharedString::from(notice))));
        }
        self.take_snapshot(Arc::new(receipt.snapshot));
    }

    /// Saves edits one after another, together those that wait together.
    async fn save_edits(self, mut waiting: mpsc::UnboundedReceiver<Edit>) {
        let mut batch = Vec::new();
        while waiting.recv_many(&mut batch, 64).await > 0 {
            let edits = std::mem::take(&mut batch);
            let count = edits.len();
            let outcome = self
                .call(move |app| async move { Ok(save(&app, edits).await) })
                .await;
            self.unsaved.with(|n| n.send_modify(|n| *n -= count));
            let saved = match outcome {
                Ok(saved) => saved,
                Err(message) => {
                    self.fail(message);
                    self.refresh();
                    continue;
                }
            };
            let unwritten = saved
                .snapshot
                .as_ref()
                .is_some_and(|s| !s.unsaved.is_empty());
            for (field, message) in &saved.failed {
                if unwritten {
                    self.mark_field(field, message.clone().into());
                    self.unwritten.set(Some(message.clone().into()));
                } else {
                    self.field_failed(field, message.clone());
                }
            }
            if !saved.not_applied.is_empty() {
                self.problem
                    .set(Some(Problem::NotApplied(saved.not_applied)));
            } else if let Some(notice) = saved.deferred_notice {
                self.problem
                    .set(Some(Problem::Deferred(SharedString::from(notice))));
            }
            match saved.snapshot {
                Some(snapshot) => self.take_snapshot(snapshot),
                None => self.refresh(),
            }
        }
    }

    async fn follow(self, mut events: kiki_desktop_core::DesktopEvents) {
        while let Some(received) = events.recv().await {
            match received {
                Received::Event(event) => batch(|| self.take(*event)),
                Received::Lagged => self.resync(),
            }
        }
    }

    fn take(&self, event: DesktopEvent) {
        match event {
            DesktopEvent::ConfigChanged(snapshot) => self.take_snapshot(snapshot),
            DesktopEvent::Assistant(snapshot) => self.assistant.set(snapshot),
            DesktopEvent::AssistantSessionReset(_) => self.conversation.update(|n| *n += 1),
            DesktopEvent::DaemonLifecycle(lifecycle) => self.lifecycle.set(lifecycle),
            DesktopEvent::DaemonHealth(health) => self.health.set(Some(health)),
            DesktopEvent::ControlHealth(health) => self.control_health.set(health),
            DesktopEvent::Confirmation(waiting) => self.confirmation.set(waiting),
            DesktopEvent::Turn(turn) => self.turn.set(turn),
            DesktopEvent::Messages {
                session_id,
                window,
                snapshot,
            } => {
                self.messages.set(Some(MessageFrame {
                    session_id,
                    window,
                    snapshot,
                }));
            }
            DesktopEvent::DaemonSpeaking(speaking) => self.daemon_speaking.set(speaking),
            DesktopEvent::Operation(operation) => self.operation.set(Some(operation)),
            DesktopEvent::Providers(providers) => self.providers.set(providers),
            DesktopEvent::Capsule(capsule) => self.capsule.set(capsule),
            DesktopEvent::MicLevel(level) => self.mic_level.set(Some(level)),
            DesktopEvent::SkydiveAuth(auth) => {
                self.skydive_auth.set(Some(auth));
                self.refresh();
            }
            DesktopEvent::VoiceOperation(operation) => self.voice_operation.set(Some(operation)),
            DesktopEvent::VoiceInventoryChanged(_) => self.voice_inventory.update(|n| *n += 1),
            DesktopEvent::VoiceRuntime(state) => self.voice_runtime.set(Some(state)),
            DesktopEvent::VoiceDownload(job) => self.voice_download.set(Some(job)),
            DesktopEvent::SessionsChanged(changed) => self.sessions.set(Some(changed)),
            // The page that shows the servers reads them itself.
            DesktopEvent::McpConnectionsChanged => {}
        }
    }

    /// Events were lost: reads everything they would have told.
    fn resync(&self) {
        let app = self.app();
        batch(|| {
            self.assistant.set(commands::get_assistant_state(&app));
            self.daemon_speaking.set(app.assistant_power.daemon_speaking());
            self.capsule
                .set(kiki_desktop_core::capsule::current_state(&app));
            self.control_health.set(commands::control_health(&app));
            self.confirmation.set(commands::pending_confirmation(&app));
            self.turn.set(commands::current_turn(&app));
            self.voice_inventory.update(|n| *n += 1);
            self.conversation.update(|n| *n += 1);
            self.sessions.set(None);
        });
        self.read_providers();
        self.refresh();
        // Only the service knows how it is; its answer comes as an event.
        self.run(|app| async move {
            commands::emit_daemon_lifecycle(&app, &app).await;
            Ok(())
        });
    }

    /// Switches the capsule's form, where it is docked now.
    pub fn set_capsule_mode(&self, mode: CapsuleState) {
        let anchor = self.capsule.with_untracked(|c| c.anchor);
        self.run(move |app| async move { commands::set_capsule_mode(&app, mode, anchor).await });
    }

    /// Opens the settings at `target`.
    pub fn open(&self, target: &SettingsTarget) {
        self.nav.open(target);
    }
}

/// What became of a batch of edits.
struct Saved {
    snapshot: Option<Arc<DesktopConfigSnapshot>>,
    failed: Vec<(SharedString, String)>,
    not_applied: Vec<String>,
    deferred_notice: Option<String>,
}

/// Saves `edits` together. When part of them is refused, each is asked on its
/// own, so that one bad value holds back no other and its row can say why.
async fn save(app: &DesktopApp, edits: Vec<Edit>) -> Saved {
    let mut saved = Saved {
        snapshot: None,
        failed: Vec::new(),
        not_applied: Vec::new(),
        deferred_notice: None,
    };
    let together = commands::change_config(app, |config| {
        edits.iter().try_for_each(|edit| (edit.apply)(config))
    })
    .await;
    match together {
        Ok(receipt) if receipt.rejected.is_empty() => {
            saved.snapshot = Some(Arc::new(receipt.snapshot));
            saved.not_applied = receipt.not_applied;
            saved.deferred_notice = receipt.deferred_notice;
            return saved;
        }
        outcome if edits.len() == 1 => saved.take(edits[0].field.clone(), outcome),
        _ => {
            for edit in edits {
                let outcome = commands::change_config(app, |config| (edit.apply)(config)).await;
                saved.take(edit.field, outcome);
            }
        }
    }
    // Shows what is on disk in place of what was refused.
    saved.snapshot = commands::build_config_snapshot(app).ok().map(Arc::new);
    saved
}

impl Saved {
    fn take(&mut self, field: SharedString, outcome: Result<ConfigChangeReceipt, String>) {
        match outcome {
            Ok(receipt) => {
                if !receipt.rejected.is_empty() {
                    self.failed.push((field, describe(&receipt.rejected)));
                }
                for part in receipt.not_applied {
                    if !self.not_applied.contains(&part) {
                        self.not_applied.push(part);
                    }
                }
                if self.deferred_notice.is_none() {
                    self.deferred_notice = receipt.deferred_notice;
                }
            }
            Err(message) => self.failed.push((field, message)),
        }
    }
}

/// Which values are not valid, and why.
fn describe(fields: &[InvalidField]) -> String {
    let fields: Vec<String> = fields.iter().map(InvalidField::describe).collect();
    fields.join("；")
}

/// The store the root provides. Call it while building, not in a listener.
///
/// # Panics
/// Outside the app's root.
pub fn store() -> Store {
    use_context::<Store>().expect("the root provides the store")
}

fn read_snapshot(app: &DesktopApp) -> DesktopConfigSnapshot {
    // An unreadable file is a snapshot of the defaults that says so.
    commands::build_config_snapshot(app).expect("a settings snapshot can always be built")
}

fn read_lifecycle(app: &DesktopApp) -> DaemonLifecycleDto {
    DaemonLifecycleDto::unconnected(app.current_lifecycle(), app.has_embedded_daemon(), None)
}
