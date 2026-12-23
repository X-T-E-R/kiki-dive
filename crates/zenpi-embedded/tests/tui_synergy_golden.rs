//! Deterministic Ratatui `TestBackend` golden & visual-audit suite for `ZPT-009`
//! (Default Live `herdr × zenterm` v4 TUI cutover).
//!
//! Proves directly through `TuiState::default().render(frame)` (ZERO `/synergy` toggle):
//! 1. Default Startup (`120×30`, `80×24`, Dark & Light): 1-row single-tab Chrome,
//!    borderless edge-to-edge live Chat + docked `› ` Composer, ZERO permanent footer (`0` rows).
//! 2. Live Streaming Conversation + Tool Cards: calm `You`/`Agent` headings & `✓` tool cards.
//! 3. Multi-Pane Freeform BentoBox (`140×38`, `220×60`): live `Chat` + `FilesDiff` (+ / - diff)
//!    + `PtyShell` with single-line shared `LineCell` borders (ZERO double `││`, ZERO `"-"` stubs).
//! 4. Preset `Review` (`140×38`): live `Chat` + `FilesDiff` + `Approvals` with `stale_preview`
//!    hard-block.
//! 5. Headless Agent Dashboard + Unicode Sugiyama DAG (`140×38`): 5-state calm `Attention`
//!    (`Dots` & colorblind `Symbols`), Independent Bento Cards + virtualized 2,000-agent registry
//!    indicator, viewport-bounded Unicode DAG (`╭─╮│╰─╯──▶`), and Action Drawer emitting real
//!    typed `DashboardEffect`s.
//! 6. Collapsible Left Rail (`Expanded` 26 cols & `Compact` 4 cols) + Non-Dimmed `"Go to"`
//!    Navigator + Ephemeral Mode Bar (`Navigate`/`Resize`).
//!
//! Set `ZENPI_DUMP_VISUAL_FRAMES=/path/to/tui_visual_frames.txt` to emit clean plain-text
//! rendered frames for manual visual auditing.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};
use unicode_width::UnicodeWidthStr;

use zenpi::approval::ApprovalRequest;
use zenpi::synergy::agent_graph::{
    AgentEdgeDto, AgentEdgeKind, AgentGraphSnapshot, AgentKind, AgentNodeDto, AgentRuntimeMode,
    AgentStatus,
};
use zenpi::synergy::bento::{BentoLayoutSpec, Direction, PageViewMode, PresetKind, TabId};
use zenpi::synergy::bridge::{AgentRegistry, AgentViewQuery, SortDirection, SortField, SortSpec};
use zenpi::synergy::tokens::{ColorDepth, DesignTokens, ThemeMode};
use zenpi::synergy::{
    ConnectionPhase, RemoteHostSummary, SYNERGY_SCHEMA_VERSION, SessionRecoverySnapshot,
};
use zenpi::tools::{ToolOrigin, ToolPreview, ToolSideEffect};
use zenpi::tui::bento::BentoSlotRecord;
use zenpi::tui::chrome::{ChromePage, ChromePageKind, ChromeRenameTarget, ChromeWorkspace};
use zenpi::tui::drawer::{AgentPreview, DashboardEffect, PendingApproval};
use zenpi::tui::files::{FileChangeStatus, WorkspaceFileEntry};
use zenpi::tui::navigator::NavigatorMode;
use zenpi::tui::overlay::InteractionMode;
use zenpi::tui::rail::{RailMode, RailWorkspace};
use zenpi::tui::theme::{Attention, StatusTone, TuiTheme};
use zenpi::tui::transcript::{ToolCard, ToolCardStatus};
use zenpi::tui::{MessageRole, SynergyTuiShell, ToolRunStatus, TuiAction, TuiState};
use zenpi::view_model::{SynergyViewProjection, ViewModelError};

const VIEWPORTS: [(u16, u16); 3] = [(80, 24), (140, 40), (220, 60)];

fn buffer_rows(buf: &Buffer) -> Vec<String> {
    let area = buf.area;
    (0..area.height)
        .map(|y| {
            let mut row = String::new();
            let mut x = 0u16;
            while x < area.width {
                if let Some(cell) = buf.cell((area.x + x, area.y + y)) {
                    let sym = cell.symbol();
                    let w = UnicodeWidthStr::width(sym);
                    if !sym.is_empty() {
                        row.push_str(sym);
                    }
                    x = x.saturating_add(w.max(1) as u16);
                } else {
                    x = x.saturating_add(1);
                }
            }
            row
        })
        .collect()
}

fn buffer_text(buf: &Buffer) -> String {
    buffer_rows(buf).join("\n")
}

fn render_shell(shell: &mut SynergyTuiShell, width: u16, height: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| shell.render(frame)).unwrap();
    terminal.backend().buffer().clone()
}

fn render_state(state: &mut TuiState, width: u16, height: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| state.render(frame)).unwrap();
    terminal.backend().buffer().clone()
}

