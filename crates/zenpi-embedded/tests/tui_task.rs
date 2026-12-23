//! ZE-106: drive the production v4 TUI loop (`run_tui_loop` + `shell::render_live_shell`)
//! with scripted crossterm events, a `TestBackend` screen, and the in-process scripted provider.
mod support;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{backend::TestBackend, buffer::Buffer};
use std::{
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use support::scripted::{Reply, ScriptedBackend, text};
use zenpi::{
    core::{Agent, TurnRole},
    session::SessionStore,
    tools::{SideEffectPolicy, ToolContext, ToolRegistry},
    tui::TuiHarness,
};

const PROMPT: &str = "hello from the harness";
const ANSWER: &str = "streamed answer from the scripted provider";

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn ctrl(c: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

fn type_text(events: &mpsc::Sender<Event>, value: &str) {
    for ch in value.chars() {
        events.send(key(KeyCode::Char(ch))).unwrap();
    }
}

fn submit(events: &mpsc::Sender<Event>) {
    thread::sleep(Duration::from_millis(60));
    events.send(key(KeyCode::Enter)).unwrap();
}

fn row(buffer: &Buffer, y: u16, xs: std::ops::Range<u16>) -> String {
    xs.map(|x| buffer[(x, y)].symbol())
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn screen_text(buffer: &Buffer) -> String {
    let area = buffer.area;
    (area.top()..area.bottom())
        .map(|y| row(buffer, y, area.left()..area.right()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Find the docked composer hairline (`────...`) near the bottom of the borderless v4 Chat pane.
fn composer_hairline_row(buffer: &Buffer) -> Option<u16> {
    let area = buffer.area;
    (area.top()..area.bottom()).rev().find(|&y| {
        let line = row(buffer, y, area.left()..area.right());
        line.starts_with("────") || line.starts_with("----")
    })
}

/// Extract drafted composer text lines below the docked hairline, ignoring empty placeholder text.
fn composer_lines(buffer: &Buffer) -> Vec<String> {
    let area = buffer.area;
    let Some(hairline) = composer_hairline_row(buffer) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for y in (hairline + 1)..area.bottom() {
        let raw = row(buffer, y, area.left()..area.right());
        let cleaned = if y == hairline + 1 {
            raw.strip_prefix("› ")
                .or_else(|| raw.strip_prefix("> "))
                .or_else(|| raw.strip_prefix('›'))
                .unwrap_or(&raw)
        } else {
            raw.strip_prefix("  ").unwrap_or(&raw)
        };
        if cleaned.starts_with("Ask a question or type /") || cleaned.trim().is_empty() {
            continue;
        }
        lines.push(cleaned.trim_end().to_owned());
    }
    lines
}

/// Extract visible transcript lines above the docked composer hairline (excluding Row 0 Chrome).
fn transcript_lines(buffer: &Buffer) -> Vec<String> {
    let area = buffer.area;
    let Some(hairline) = composer_hairline_row(buffer) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for y in (area.top() + 1)..hairline {
        let raw = row(buffer, y, area.left()..area.right())
            .trim_end_matches(|c: char| c.is_whitespace() || c == '▕' || c == '▐')
            .to_owned();
        if raw.trim().is_empty() || raw.contains("Start a conversation") {
            continue;
        }
        lines.push(raw);
    }
    lines
}

fn wait_for(
    screen: &Mutex<TestBackend>,
    what: &str,
    ready: impl Fn(&Buffer) -> bool,
) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        {
            let screen = screen.lock().unwrap();
            let buffer = screen.buffer();
            if ready(buffer) {
                return transcript_lines(buffer);
            }
            assert!(
                Instant::now() < deadline,
                "screen never showed {what}:\n{}",
                screen_text(buffer)
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
}

static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
static ONE_TUI: Mutex<()> = Mutex::new(());

struct Running {
    events: mpsc::Sender<Event>,
    screen: Arc<Mutex<TestBackend>>,
    provider: ScriptedBackend,
    tui: thread::JoinHandle<Result<(), zenpi::error::ZenpiError>>,
    workspace: tempfile::TempDir,
    _one: std::sync::MutexGuard<'static, ()>,
}

fn reset_home() {
    let home = HOME.get().expect("init_home first").path();
    for entry in std::fs::read_dir(home).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
    }
}

fn init_home() {
    HOME.get_or_init(|| {
        let home = tempfile::tempdir().unwrap();
        // SAFETY: runs once, before this binary starts any TUI thread.
        unsafe {
            std::env::set_var("ZENPI_HOME", home.path());
            std::env::set_var("SHELL", "/bin/sh");
        }
        home
    });
}

fn start(replies: Vec<Reply>) -> Running {
    init_home();
    let one = ONE_TUI.lock().unwrap_or_else(|poison| poison.into_inner());
    reset_home();
    let workspace = tempfile::tempdir().unwrap();
    let provider = ScriptedBackend::new(replies);
    let mut agent = Agent::new(
        SessionStore::open_in_workspace(workspace.path().join("s.jsonl"), workspace.path())
            .unwrap(),
        Box::new(provider.clone()),
    );
    agent.set_tools(
        ToolRegistry::with_all_builtins().unwrap(),
        ToolContext::new(workspace.path()).unwrap(),
        SideEffectPolicy::all_builtins(),
    );
    let screen = Arc::new(Mutex::new(TestBackend::new(120, 40)));
    let (events, receiver) = mpsc::channel();
    let harness = TuiHarness {
        events: receiver,
        screen: Arc::clone(&screen),
    };
    let tui = thread::spawn(move || zenpi::tui::run_async_with_harness(agent, harness));
    Running {
        _one: one,
        events,
        screen,
        provider,
        tui,
        workspace,
    }
}

impl Running {
    fn wait_screen(&self, what: &str, ready: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let text = screen_text(self.screen.lock().unwrap().buffer());
            if ready(&text) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "screen never showed {what}:\n{text}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn prompt(&self) -> Vec<String> {
        composer_lines(self.screen.lock().unwrap().buffer())
    }

    fn screen_contains(&self, needle: &str) -> bool {
        screen_text(self.screen.lock().unwrap().buffer()).contains(needle)
    }

    fn quit(self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.prompt().is_empty() {
            self.events.send(ctrl('u')).unwrap();
            for _ in 0..16 {
                self.events.send(key(KeyCode::Backspace)).unwrap();
            }
            settle();
            assert!(
                Instant::now() < deadline,
                "draft never emptied: {:?}",
                self.prompt()
            );
        }
        type_text(&self.events, "/quit");
        submit(&self.events);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.tui.is_finished() {
            assert!(
                Instant::now() < deadline,
                "TUI did not quit:\n{}",
                screen_text(self.screen.lock().unwrap().buffer())
            );
            thread::sleep(Duration::from_millis(10));
        }
        self.tui.join().unwrap().unwrap();
    }
}

fn settle() {
    thread::sleep(Duration::from_millis(200));
}

#[test]
fn production_loop_streams_an_answer_and_exits() {
    init_home();
    let _one = ONE_TUI.lock().unwrap_or_else(|poison| poison.into_inner());
    reset_home();
    let workspace = tempfile::tempdir().unwrap();
    let session_path = workspace.path().join("session.jsonl");
    let provider = ScriptedBackend::new([text(ANSWER)]);
    let mut agent = Agent::new(
        SessionStore::open_in_workspace(&session_path, workspace.path()).unwrap(),
        Box::new(provider.clone()),
    );
    agent.set_tools(
        ToolRegistry::with_all_builtins().unwrap(),
        ToolContext::new(workspace.path()).unwrap(),
        SideEffectPolicy::all_builtins(),
    );
    let screen = Arc::new(Mutex::new(TestBackend::new(120, 40)));
    let (events, receiver) = mpsc::channel();
    let harness = TuiHarness {
        events: receiver,
        screen: Arc::clone(&screen),
    };
    let tui = thread::spawn(move || zenpi::tui::run_async_with_harness(agent, harness));

    // Keys and a bracketed paste compose one prompt inside the borderless docked composer.
    type_text(&events, "hello ");
    events
        .send(Event::Paste("from the harness".into()))
        .unwrap();
    let drafted = wait_for(&screen, "the drafted prompt", |buffer| {
        composer_lines(buffer).iter().any(|line| line == PROMPT)
    });
    assert!(
        drafted.is_empty(),
        "nothing is sent before Enter: {drafted:?}"
    );

    submit(&events);
    let transcript = wait_for(&screen, "the streamed answer", |buffer| {
        transcript_lines(buffer).iter().any(|l| l.contains(ANSWER))
    });
    assert!(
        transcript.iter().any(|l| l.trim() == "You"),
        "{transcript:?}"
    );
    assert!(
        transcript.iter().any(|l| l.contains(PROMPT)),
        "{transcript:?}"
    );
    assert!(
        transcript.iter().any(|l| l.trim() == "Agent"),
        "{transcript:?}"
    );
    assert!(
        transcript.iter().any(|l| l.contains(ANSWER)),
        "{transcript:?}"
    );

    // A resize reflows the real v4 frame cleanly to the new dimensions.
    screen.lock().unwrap().resize(150, 44);
    events.send(Event::Resize(150, 44)).unwrap();
    let resized = wait_for(&screen, "a 150-column frame", |buffer| {
        buffer.area.width == 150
            && composer_hairline_row(buffer).is_some()
            && transcript_lines(buffer).iter().any(|l| l.contains(ANSWER))
    });
    assert!(resized.iter().any(|l| l.contains(ANSWER)));

    type_text(&events, "/quit");
    wait_for(&screen, "the /quit draft", |buffer| {
        composer_lines(buffer).iter().any(|line| line == "/quit")
    });
    submit(&events);
    tui.join().unwrap().unwrap();

    // One provider request carried the prompt, and the durable session holds
    // the exact user/assistant pair the screen showed.
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages, [format!("user: {PROMPT}")]);
    let session = SessionStore::open(&session_path).unwrap();
    let turns: Vec<_> = session
        .turns()
        .iter()
        .filter(|turn| matches!(turn.role, TurnRole::User | TurnRole::Assistant))
        .map(|turn| (turn.role, turn.content.clone()))
        .collect();
    assert_eq!(
        turns,
        [
            (TurnRole::User, PROMPT.to_owned()),
            (TurnRole::Assistant, ANSWER.to_owned()),
        ]
    );
}

#[test]
fn harness_drives_default_live_v4_shell_without_legacy_toggles() {
    // Real behavioral verification that `run_async_with_harness` enters the exact
    // production `run_tui_loop` + `shell::render_live_shell` default live v4 TUI
    // (1-row Chrome, borderless Chat + docked composer, 0-row footer in Normal mode,
    // ephemeral Navigate bar on Ctrl-B, and clean `/quit` exit).
    let run = start(vec![text("unused")]);
    run.wait_screen("default live v4 shell", |txt| {
        txt.contains("Start a conversation") && txt.contains("›")
    });
    {
        let screen = run.screen.lock().unwrap();
        let buf = screen.buffer();
        let full = screen_text(buf);
        // Zero legacy 5-row ASCII banner, zero legacy permanent footer, zero stub panes.
        assert!(!full.contains("█████"), "legacy banner found:\n{full}");
        assert!(
            !full.contains("Enter send"),
            "legacy permanent footer found:\n{full}"
        );
        assert!(!full.contains("Gantt"), "legacy Gantt pane found:\n{full}");
        assert!(
            !full.contains("Resources"),
            "legacy Resources pane found:\n{full}"
        );
        // Bottom-most rows belong to the docked composer (0 permanent footer rows).
        let hairline = composer_hairline_row(buf).expect("docked composer hairline");
        assert!(
            buf.area.bottom().saturating_sub(hairline) <= 5,
            "composer must dock cleanly at the bottom without a permanent footer"
        );
    }

    // Ephemeral Navigate mode bar appears on Ctrl-B and disappears back to 0 rows on Esc.
    run.events.send(ctrl('b')).unwrap();
    run.wait_screen("ephemeral navigate bar", |txt| txt.contains("NAVIGATE"));
    run.events.send(key(KeyCode::Esc)).unwrap();
    run.wait_screen("normal mode without footer", |txt| {
        !txt.contains("NAVIGATE")
    });
    run.quit();
}

#[test]
fn esc_and_ctrl_c_respect_idle_draft_and_busy_states() {
    let run = start(vec![Reply::Stall, text("after interrupt")]);
    // Idle with a draft: neither key sends or discards it.
    type_text(&run.events, "keep me");
    run.wait_screen("the draft", |_| run.prompt().iter().any(|l| l == "keep me"));
    run.events.send(key(KeyCode::Esc)).unwrap();
    run.events.send(ctrl('c')).unwrap();
    settle();
    assert_eq!(run.prompt(), ["keep me"]);
    assert!(run.provider.requests().is_empty());

    // Busy: Esc interrupts the running turn.
    submit(&run.events);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !run.provider.is_stalled() {
        assert!(Instant::now() < deadline, "turn never reached the provider");
        thread::sleep(Duration::from_millis(5));
    }
    run.events.send(key(KeyCode::Esc)).unwrap();
    run.wait_screen("the interrupt", |text| text.contains("Interrupted"));
    run.quit();

    // Busy again: Ctrl-C interrupts too, and the loop stays usable.
    let run2 = start(vec![Reply::Stall]);
    type_text(&run2.events, "second");
    run2.wait_screen("the draft", |_| run2.prompt().iter().any(|l| l == "second"));
    submit(&run2.events);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !run2.provider.is_stalled() {
        assert!(Instant::now() < deadline, "turn never reached the provider");
        thread::sleep(Duration::from_millis(5));
    }
    run2.events.send(ctrl('c')).unwrap();
    run2.wait_screen("the interrupt", |text| text.contains("Interrupted"));
    run2.quit();
}

#[test]
fn esc_with_an_overlay_open_does_not_interrupt_the_turn() {
    let run = start(vec![Reply::Stall]);
    type_text(&run.events, "long job");
    run.wait_screen("the draft", |_| {
        run.prompt().iter().any(|l| l == "long job")
    });
    submit(&run.events);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !run.provider.is_stalled() {
        assert!(Instant::now() < deadline, "turn never reached the provider");
        thread::sleep(Duration::from_millis(5));
    }
    // Ctrl-R opens history search; Esc closes it and nothing else.
    run.events.send(ctrl('r')).unwrap();
    settle();
    run.events.send(key(KeyCode::Esc)).unwrap();
    settle();
    assert!(!run.screen_contains("Interrupted"));
    assert!(run.provider.is_stalled());
    run.events.send(ctrl('c')).unwrap();
    run.wait_screen("the interrupt", |text| text.contains("Interrupted"));
    run.quit();
}

#[test]
fn pasted_control_lines_and_key_releases_submit_nothing() {
    let run = start(vec![text("unused")]);
    let marker = run.workspace.path().join("keep.txt");
    std::fs::write(&marker, "x").unwrap();
    run.events
        .send(Event::Paste("look\n/exit\n!rm keep.txt".into()))
        .unwrap();
    for code in [KeyCode::Char('z'), KeyCode::Enter] {
        run.events
            .send(Event::Key(KeyEvent::new_with_kind(
                code,
                KeyModifiers::NONE,
                KeyEventKind::Release,
            )))
            .unwrap();
    }
    settle();
    assert_eq!(run.prompt(), ["look", "/exit", "!rm keep.txt"]);
    assert!(run.provider.requests().is_empty());
    assert!(marker.exists());
    assert!(!run.tui.is_finished());
    run.quit();
}

#[test]
fn a_folded_paste_submits_its_full_text() {
    let run = start(vec![text("got it")]);
    let big: String = (0..400).map(|index| format!("row{index:03} ")).collect();
    run.events.send(Event::Paste(big.clone())).unwrap();
    run.wait_screen("the folded paste", |_| {
        run.prompt().iter().any(|line| line.contains("[Pasted #1"))
    });
    submit(&run.events);
    run.wait_screen("the answer", |text| text.contains("got it"));
    let requests = run.provider.requests();
    assert_eq!(requests.len(), 1);
    let sent = &requests[0].messages[0];
    assert!(sent.starts_with("user: row000 "), "{sent}");
    assert!(sent.contains("row399"), "{sent}");
    assert!(!sent.contains("[Pasted #1"), "{sent}");
    assert_eq!(sent.trim_end(), format!("user: {}", big.trim_end()));
    run.quit();
}

#[test]
fn a_slash_command_round_trips_through_the_real_loop() {
    let run = start(vec![text("unused")]);
    type_text(&run.events, "/help");
    run.wait_screen("the draft", |_| run.prompt().iter().any(|l| l == "/help"));
    submit(&run.events);
    run.wait_screen("the help output", |text| {
        text.contains("/reload [selection.json]")
    });
    assert!(run.provider.requests().is_empty());
    run.quit();
}