fn mixed_agent_graph() -> AgentGraphSnapshot {
    AgentGraphSnapshot {
        schema_version: SYNERGY_SCHEMA_VERSION,
        project_root: "/workspace/zenpi".into(),
        generated_ms: 1_735_000_000_000,
        agents: vec![
            AgentNodeDto {
                id: "solo-lint".into(),
                label: "Lint Bot".into(),
                kind: AgentKind::ZenpiHeadless,
                runtime_mode: AgentRuntimeMode::Headless,
                host: "local".into(),
                cwd: "/workspace/zenpi".into(),
                worktree: "main".into(),
                status: AgentStatus::Running,
                summary: "checking clippy".into(),
                attention: 0,
                heartbeat_ms: 1_735_000_000_000,
                session_ref: Some("sess-lint".into()),
                block_id: None,
            },
            AgentNodeDto {
                id: "solo-audit".into(),
                label: "中文审查".into(),
                kind: AgentKind::Claude,
                runtime_mode: AgentRuntimeMode::RemoteSsh,
                host: "gpu-01".into(),
                cwd: "/srv/zenpi".into(),
                worktree: "audit/v3".into(),
                status: AgentStatus::WaitingApproval,
                summary: "等待审批 cargo publish".into(),
                attention: 2,
                heartbeat_ms: 1_735_000_000_000,
                session_ref: Some("sess-audit".into()),
                block_id: None,
            },
            AgentNodeDto {
                id: "coord".into(),
                label: "Coordinator".into(),
                kind: AgentKind::ZentermJob,
                runtime_mode: AgentRuntimeMode::AttachedPty,
                host: "local".into(),
                cwd: "/workspace/zenpi".into(),
                worktree: "main".into(),
                status: AgentStatus::Running,
                summary: "orchestrating zpt-009".into(),
                attention: 0,
                heartbeat_ms: 1_735_000_000_000,
                session_ref: Some("sess-coord".into()),
                block_id: None,
            },
            AgentNodeDto {
                id: "builder".into(),
                label: "Builder".into(),
                kind: AgentKind::ZenpiHeadless,
                runtime_mode: AgentRuntimeMode::Headless,
                host: "local".into(),
                cwd: "/workspace/zenpi/.wt/ui".into(),
                worktree: "feat/synergy-ui".into(),
                status: AgentStatus::Green,
                summary: "build passed".into(),
                attention: 0,
                heartbeat_ms: 1_735_000_000_000,
                session_ref: None,
                block_id: None,
            },
            AgentNodeDto {
                id: "verifier".into(),
                label: "Verifier".into(),
                kind: AgentKind::Codex,
                runtime_mode: AgentRuntimeMode::Headless,
                host: "local".into(),
                cwd: "/workspace/zenpi/.wt/ui".into(),
                worktree: "feat/synergy-ui".into(),
                status: AgentStatus::Red,
                summary: "1 snapshot drift".into(),
                attention: 1,
                heartbeat_ms: 1_735_000_000_000,
                session_ref: None,
                block_id: None,
            },
        ],
        edges: vec![
            AgentEdgeDto {
                from: "coord".into(),
                to: "builder".into(),
                kind: AgentEdgeKind::Spawn,
                label: "build".into(),
                pending_messages: 0,
            },
            AgentEdgeDto {
                from: "builder".into(),
                to: "verifier".into(),
                kind: AgentEdgeKind::DependsOn,
                label: "gate".into(),
                pending_messages: 1,
            },
            AgentEdgeDto {
                from: "coord".into(),
                to: "verifier".into(),
                kind: AgentEdgeKind::SharedGoal,
                label: "zpt-009".into(),
                pending_messages: 0,
            },
        ],
    }
}

fn sample_hosts() -> Vec<RemoteHostSummary> {
    vec![
        RemoteHostSummary {
            id: "host-gpu".into(),
            alias: "gpu-01".into(),
            host: "10.0.0.12".into(),
            port: 22,
            user: "dev".into(),
            phase: ConnectionPhase::Reconnecting {
                attempt: 3,
                next_retry_ms: 2_500,
            },
            latency_ms: Some(42),
            active_sessions: 2,
            last_error: Some("network reset".into()),
        },
        RemoteHostSummary {
            id: "host-ok".into(),
            alias: "build-01".into(),
            host: "10.0.0.15".into(),
            port: 22,
            user: "ci".into(),
            phase: ConnectionPhase::Connected,
            latency_ms: Some(8),
            active_sessions: 1,
            last_error: None,
        },
    ]
}

fn sample_recovery() -> SessionRecoverySnapshot {
    SessionRecoverySnapshot {
        schema_version: SYNERGY_SCHEMA_VERSION,
        workspace_id: "ws-core".into(),
        page_id: "main".into(),
        host_id: Some("host-gpu".into()),
        cwd: "/srv/zenpi".into(),
        layout: BentoLayoutSpec::preset_default(PresetKind::Project),
        pty_ids: vec!["pty-1".into(), "pty-2".into()],
        headless_sequences: Default::default(),
        scrollback_tail: Default::default(),
        updated_ms: 1_735_000_000_000,
    }
}

fn sample_files() -> Vec<WorkspaceFileEntry> {
    vec![
        WorkspaceFileEntry {
            path: "src/tui/shell.rs".into(),
            status: FileChangeStatus::Modified,
            attached: true,
            additions: 14,
            deletions: 4,
            diff: "@@ -12,6 +12,9 @@\n-fn legacy_footer() {}\n+pub fn render_live_shell() {\n+    // zero permanent footer\n+}\n".into(),
        },
        WorkspaceFileEntry {
            path: "src/tui/app.rs".into(),
            status: FileChangeStatus::Modified,
            attached: false,
            additions: 8,
            deletions: 2,
            diff: "@@ -1,3 +1,5 @@\n-const LEGACY: bool = true;\n+pub struct TuiState;\n".into(),
        },
    ]
}

fn sample_approval_request(id: &str) -> ApprovalRequest {
    ApprovalRequest {
        request_id: id.into(),
        turn_id: "turn-review-1".into(),
        call_id: format!("call-{id}"),
        tool: "write_file".into(),
        side_effect: ToolSideEffect::WorkspaceWrite,
        arguments: serde_json::json!({"path": "src/tui/shell.rs"}),
        preview: Some(ToolPreview::Diff {
            path: "src/tui/shell.rs".into(),
            patch: "@@ -1,2 +1,3 @@\n-old_line()\n+new_live_shell()\n+assert_zero_footer()\n"
                .into(),
            changed: true,
            truncated: false,
            before_bytes: 120,
            after_bytes: 164,
            source_sha256: "a".repeat(64),
        }),
        origin: ToolOrigin::AgentTool,
        policy_digest: None,
        lease_id: None,
    }
}

fn build_populated_chat_state() -> TuiState {
    let mut state = TuiState::default();
    state.push_message(
        MessageRole::User,
        "Audit the v4 TUI cutover and verify zero permanent footer rows.",
    );
    state.transcript.push_tool_card(ToolCard {
        call_id: "call-read-1".into(),
        tool_name: "read".into(),
        target: "src/tui/shell.rs".into(),
        status: ToolCardStatus::Success,
        output: "rendered live shell cleanly".into(),
    });
    state.tool_call_started("call-test-2", "cargo_test");
    state.tool_call_finished("call-test-2", ToolRunStatus::Succeeded);
    state.push_message(
        MessageRole::Assistant,
        "Cutover verified:\n- 1-row calm Chrome header\n- Borderless edge-to-edge Chat + docked `› ` composer\n- Zero permanent bottom footer in Normal mode",
    );
    state
}

fn build_multi_pane_freeform_state() -> TuiState {
    let mut state = build_populated_chat_state();
    state.files.set_entries(sample_files());
    state.open_auxiliary_split(Direction::Right);
    state.open_auxiliary_split(Direction::Down);
    #[cfg(unix)]
    if let Ok(mut sh) = zenpi::pty_shell::PtyShell::spawn(std::env::temp_dir()) {
        sh.write_input(b"printf 'ZENPI_V4_LIVE_PTY_OK\\n'\n");
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(800);
        while std::time::Instant::now() < deadline {
            sh.pump();
            if sh.remote_content(16).contains("ZENPI_V4_LIVE_PTY_OK") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        state.pty_shell = Some(sh);
    }
    state
}

fn build_review_preset_state() -> TuiState {
    let mut state = build_populated_chat_state();
    state.files.set_entries(sample_files());
    state.present_approval(sample_approval_request("appr-stale-1"));
    state.approval_modal_open = false; // Show Approvals inside the live Review Bento pane.
    assert!(state.approvals.mark_stale("appr-stale-1"));
    state.set_workspace_tab(TabId::Review);
    state
}

fn build_dashboard_state(with_2k_registry: bool) -> TuiState {
    let mut state = TuiState::default();
    state.shell.switch_mode(PageViewMode::Dashboard);
    if with_2k_registry {
        let mut reg = AgentRegistry::new();
        for i in 0..2_000usize {
            let st = match i {
                0 => AgentStatus::WaitingApproval,
                1 => AgentStatus::Green,
                2..=40 => AgentStatus::Running,
                _ => AgentStatus::Idle,
            };
            let mut n = AgentNodeDto {
                id: format!("agent-{i:04}"),
                label: format!("worker-{i:04}"),
                kind: AgentKind::ZenpiHeadless,
                runtime_mode: AgentRuntimeMode::Headless,
                host: if i == 1_999 {
                    "gpu-tail".into()
                } else {
                    "local".into()
                },
                cwd: "/workspace/zenpi".into(),
                worktree: "main".into(),
                status: st,
                summary: format!("task #{i}"),
                attention: u32::from(matches!(st, AgentStatus::WaitingApproval)),
                heartbeat_ms: 1_735_000_000_000,
                session_ref: Some(format!("sess-{i:04}")),
                block_id: None,
            };
            if i == 0 {
                n.summary = "awaiting write_file approval".into();
            }
            reg.upsert_agent_with_seen("ws-main", n, st == AgentStatus::Idle);
        }
        let mut q = AgentViewQuery::default();
        q.sort.push(SortSpec {
            field: SortField::AgentId,
            direction: SortDirection::Asc,
        });
        state
            .shell
            .dashboard
            .apply_registry(&reg, Some(&q))
            .unwrap();
    } else {
        state.shell.set_agent_graph(mixed_agent_graph());
        let ap = PendingApproval {
            request_id: "req-audit-1".into(),
            preview_hash: "deadbeef0123".into(),
            stale_preview: true,
            ..PendingApproval::default()
        };
        let pv = AgentPreview {
            pending_approval: Some(ap),
            ..AgentPreview::default()
        };
        state
            .shell
            .dashboard
            .previews
            .insert("solo-audit".into(), pv);
        state.shell.dashboard.select_agent("solo-audit");
        state.shell.dashboard.open_drawer();
    }
    state
}

fn build_populated_shell(
    mode: PageViewMode,
    preset: PresetKind,
    theme: TuiTheme,
) -> SynergyTuiShell {
    let mut shell = SynergyTuiShell::new(mode, preset, theme);
    shell.chrome.workspaces = vec![
        ChromeWorkspace {
            id: "ws-core".into(),
            label: "核心工作区-Core".into(),
            accent_index: 0,
            ssh_host: Some("gpu-01".into()),
            connection_phase: Some(ConnectionPhase::Reconnecting {
                attempt: 3,
                next_retry_ms: 2_500,
            }),
            env_tag: Some("prod".into()),
            attention_count: 3,
            closable: true,
        },
        ChromeWorkspace::local("ws-docs", "docs", 2),
    ];
    shell.chrome.active_workspace = 0;
    shell.chrome.pages = vec![
        ChromePage {
            id: "pg-main".into(),
            label: "主工作台".into(),
            kind: ChromePageKind::Main,
            branch: Some("feat/synergy-v3".into()),
            dirty: true,
            status: StatusTone::Running,
            attention_count: 1,
            closable: false,
        },
        ChromePage {
            id: "pg-wt".into(),
            label: "wt-verify".into(),
            kind: ChromePageKind::Worktree,
            branch: Some("fix/dag".into()),
            dirty: false,
            status: StatusTone::Ok,
            attention_count: 0,
            closable: true,
        },
    ];
    shell.chrome.active_page = 0;
    shell.set_active_cwd("/Users/dev/GitHub/zenpi-synergy/crates/core");
    shell.set_remote_hosts(sample_hosts());
    shell.set_recovery_snapshot(Some(sample_recovery()));
    shell.set_agent_graph(mixed_agent_graph());

    shell.bento.register_slot(
        BentoSlotRecord::new("chat", "Conversation")
            .with_status(StatusTone::Running)
            .with_lines(["Ready for synergy prompts", "CJK check: 你好世界"]),
    );
    shell.bento.register_slot(
        BentoSlotRecord::new("files_diff", "Files")
            .with_status(StatusTone::Ok)
            .with_lines(["M src/tui/shell.rs (+14 -4)"]),
    );
    shell.bento.register_slot(
        BentoSlotRecord::new("pty_shell", "Shell PTY")
            .with_status(StatusTone::Idle)
            .with_lines(["$ cargo test --test tui_synergy_golden"]),
    );
    shell.bento.register_slot(
        BentoSlotRecord::new("approvals", "Approvals")
            .with_status(StatusTone::Info)
            .with_lines(["0 pending approvals"]),
    );
    shell.bento.tile_grid(2, 2).unwrap();
    if mode == PageViewMode::Preset {
        shell.set_preset_kind(preset);
    }
    shell
}

// =========================================================================
// Scene 1: Default Startup (120×30, 80×24, Dark & Light) — ZERO /synergy!
// =========================================================================

#[test]
fn golden_default_startup_calm_chrome_borderless_chat_and_zero_footer() {
    for mode in [ThemeMode::Dark, ThemeMode::Light] {
        for (w, h) in [(120, 30), (80, 24)] {
            let mut state = TuiState::default();
            state
                .shell
                .set_theme(TuiTheme::new(mode, ColorDepth::TrueColor));
            let buf = render_state(&mut state, w, h);
            let txt = buffer_text(&buf);
            let rows = buffer_rows(&buf);

            // 1. Calm 1-row single-tab Chrome header (auto-hides Row 2 when single tab).
            assert_eq!(
                state.hits.chrome_area.height, 1,
                "single-tab default must render a 1-row Chrome header at {w}x{h}"
            );
            assert!(rows[0].contains("default"), "row 0: {:?}", rows[0]);

            // 2. Borderless edge-to-edge Chat + docked `› ` Composer.
            assert!(
                txt.contains("Start a conversation"),
                "missing empty Chat hint at {w}x{h}:\n{txt}"
            );
            assert!(
                txt.contains("› Ask a question"),
                "missing docked composer prompt at {w}x{h}:\n{txt}"
            );
            let body = state.hits.body_area;
            let box_border_cells = (body.y..body.bottom())
                .flat_map(|y| (body.x..body.right()).map(move |x| (x, y)))
                .filter(|&(x, y)| matches!(buf[(x, y)].symbol(), "│" | "┌" | "┐" | "└" | "┘"))
                .count();
            assert_eq!(
                box_border_cells, 0,
                "single-pane default Chat must be completely borderless at {w}x{h}"
            );

            // 3. ZERO permanent bottom footer (0 rows) in Normal mode.
            assert!(
                state.hits.mode_bar_area.is_none(),
                "default Normal mode must have ZERO permanent bottom footer at {w}x{h}"
            );
            assert!(!txt.contains("Enter send"), "legacy permanent footer found");
            assert!(!txt.contains("█████"), "legacy 5-row ASCII banner found");
        }
    }

    // Dark & Light default canvases genuinely differ in polarity.
    let mut dark = TuiState::default();
    dark.shell
        .set_theme(TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor));
    let mut light = TuiState::default();
    light
        .shell
        .set_theme(TuiTheme::new(ThemeMode::Light, ColorDepth::TrueColor));
    let db = render_state(&mut dark, 120, 30);
    let lb = render_state(&mut light, 120, 30);
    assert_ne!(db[(0, 0)].bg, lb[(0, 0)].bg);
    assert_ne!(db[(4, 4)].bg, lb[(4, 4)].bg);
}

// =========================================================================
// Scene 2: Live Streaming Conversation + Tool Cards
// =========================================================================

#[test]
fn golden_live_streaming_conversation_and_tool_cards_in_default_tui() {
    let mut state = build_populated_chat_state();
    let buf = render_state(&mut state, 120, 30);
    let txt = buffer_text(&buf);
    assert!(txt.contains("You"), "missing calm You heading:\n{txt}");
    assert!(txt.contains("Agent"), "missing calm Agent heading:\n{txt}");
    assert!(
        txt.contains("✓") && txt.contains("read") && txt.contains("src/tui/shell.rs"),
        "missing compact succeeded tool card:\n{txt}"
    );
    assert!(
        txt.contains("cargo_test"),
        "missing completed cargo_test tool card:\n{txt}"
    );
    assert!(
        txt.contains("Cutover verified"),
        "missing assistant reply:\n{txt}"
    );
    assert!(state.hits.mode_bar_area.is_none());
}

// =========================================================================
// Scene 3: Multi-Pane Freeform BentoBox (140×38, 220×60)
// =========================================================================

#[test]
fn golden_multi_pane_freeform_bentobox_shared_linecell_borders_and_zero_stubs() {
    for (w, h) in [(140, 38), (220, 60)] {
        let mut state = build_multi_pane_freeform_state();
        assert_eq!(state.shell.bento.live_slot_ids().len(), 3);
        let buf = render_state(&mut state, w, h);
        let txt = buffer_text(&buf);
        let rows = buffer_rows(&buf);

        // Single-line shared LineCell borders with real T-junctions & ZERO double `││` walls!
        let has_junction = txt.contains('┼')
            || txt.contains('├')
            || txt.contains('┤')
            || txt.contains('┬')
            || txt.contains('┴');
        assert!(
            has_junction,
            "multi-pane Freeform Bento must render single-line LineCell junctions at {w}x{h}:\n{txt}"
        );
        assert!(
            !rows.iter().any(|r| r.contains("││")),
            "multi-pane Bento must NEVER render double ││ walls at {w}x{h}:\n{txt}"
        );

        // Live Chat + live FilesDiff (+ / -) + live PtyShell content, ZERO `-` stub panes!
        assert!(txt.contains("You") && txt.contains("Agent"), "{txt}");
        assert!(txt.contains("src/tui/shell.rs"), "{txt}");
        assert!(txt.contains("+pub fn render_live_shell"), "{txt}");
        assert!(txt.contains("-fn legacy_footer"), "{txt}");
        #[cfg(unix)]
        assert!(
            txt.contains("ZENPI_V4_LIVE_PTY_OK") || txt.contains("Shell"),
            "missing live PTY content:\n{txt}"
        );
        assert!(
            !rows.iter().any(|r| r.trim() == "-"),
            "zero stub '-' panes allowed at {w}x{h}"
        );
    }
}

// =========================================================================
// Scene 4: Preset Review (140×38) — Chat + FilesDiff + Approvals (stale_preview)
// =========================================================================

#[test]
fn golden_preset_review_renders_live_panes_and_hard_blocks_stale_approval() {
    let mut state = build_review_preset_state();
    let buf = render_state(&mut state, 140, 38);
    let txt = buffer_text(&buf);

    assert!(
        txt.contains("!1"),
        "Chrome must show !1 approval badge:\n{txt}"
    );
    assert!(txt.contains("Agent"), "Review must keep live Chat:\n{txt}");
    assert!(
        txt.contains("src/tui/shell.rs"),
        "Review must render live FilesDiff:\n{txt}"
    );
    assert!(
        txt.contains("write_file") && txt.to_ascii_uppercase().contains("STALE"),
        "Review Approvals pane must surface real stale_preview approval:\n{txt}"
    );

    // Focus the blocking approval modal and verify 'y' is hard-blocked on stale_preview!
    state.approval_modal_open = true;
    let act = state.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert!(
        !matches!(act, TuiAction::RespondApproval { allow: true, .. }),
        "stale_preview approval MUST hard-block ApproveOnce, got {act:?}"
    );
}

// =========================================================================
// Scene 5: Headless Agent Dashboard + Unicode Sugiyama DAG + Action Drawer
// =========================================================================

#[test]
fn golden_dashboard_attention_2k_registry_unicode_dag_and_real_drawer_effects() {
    // Part A: Mixed Independent Bento Cards + Connected Unicode Sugiyama DAG + Action Drawer
    let mut state = build_dashboard_state(false);
    let buf = render_state(&mut state, 140, 38);
    let txt = buffer_text(&buf);

    assert!(txt.contains("AGENTS"), "missing dashboard header:\n{txt}");
    assert!(
        txt.contains("DAG (1)"),
        "missing DAG section header:\n{txt}"
    );
    assert!(txt.contains("Lint Bot"), "missing independent card:\n{txt}");
    assert!(txt.contains("Coordinator"), "missing DAG root:\n{txt}");
    assert!(txt.contains("Builder"), "missing DAG middle node:\n{txt}");
    assert!(txt.contains("Verifier"), "missing DAG leaf node:\n{txt}");
    // Viewport-bounded Unicode DAG box & connector glyphs.
    assert!(
        txt.contains('╭') && txt.contains('╯') && (txt.contains('▶') || txt.contains('▼')),
        "missing Unicode Sugiyama DAG glyphs:\n{txt}"
    );
    // Dots attention mode by default.
    assert!(txt.contains('●'), "missing Dots attention glyph:\n{txt}");

    // Toggle colorblind Symbols mode (`g`).
    let _ = state.shell.dashboard.toggle_glyph_set();
    let sym_txt = buffer_text(&render_state(&mut state, 140, 38));
    assert!(
        sym_txt.contains('✓') || sym_txt.contains('×') || sym_txt.contains('◐'),
        "missing colorblind Symbols attention glyphs:\n{sym_txt}"
    );

    // Action Drawer emits real typed DashboardEffect (stale approval routes to inspector!).
    state.shell.dashboard.select_agent("solo-audit");
    state.shell.dashboard.open_drawer();
    let eff = state
        .shell
        .dashboard
        .handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
        .to_effect();
    assert!(
        matches!(
            eff,
            Some(DashboardEffect::OpenApprovalInspector { stale: true, .. })
        ),
        "expected OpenApprovalInspector(stale=true), got {eff:?}"
    );

    // Acknowledge DoneUnseen agent transitions it to IdleSeen via typed effect.
    assert_eq!(
        state.shell.dashboard.agent_attention("builder"),
        Attention::DoneUnseen
    );
    let ack = state.shell.dashboard.acknowledge_done("builder");
    assert!(
        matches!(ack, Some(DashboardEffect::AcknowledgeDone { ref agent_id, .. }) if agent_id == "builder"),
        "expected AcknowledgeDone, got {ack:?}"
    );
    assert_eq!(
        state.shell.dashboard.agent_attention("builder"),
        Attention::IdleSeen
    );

    // Part B: Virtualized 2,000-agent registry indicator renders cleanly inside live TuiState.
    let mut state_2k = build_dashboard_state(true);
    let buf_2k = render_state(&mut state_2k, 140, 38);
    let txt_2k = buffer_text(&buf_2k);
    assert!(
        txt_2k.contains("of 2,000"),
        "missing 2,000-agent virtualized registry counter:\n{txt_2k}"
    );
    assert!(txt_2k.contains("worker-0000"), "{txt_2k}");
}

// =========================================================================
// Scene 6: Collapsible Left Rail + Non-Dimmed "Go to" Navigator + Ephemeral Mode Bar
// =========================================================================

#[test]
fn golden_rail_expanded_compact_non_dimmed_navigator_and_ephemeral_mode_bar() {
    let mut state = build_populated_chat_state();
    state.open_project_tab("api-service");
    state.rail.workspaces = vec![
        RailWorkspace {
            id: "default".into(),
            machine_id: "local".into(),
            label: "zenpi".into(),
            branch: Some("refactor/v4".into()),
            ahead: 1,
            behind: 0,
            dirty: true,
            attention: Attention::Working,
            worktree_key: None,
            is_linked_worktree: false,
            active: true,
            collapsed: false,
        },
        RailWorkspace {
            id: "api-service".into(),
            machine_id: "local".into(),
            label: "api-service".into(),
            branch: Some("main".into()),
            ahead: 0,
            behind: 0,
            dirty: false,
            attention: Attention::Blocked,
            worktree_key: None,
            is_linked_worktree: false,
            active: false,
            collapsed: false,
        },
    ];

    // Expanded Left Rail (26 cols default).
    state.rail.mode = RailMode::Expanded;
    let exp_buf = render_state(&mut state, 140, 36);
    assert_eq!(state.hits.rail_area.width, 26);
    assert!(buffer_text(&exp_buf).contains("api-service"));

    // Compact Left Rail (4 cols).
    state.rail.mode = RailMode::Compact;
    let _cmp_buf = render_state(&mut state, 140, 36);
    assert_eq!(state.hits.rail_area.width, 4);

    // Non-dimmed "Go to" Navigator: capture a background Chat cell before & after opening.
    state.rail.mode = RailMode::Expanded;
    let before_nav = render_state(&mut state, 140, 36);
    let sample_bg_before =
        before_nav[(state.hits.body_area.right() - 2, state.hits.body_area.y + 1)].bg;
    state.open_navigator(NavigatorMode::All);
    let nav_buf = render_state(&mut state, 140, 36);
    let nav_txt = buffer_text(&nav_buf);
    assert!(
        nav_txt.contains("Go to"),
        "missing Navigator title:\n{nav_txt}"
    );
    let sample_bg_after =
        nav_buf[(state.hits.body_area.right() - 2, state.hits.body_area.y + 1)].bg;
    assert_eq!(
        sample_bg_before, sample_bg_after,
        "ContextMenu 'Go to' Navigator must NEVER dim the background canvas"
    );
    state.navigator = None;

    // Ephemeral Mode Bar: 0 rows in Normal, 1 row in Navigate & Resize.
    let _ = render_state(&mut state, 140, 36);
    assert!(state.hits.mode_bar_area.is_none());

    state.interaction_mode = InteractionMode::Navigate {
        update_ready: false,
    };
    let nav_mode_buf = render_state(&mut state, 140, 36);
    assert_eq!(state.hits.mode_bar_area.map(|r| r.height), Some(1));
    assert!(buffer_text(&nav_mode_buf).contains("NAVIGATE"));

    state.interaction_mode = InteractionMode::Resize;
    let res_mode_buf = render_state(&mut state, 140, 36);
    assert_eq!(state.hits.mode_bar_area.map(|r| r.height), Some(1));
    assert!(buffer_text(&res_mode_buf).contains("RESIZE"));

    // Esc exits back to Normal -> 0-row footer restored!
    state.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let _ = render_state(&mut state, 140, 36);
    assert!(state.hits.mode_bar_area.is_none());
}

// =========================================================================
// Visual Inspection Frame Dump (gated on ZENPI_DUMP_VISUAL_FRAMES)
// =========================================================================

#[test]
fn dump_visual_inspection_frames_when_env_set() {
    let Ok(dest) = std::env::var("ZENPI_DUMP_VISUAL_FRAMES") else {
        return;
    };
    let mut out = String::new();
    let mut append_scene = |title: &str, buf: &Buffer| {
        let w = buf.area.width;
        let h = buf.area.height;
        out.push_str(&format!(
            "========================================================================\n\
             SCENE: {title} ({w}x{h})\n\
             ========================================================================\n"
        ));
        out.push_str(&format!("┌{}┐\n", "─".repeat(usize::from(w))));
        for row in buffer_rows(buf) {
            out.push('│');
            out.push_str(&row);
            out.push_str("│\n");
        }
        out.push_str(&format!("└{}┘\n\n", "─".repeat(usize::from(w))));
    };

    // Scene 1: Default Startup + Live Streaming Conversation + Tool Cards (120×30)
    let mut s1 = build_populated_chat_state();
    append_scene(
        "1. Default Live TUI Startup + Streaming Conversation + Tool Cards (Dark)",
        &render_state(&mut s1, 120, 30),
    );

    // Scene 2: Multi-Pane Freeform BentoBox (140×36)
    let mut s2 = build_multi_pane_freeform_state();
    append_scene(
        "2. Multi-Pane Freeform BentoBox (Chat + FilesDiff + PtyShell, LineCell single borders)",
        &render_state(&mut s2, 140, 36),
    );

    // Scene 3: Preset Review (140×36)
    let mut s3 = build_review_preset_state();
    append_scene(
        "3. Preset Review (Chat + FilesDiff + Approvals with stale_preview hard-block)",
        &render_state(&mut s3, 140, 36),
    );

    // Scene 4: Headless Agent Dashboard + Unicode Sugiyama DAG + Action Drawer (140×36)
    let mut s4 = build_dashboard_state(false);
    append_scene(
        "4. Headless Agent Dashboard + Unicode Sugiyama DAG + Action Drawer",
        &render_state(&mut s4, 140, 36),
    );

    // Scene 5: Collapsible Left Rail (Expanded 26 cols) + Non-Dimmed "Go to" Navigator + Ephemeral NAVIGATE Bar (140×36)
    let mut s5 = build_populated_chat_state();
    s5.open_project_tab("api-service");
    s5.rail.mode = RailMode::Expanded;
    s5.interaction_mode = InteractionMode::Navigate {
        update_ready: false,
    };
    s5.open_navigator(NavigatorMode::All);
    append_scene(
        "5. Collapsible Left Rail (Expanded 26 cols) + Non-Dimmed 'Go to' Navigator + NAVIGATE Bar",
        &render_state(&mut s5, 140, 36),
    );

    let path = std::path::PathBuf::from(dest);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, out).unwrap();
    assert!(path.exists());
}

// =========================================================================
// Core Shell Determinism, Polarity/ColorDepth, Chrome Rename & Projections
// =========================================================================

#[test]
fn golden_viewports_and_modes_render_deterministically() {
    let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
    for &(w, h) in &VIEWPORTS {
        let mut freeform =
            build_populated_shell(PageViewMode::Freeform, PresetKind::Project, theme.clone());
        let first = render_shell(&mut freeform, w, h);
        let second = render_shell(&mut freeform, w, h);
        assert_eq!(
            first, second,
            "freeform render must be deterministic at {w}x{h}"
        );
        let txt = buffer_text(&first);
        assert!(txt.contains("[FREEFORM]"), "{txt}");
        assert!(txt.contains("!3"), "{txt}");
        assert!(txt.contains("gpu-01"), "{txt}");
        assert!(txt.contains("SSH gpu-01 reconnecting"), "{txt}");
        assert!(txt.contains("Recovery ready: ws-core/main"), "{txt}");
        assert!(txt.contains('└'), "{txt}");
        assert!(txt.contains("Conversation"), "{txt}");

        for kind in PresetKind::ALL {
            let mut preset = build_populated_shell(PageViewMode::Preset, kind, theme.clone());
            let buf = render_shell(&mut preset, w, h);
            let txt = buffer_text(&buf);
            let expected_chip = format!("[PRESET:{}]", kind.as_str());
            assert!(txt.contains(&expected_chip), "{txt}");
            if w >= 140 {
                assert!(txt.contains('⎇'), "{txt}");
            } else {
                assert!(txt.contains("reconn"), "{txt}");
            }
            assert!(buf.area.width == w && buf.area.height == h);
        }

        let mut dash =
            build_populated_shell(PageViewMode::Dashboard, PresetKind::Project, theme.clone());
        let buf = render_shell(&mut dash, w, h);
        let txt = buffer_text(&buf);
        assert!(txt.contains("[DAG]"), "{txt}");
        assert!(txt.contains("Lint Bot"), "{txt}");
        assert!(txt.contains("Coordinator"), "{txt}");
    }
}

#[test]
fn golden_dark_light_truecolor_ansi256_and_mono_ascii() {
    let dark_tokens = DesignTokens::for_mode(ThemeMode::Dark);
    let light_tokens = DesignTokens::for_mode(ThemeMode::Light);

    let mut dark = build_populated_shell(
        PageViewMode::Freeform,
        PresetKind::Project,
        TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor),
    );
    let mut light = build_populated_shell(
        PageViewMode::Freeform,
        PresetKind::Project,
        TuiTheme::new(ThemeMode::Light, ColorDepth::TrueColor),
    );
    let dark_buf = render_shell(&mut dark, 140, 40);
    let light_buf = render_shell(&mut light, 140, 40);

    let dark_r0 = dark_buf.cell((0, 0)).unwrap().bg;
    let light_r0 = light_buf.cell((0, 0)).unwrap().bg;
    assert_eq!(
        dark_r0,
        Color::Rgb(
            dark_tokens.bg_rail.0,
            dark_tokens.bg_rail.1,
            dark_tokens.bg_rail.2
        )
    );
    assert_eq!(
        light_r0,
        Color::Rgb(
            light_tokens.bg_rail.0,
            light_tokens.bg_rail.1,
            light_tokens.bg_rail.2
        )
    );
    assert_ne!(dark_r0, light_r0);

    let mut ansi = build_populated_shell(
        PageViewMode::Dashboard,
        PresetKind::Project,
        TuiTheme::new(ThemeMode::Dark, ColorDepth::Ansi256),
    );
    let ansi_buf = render_shell(&mut ansi, 140, 40);
    assert!(
        ansi_buf
            .content()
            .iter()
            .all(|cell| !matches!(cell.fg, Color::Rgb(..)) && !matches!(cell.bg, Color::Rgb(..)))
    );
    assert!(
        ansi_buf.content().iter().any(
            |cell| matches!(cell.fg, Color::Indexed(_)) || matches!(cell.bg, Color::Indexed(_))
        )
    );

    let mut mono = build_populated_shell(
        PageViewMode::Freeform,
        PresetKind::Project,
        TuiTheme::new(ThemeMode::Dark, ColorDepth::Mono),
    );
    mono.set_unicode(false);
    let mono_buf = render_shell(&mut mono, 140, 40);
    assert!(
        mono_buf
            .content()
            .iter()
            .all(|cell| matches!(cell.fg, Color::Reset) && matches!(cell.bg, Color::Reset))
    );
    assert!(
        mono_buf
            .content()
            .iter()
            .any(|cell| cell.modifier.contains(Modifier::REVERSED))
    );
    let mono_txt = buffer_text(&mono_buf);
    assert!(mono_txt.contains("+-"));
    assert!(mono_txt.contains("\\ "));
    assert!(mono_txt.contains("br:"));
    assert!(!mono_txt.contains('╭') && !mono_txt.contains('┏'));
}

#[test]
fn golden_chrome_cjk_truncation_and_inline_rename_error_row() {
    let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
    let mut shell = build_populated_shell(PageViewMode::Freeform, PresetKind::Project, theme);
    assert_eq!(shell.chrome.desired_height(), 2);

    assert!(shell.chrome.start_rename(ChromeRenameTarget::Workspace(0)));
    let len = shell.chrome.rename.as_ref().unwrap().buffer.chars().count();
    for _ in 0..len {
        shell.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    }
    assert!(shell.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    assert_eq!(shell.chrome.desired_height(), 2);
    let err_buf = render_shell(&mut shell, 100, 24);
    let rows = buffer_rows(&err_buf);
    assert!(rows[0].contains("Name cannot be empty"));
    assert!(!rows[2].contains("Name cannot be empty"));
    assert!(shell.chrome_hits.rename_cursor_pos.is_some());

    for ch in "docs".chars() {
        shell.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    shell.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(shell.chrome.desired_height(), 2);
    let dup_buf = render_shell(&mut shell, 100, 24);
    assert!(buffer_rows(&dup_buf)[0].contains("Duplicate name: docs"));

    shell.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(shell.chrome.desired_height(), 2);

    shell.chrome.workspaces[0].label = "超级无敌超长中文工作区名称测试溢出边界".into();
    let narrow_buf = render_shell(&mut shell, 80, 24);
    for (row_idx, row) in buffer_rows(&narrow_buf).iter().take(2).enumerate() {
        assert!(
            UnicodeWidthStr::width(row.as_str()) <= 80,
            "chrome row {row_idx} overflowed 80 cols"
        );
    }
}

#[test]
fn golden_projection_roundtrip_hot_cwd_and_tui_state_integration() {
    let mut proj = SynergyViewProjection::default();
    proj.set_mode(PageViewMode::Dashboard);
    proj.set_preset(PresetKind::Review);
    proj.set_agent_graph(mixed_agent_graph());
    proj.set_remote_hosts(sample_hosts()).unwrap();
    proj.set_recovery_snapshot(Some(sample_recovery())).unwrap();
    assert!(proj.set_active_cwd("/repo/alpha").unwrap());
    assert!(!proj.set_active_cwd("/repo/alpha").unwrap());
    assert_eq!(proj.hot_cwd_preview.as_deref(), Some("/repo/alpha"));
    assert_eq!(proj.disconnected_hosts().len(), 1);
    proj.validate().unwrap();

    let encoded = serde_json::to_string(&proj).unwrap();
    let decoded: SynergyViewProjection = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, proj);

    assert!(matches!(
        proj.set_active_cwd("/repo/\x1b[31m"),
        Err(ViewModelError::ControlCharacter {
            field: "active_cwd"
        })
    ));

    let mut state = TuiState::default();
    state.apply_synergy_projection(&decoded);
    assert_eq!(state.synergy_shell().mode(), PageViewMode::Dashboard);
    assert_eq!(state.synergy_shell().preset_kind(), PresetKind::Review);
    assert_eq!(state.synergy_shell().hot_cwd_preview(), Some("/repo/alpha"));

    state.open_project_tab("gpu-lab");
    state.sync_synergy_chrome();
    assert!(state.synergy_shell().chrome.workspaces.len() >= 2);
    state.push_message(MessageRole::User, "hello synergy");
    assert_eq!(
        state.synergy_shell_mut().take_hot_cwd_preview().as_deref(),
        Some("/repo/alpha")
    );
    assert!(state.synergy_shell().hot_cwd_preview().is_none());

    state.subtab_add_in_place(Some("wt-1".into()));
    state.set_workspace_tab(TabId::Goal);
    let txt = buffer_text(&render_state(&mut state, 140, 40));
    assert!(txt.contains("[PRESET:goal]"), "{txt}");
    assert!(txt.contains("gpu-lab"), "{txt}");
    assert!(txt.contains("SSH gpu-01 reconnecting"), "{txt}");
    assert!(
        !txt.contains("█████"),
        "5-row block ASCII banner must stay removed"
    );
}

#[test]
fn golden_zero_panic_across_tiny_empty_and_wide_buffers_and_mode_click() {
    let mut shell = build_populated_shell(
        PageViewMode::Freeform,
        PresetKind::Project,
        TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor),
    );
    for (w, h) in [
        (0, 0),
        (1, 1),
        (2, 1),
        (5, 2),
        (10, 3),
        (20, 4),
        (40, 10),
        (80, 24),
        (140, 40),
        (220, 60),
    ] {
        let mut buf = Buffer::empty(Rect::new(0, 0, w, h));
        shell.render_to_buffer(Rect::new(0, 0, w, h), &mut buf);
    }

    let _ = render_shell(&mut shell, 140, 40);
    let chip = shell
        .chrome_hits
        .find(zenpi::tui::chrome::ChromeHitTarget::ModeChip)
        .expect("mode chip hitbox present");
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: chip.col,
        row: chip.row,
        modifiers: KeyModifiers::NONE,
    };
    let up = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: chip.col,
        row: chip.row,
        modifiers: KeyModifiers::NONE,
    };
    assert!(!shell.handle_mouse(down));
    assert!(!shell.chrome.drag.is_dragging());
    assert!(shell.handle_mouse(up));
    assert_eq!(shell.mode(), PageViewMode::Preset);

    let _ = render_shell(&mut shell, 140, 40);
    let slot_count_before = shell.bento.live_slot_ids().len();
    assert_eq!(shell.cycle_mode(), PageViewMode::Dashboard);
    assert_eq!(shell.cycle_mode(), PageViewMode::Freeform);
    assert_eq!(shell.bento.live_slot_ids().len(), slot_count_before);

    // vendor/crossterm compatibility: key paste/CJK/escape + slash palette inside default TuiState.
    let mut state = TuiState::default();
    let _ = state.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
    let _ = state.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
    let txt = buffer_text(&render_state(&mut state, 100, 30));
    assert!(
        txt.contains("Commands"),
        "command palette overlay must render in default live TUI:\n{txt}"
    );
}
