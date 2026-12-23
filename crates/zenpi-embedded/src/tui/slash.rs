//! Slash command dispatch, approval response routing, and bounded transcript
//! formatters for the v4 TUI (`ZPT-009`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::approval::{
    ApprovalCoordinator, ApprovalDecision, ApprovalError, ApprovalMode, ApprovalResponse,
};
use crate::core::{Agent, AgentPhase};
use crate::project_workspace::OwnerControl;
use crate::protocol::TreeAction;
use crate::slash::{
    self, LayoutAction, PaneAction, ProjectAction, SessionAction, SlashCommand, WorktreeAction,
};
use crate::synergy::bento::{LayoutModel, PageViewMode};
use crate::tui::app::{MAX_MESSAGE_BYTES, MessageRole, TuiState};
use crate::tui::host::{bind_agent_to_active_project, reload_state_from_agent};
use crate::tui::loop_ops::refresh_session_list;
use crate::tui::workspace::{SubTabKind, inline_token, truncate_bytes};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashDispatchAction {
    Continue,
    Interrupt,
    Quit,
}

fn push_view_json(
    state: &mut TuiState,
    label: &str,
    err_prefix: &str,
    res: Result<serde_json::Value, impl std::fmt::Display>,
) {
    match res {
        Ok(data) => state.push_message(
            MessageRole::System,
            format!("{label}:\n{}", bounded_display(&data.to_string())),
        ),
        Err(err) => state.push_message(MessageRole::Error, format!("{err_prefix}: {err}")),
    }
}

fn push_ok_err(state: &mut TuiState, ok: bool, ok_msg: String, err_msg: String) {
    state.push_message(
        if ok {
            MessageRole::System
        } else {
            MessageRole::Error
        },
        if ok { ok_msg } else { err_msg },
    );
}

/// Find the coordinator currently holding `request_id` for `project`.
pub(crate) fn coordinator_holding(
    approvals: &BTreeMap<String, OwnerControl>,
    project: &str,
    request_id: &str,
) -> Option<ApprovalCoordinator> {
    approvals
        .values()
        .filter(|c| c.project == project)
        .filter_map(|c| c.approval.as_ref())
        .find(|coord| coord.is_pending(request_id))
        .cloned()
}

/// Answer one pending approval request against the owning [`ApprovalCoordinator`].
pub fn respond_tui_approval(
    state: &mut TuiState,
    coordinator: &ApprovalCoordinator,
    owner_project: Option<&str>,
    identity: (&str, &str, &str, &str),
    choice: (bool, bool),
) -> Result<(), ApprovalError> {
    let (project, request_id, turn_id, call_id) = identity;
    let (allow, remember) = choice;
    if owner_project != Some(project) || state.active_project() != project {
        return Err(ApprovalError::Invalid(
            "Approval belongs to another project".into(),
        ));
    }
    let valid = state.project_approvals.get(project).is_some_and(|reqs| {
        reqs.iter()
            .any(|r| r.request_id == request_id && r.turn_id == turn_id && r.call_id == call_id)
    });
    if !valid || !coordinator.is_pending(request_id) {
        return Err(ApprovalError::UnknownRequest);
    }
    let message = state
        .last_approval_feedback
        .take()
        .filter(|(id, _)| id == request_id)
        .map(|(_, s)| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    coordinator.respond(ApprovalResponse {
        request_id: request_id.into(),
        decision: if allow {
            ApprovalDecision::Allow
        } else {
            ApprovalDecision::Deny
        },
        remember,
        message,
    })?;
    state.retire_approval(request_id);
    state.push_message(
        MessageRole::System,
        format!(
            "Approval decision submitted: {}{}",
            if allow { "allow" } else { "deny" },
            if remember { " · remember" } else { " once" }
        ),
    );
    Ok(())
}

/// Shared typed branch controls. Browse/select never dispatch a provider job.
pub fn dispatch_tree_input(state: &mut TuiState, agent: Option<&mut Agent>, input: &str) -> bool {
    if slash::tree_control(input).is_none() {
        return false;
    }
    let result = if state.is_busy() {
        Err("tree control requires an idle project".into())
    } else if let Some(agent) = agent {
        crate::slash_actions::tree_control_request(
            agent.session().session_id(),
            "tui-tree-control",
            input,
        )
        .and_then(|req| agent.tree_request(req.expect("recognized tree control"), &|| false))
        .map_err(|e| e.to_string())
        .map(|value| {
            if matches!(
                slash::tree_control(input),
                Some(Ok(TreeAction::Select { .. }))
            ) {
                reload_state_from_agent(state, agent);
            }
            state.refresh_session_snapshot(agent.session());
            state.push_message(MessageRole::System, format_tree_projection(&value));
        })
    } else {
        Err("tree control requires an idle owner".into())
    };
    if let Err(err) = result {
        state.push_message(MessageRole::Error, err);
        state.set_rejected_input(input);
    }
    true
}

/// Handle `/reasoning` through the actual Agent setter.
pub fn dispatch_reasoning_input(
    state: &mut TuiState,
    agent: Option<&mut Agent>,
    input: &str,
) -> bool {
    match slash::parse(input) {
        Ok(Some(SlashCommand::Reasoning { level })) => {
            if !apply_reasoning(state, agent, level) {
                state.set_rejected_input(input);
            }
            true
        }
        Err(
            error @ slash::SlashError::UnexpectedArgument {
                command: "reasoning",
            },
        ) => {
            state.push_message(MessageRole::Error, error.to_string());
            state.set_rejected_input(input);
            true
        }
        _ => false,
    }
}

fn apply_reasoning(state: &mut TuiState, agent: Option<&mut Agent>, level: Option<String>) -> bool {
    let result = if state.is_busy() {
        Err("reasoning selection requires an idle project".to_owned())
    } else if let Some(agent) = agent {
        if let Some(effort) = level {
            agent
                .set_reasoning_effort((effort != "default").then_some(effort))
                .map_err(|e| e.to_string())
                .map(|()| {
                    state.refresh_transcript_status(agent);
                    state.push_message(
                        MessageRole::System,
                        format!(
                            "reasoning selected: {}",
                            agent.reasoning_effort().unwrap_or("provider default")
                        ),
                    );
                })
        } else {
            state
                .update_model_catalog(agent)
                .map_err(|e| e.to_string())
                .and_then(|()| {
                    if state.reasoning_choices().is_empty() {
                        Err(
                            "Reasoning selection unavailable: this backend has no model registry"
                                .to_owned(),
                        )
                    } else {
                        state.set_input("/reasoning ");
                        Ok(())
                    }
                })
        }
    } else {
        Err("reasoning selection requires an idle project".to_owned())
    };
    match result {
        Ok(()) => true,
        Err(error) => {
            state.push_message(MessageRole::Error, error);
            false
        }
    }
}

/// Execute the local transport-independent part of an active slash command.
pub fn dispatch_slash_command(
    command: SlashCommand,
    state: &mut TuiState,
    mut agent: Option<&mut Agent>,
) -> SlashDispatchAction {
    match command {
        SlashCommand::Project { action } => {
            dispatch_project_command(state, agent.as_deref_mut(), action)
        }
        SlashCommand::Yolo { enabled } => match agent.as_deref_mut() {
            Some(ag) => {
                let on = enabled.unwrap_or(
                    ag.configured_approval_policy().unwrap_or_default().mode != ApprovalMode::Never,
                );
                let mode = if on {
                    ApprovalMode::Never
                } else {
                    ApprovalMode::ReadOnly
                };
                let mut policy = ag.configured_approval_policy().unwrap_or_default();
                policy.mode = mode;
                ag.set_approval_policy(policy);
                state.set_project_approval_mode(mode);
                state.set_auto_approve(on);
                state.push_message(
                    MessageRole::System,
                    format!("yolo {}", if on { "on" } else { "off" }),
                );
            }
            None => state.push_message(MessageRole::Error, "yolo requires an idle owner"),
        },
        SlashCommand::Approval { mode: None } => match agent.as_deref_mut() {
            Some(ag) => {
                let mode = ag.configured_approval_policy().unwrap_or_default().mode;
                state.push_message(
                    MessageRole::System,
                    format!(
                        "approval mode: {}",
                        crate::headless::approval_mode_label(mode)
                    ),
                );
            }
            None => state.push_message(MessageRole::Error, "approval requires an idle owner"),
        },
        SlashCommand::Approval { mode: Some(mode) } => {
            let mode = mode.to_ascii_lowercase();
            let chosen = match mode.as_str() {
                "ask" => Some(ApprovalMode::ReadOnly),
                "always" => Some(ApprovalMode::Always),
                "never" => Some(ApprovalMode::Never),
                _ => None,
            };
            match (chosen, agent.as_deref_mut()) {
                (None, _) => state.push_message(
                    MessageRole::Error,
                    "approval mode must be ask, always, or never",
                ),
                (Some(chosen), Some(ag)) => {
                    let mut policy = ag.configured_approval_policy().unwrap_or_default();
                    policy.mode = chosen;
                    ag.set_approval_policy(policy);
                    state.set_project_approval_mode(chosen);
                    state.push_message(MessageRole::System, format!("approval mode: {mode}"));
                }
                (Some(_), None) => {
                    state.push_message(MessageRole::Error, "approval requires an idle owner")
                }
            }
        }
        SlashCommand::Reasoning { level } => {
            apply_reasoning(state, agent.as_deref_mut(), level);
        }
        SlashCommand::Help { topic } => {
            let text = if topic.as_deref() == Some("input") {
                Some("Input: Enter sends; Ctrl-J/Shift-Enter newline; Ctrl-W deletes word; Ctrl-R history search; Ctrl-G external editor; Ctrl-B/F6 Navigate/Resize/Copy mode; Ctrl-T Go-to Folder; Alt-P Go-to Navigator; Alt-T Trajectory; Alt-A Approvals; Alt-R Reasoning; Ctrl-O Tool logs; Alt-C Copy reply.".into())
            } else {
                slash::help(topic.as_deref())
            };
            match text {
                Some(h) => state.push_message(MessageRole::System, h),
                None => state.push_message(
                    MessageRole::Error,
                    "unknown help topic; type /help for available commands",
                ),
            }
        }
        SlashCommand::Model { name } => match (name, agent.as_deref_mut()) {
            (Some(name), Some(ag)) => match ag.set_model(Some(name.clone())) {
                Ok(()) => {
                    state.refresh_transcript_status(ag);
                    if let Err(err) = state.update_model_catalog(ag) {
                        state.push_message(
                            MessageRole::Error,
                            format!("model catalog refresh failed: {err}"),
                        );
                    }
                    state.push_message(
                        MessageRole::System,
                        format!("model selected: {}", inline_token(&name, 160)),
                    );
                }
                Err(err) => {
                    state.push_message(MessageRole::Error, format!("model change failed: {err}"))
                }
            },
            (Some(name), None) => state.push_message(
                MessageRole::System,
                format!("model selected: {}", inline_token(&name, 160)),
            ),
            (None, Some(ag)) => match state.update_model_catalog(ag) {
                Ok(()) if !state.model_catalog.entries.is_empty() => state.set_input("/model "),
                Ok(()) => state.push_message(
                    MessageRole::Error,
                    "Model selection unavailable: this backend has no model registry",
                ),
                Err(err) => state.push_message(MessageRole::Error, err.to_string()),
            },
            (None, None) => state.push_message(
                MessageRole::Error,
                "model selection requires an idle project",
            ),
        },
        SlashCommand::Models => match agent.as_deref().map(crate::slash_actions::models_value) {
            Some(Ok(v)) => state.push_message(
                MessageRole::System,
                format!(
                    "models:\n{}",
                    bounded_display(&serde_json::to_string_pretty(&v).unwrap_or_default())
                ),
            ),
            Some(Err(err)) => state.push_message(MessageRole::Error, err.to_string()),
            None => state.push_message(
                MessageRole::Error,
                "model catalogue requires an idle project",
            ),
        },
        SlashCommand::Doctor => push_view_json(
            state,
            "doctor",
            "doctor failed",
            crate::config::doctor_value(None),
        ),
        SlashCommand::Status => {
            let msg = agent
                .as_deref()
                .map(format_agent_status)
                .unwrap_or_else(|| {
                    "status: agent host is busy; no model request was submitted".into()
                });
            state.push_message(MessageRole::System, msg);
        }
        SlashCommand::History { limit } => state.push_message(
            MessageRole::System,
            format_history(agent.as_deref(), state, limit),
        ),
        SlashCommand::Resources { path } => match crate::headless::collect_resource_snapshot_at(
            path.as_deref(),
            &state.project_cwd(),
        ) {
            Ok(snap) => state.push_message(MessageRole::System, format_resource_summary(&snap)),
            Err(err) => state.push_message(
                MessageRole::Error,
                format!("resource collection failed: {err}"),
            ),
        },
        SlashCommand::Layout { action } => dispatch_layout_command(state, action),
        SlashCommand::Pane { action } => dispatch_pane_command(state, action),
        SlashCommand::Dashboard => {
            state.shell.switch_mode(PageViewMode::Dashboard);
            state.set_status("Dashboard");
            state.push_message(MessageRole::System, "switched to Headless Agent Dashboard");
        }
        SlashCommand::Ssh { .. } => {
            let hosts = state.shell.remote_hosts();
            if hosts.is_empty() {
                state.push_message(
                    MessageRole::System,
                    "ssh: no remote hosts connected (use /project open ssh:<host>:<path>)",
                );
            } else {
                let lines: Vec<_> = hosts
                    .iter()
                    .map(|h| {
                        format!(
                            "{} ({}@{}:{}) {:?}",
                            h.alias, h.user, h.host, h.port, h.phase
                        )
                    })
                    .collect();
                state.push_message(
                    MessageRole::System,
                    format!("ssh hosts:\n{}", lines.join("\n")),
                );
            }
        }
        SlashCommand::Clear => {
            state.clear_messages();
            state.set_status("Ready");
        }
        SlashCommand::Trajectory => match agent.as_deref() {
            Some(ag) => match ag.selected_history() {
                Ok(history) => state.open_trajectory_viewer_with_turns(history),
                Err(err) => {
                    state.push_message(MessageRole::Error, format!("trajectory failed: {err}"))
                }
            },
            None => {
                state.open_trajectory_viewer();
                state.push_effect(crate::tui::app::TuiEffect::RefreshTrajectory);
            }
        },
        SlashCommand::Cancel => {
            state.set_status("Interrupt requested");
            return SlashDispatchAction::Interrupt;
        }
        SlashCommand::Exit => return SlashDispatchAction::Quit,
        SlashCommand::Session { action } => {
            dispatch_session_command(state, agent.as_deref_mut(), action)
        }
        SlashCommand::Recovery { action } => match agent.as_deref_mut() {
            Some(ag) => {
                let res = crate::headless::recovery_view(ag, &action);
                if res.is_ok() {
                    state.refresh_session_snapshot(ag.session());
                }
                push_view_json(state, "recovery", "recovery failed", res);
            }
            None => state.push_message(
                MessageRole::Error,
                "recovery requires the idle session owner",
            ),
        },
        SlashCommand::Mailbox { action } => match agent.as_deref_mut() {
            Some(ag) => match crate::headless::mailbox_slash_view(ag, &action) {
                Ok(data) => {
                    let correlated = data["messages"].as_array().is_some_and(|msgs| {
                        msgs.iter().any(|entry| {
                            entry["message"]["payload"]
                                .get("in_reply_to")
                                .and_then(|v| v.as_str())
                                .is_some()
                        })
                    });
                    let header = if correlated {
                        "mailbox (correlated result received)"
                    } else {
                        "mailbox"
                    };
                    state.push_message(
                        MessageRole::System,
                        format!("{header}:\n{}", bounded_display(&data.to_string())),
                    );
                }
                Err(err) => {
                    state.push_message(MessageRole::Error, format!("mailbox failed: {err}"))
                }
            },
            None => state.push_message(
                MessageRole::Error,
                "mailbox command requires the session owner",
            ),
        },
        SlashCommand::Resume { sequence } => match agent.as_deref_mut() {
            Some(ag) => {
                let res = crate::headless::resume_session_view(ag, sequence);
                if res.is_ok() {
                    if sequence.is_none() {
                        reload_state_from_agent(state, ag);
                    }
                    state.refresh_session_snapshot(ag.session());
                }
                push_view_json(state, "resume", "resume failed", res);
            }
            None => state.push_message(
                MessageRole::Error,
                "session replay is unavailable while the agent is busy",
            ),
        },
        SlashCommand::Compact => match agent.as_deref_mut() {
            Some(ag) => push_view_json(
                state,
                "compact",
                "compact failed",
                crate::headless::compact_context_view(ag),
            ),
            None => state.push_message(
                MessageRole::Error,
                "context compaction is unavailable while the agent is busy",
            ),
        },
        SlashCommand::Diff { path } => {
            let root = state
                .project_metadata(state.active_project())
                .filter(|m| !m.cwd.trim().is_empty())
                .map(|m| PathBuf::from(&m.cwd))
                .or_else(|| {
                    agent
                        .as_deref()
                        .and_then(|a| a.attachment_workspace_root())
                        .map(std::path::Path::to_path_buf)
                });
            match root
                .ok_or_else(|| "diff requires a selected project workspace".to_owned())
                .and_then(|r| {
                    crate::slash_actions::diff_value_at(&r, path.as_deref())
                        .map_err(|e| e.to_string())
                }) {
                Ok(data) => state.push_message(MessageRole::System, format_diff_view(&data)),
                Err(err) => state.push_message(MessageRole::Error, format!("diff failed: {err}")),
            }
        }
        SlashCommand::Attach { path } => match agent.as_deref_mut() {
            Some(ag) => push_view_json(
                state,
                "attachment staged",
                "attachment failed",
                crate::slash_actions::attach_value(ag, &path),
            ),
            None => state.push_message(
                MessageRole::Error,
                "attachment staging is unavailable while the agent is busy",
            ),
        },
        SlashCommand::Approve { id, decision } => match agent {
            Some(ag) => push_view_json(
                state,
                "approval resolved",
                "approval failed",
                crate::headless::respond_to_slash_approval(ag, &id, decision),
            ),
            None => state.push_message(
                MessageRole::Error,
                "approval response is unavailable while the agent is busy",
            ),
        },
        SlashCommand::Worktree { action } => dispatch_worktree_command(state, action),
    }
    if !state.is_busy() {
        state.set_status("Ready");
    }
    SlashDispatchAction::Continue
}

fn dispatch_project_command(
    state: &mut TuiState,
    mut agent: Option<&mut Agent>,
    action: ProjectAction,
) {
    match action {
        ProjectAction::List => state.push_message(
            MessageRole::System,
            format!(
                "projects: {} (active: {})\n{}",
                state.project_tabs().join(", "),
                state.active_project(),
                TuiState::project_navigation_model()
            ),
        ),
        ProjectAction::Open { name } => {
            if let Ok(crate::folder_source::FolderSource::Remote { spec }) =
                crate::folder_source::FolderSource::resolve(&name)
            {
                let ok = state.open_project_tab(name.clone());
                if ok && let Some(idx) = state.project_index(&name) {
                    let key = state.project_tabs()[idx].clone();
                    state
                        .workspace
                        .project_metadata
                        .entry(key)
                        .or_default()
                        .source = Some(format!("ssh:{}", spec.display()));
                }
                push_ok_err(
                    state,
                    ok,
                    format!("remote project: {}", spec.display()),
                    format!("project already exists: {name}"),
                );
            } else {
                let ok = state.open_project_tab(name.clone());
                if ok && let Some(ag) = agent.as_deref_mut() {
                    bind_agent_to_active_project(state, ag);
                }
                push_ok_err(
                    state,
                    ok,
                    format!("project opened: {name}"),
                    format!("project already exists or has an invalid name: {name}"),
                );
            }
        }
        ProjectAction::Select { name } => {
            let ok = state
                .project_index(&name)
                .is_some_and(|i| state.select_project_tab(i));
            if ok && let Some(ag) = agent.as_deref_mut() {
                bind_agent_to_active_project(state, ag);
            }
            push_ok_err(
                state,
                ok,
                format!("project selected: {name}"),
                format!("project not found: {name}"),
            );
        }
        ProjectAction::Close { name } => {
            if name == state.active_project()
                && agent
                    .as_ref()
                    .is_some_and(|a| a.phase() == AgentPhase::Running)
            {
                state.push_message(
                    MessageRole::Error,
                    "Project has running work; wait or cancel it before closing.",
                );
                return;
            }
            let was_active = state.active_project() == name;
            let ok = state.close_project_tab(&name);
            if ok
                && was_active
                && let Some(ag) = agent
            {
                bind_agent_to_active_project(state, ag);
            }
            push_ok_err(
                state,
                ok,
                format!("project closed: {name}"),
                format!("cannot close project: {name}"),
            );
        }
        ProjectAction::Move { name, index } => {
            let ok = state.move_project_tab(&name, index);
            push_ok_err(
                state,
                ok,
                format!("project moved: {name} -> {index}"),
                format!("cannot move project: {name}"),
            );
        }
        ProjectAction::Rename { old, new } => {
            let ok = state.rename_project_tab(&old, new.clone());
            push_ok_err(
                state,
                ok,
                format!("project renamed: {old} -> {new}"),
                format!("cannot rename project: {old}"),
            );
        }
        ProjectAction::Style { name, style } => {
            let ok = state.style_project_tab(&name, &style);
            push_ok_err(
                state,
                ok,
                format!("project style: {name} = {style}"),
                format!("unknown project or style: {name}/{style}"),
            );
        }
    }
}

fn dispatch_session_command(
    state: &mut TuiState,
    mut agent: Option<&mut Agent>,
    action: SessionAction,
) {
    match action {
        SessionAction::New => state.push_message(
            MessageRole::Error,
            "new session requires the asynchronous durable project owner",
        ),
        SessionAction::List => {
            if let Some(owner) = agent.as_deref() {
                refresh_session_list(state, owner.session());
            }
            push_view_json(
                state,
                "sessions",
                "session listing failed",
                crate::headless::session_lifecycle_view(
                    &SessionAction::List,
                    agent.as_deref().map(|a| a.session().path()),
                ),
            );
        }
        SessionAction::Search { query } => {
            let res = agent
                .as_deref()
                .and_then(|a| a.session().path().parent())
                .ok_or_else(|| "session search requires an active session owner".to_owned())
                .and_then(|dir| crate::headless::session_search_view_in(dir, &query));
            push_view_json(state, "session search", "session search failed", res);
        }
        SessionAction::Open { path } => match agent.as_deref_mut() {
            Some(ag) => {
                let res = crate::headless::open_session_path(ag, &path);
                if res.is_ok() {
                    reload_state_from_agent(state, ag);
                }
                push_view_json(state, "session opened", "session open failed", res);
            }
            None => state.push_message(
                MessageRole::Error,
                "session cannot be opened while the agent is busy",
            ),
        },
        SessionAction::ResumeLast => match agent.as_deref_mut() {
            Some(ag) => {
                let res = crate::headless::resume_last_session_view(ag);
                if res.is_ok() {
                    reload_state_from_agent(state, ag);
                }
                push_view_json(state, "session resumed", "session resume-last failed", res);
            }
            None => state.push_message(
                MessageRole::Error,
                "session resume-last requires the session owner",
            ),
        },
        SessionAction::Gc { policy } => match agent.as_deref() {
            Some(ag) => push_view_json(
                state,
                "session gc",
                "session gc failed",
                crate::headless::session_gc_view(ag, &policy),
            ),
            None => state.push_message(
                MessageRole::Error,
                "session gc is unavailable while the agent is busy",
            ),
        },
        other => push_view_json(
            state,
            "session",
            "session failed",
            crate::headless::session_lifecycle_view(
                &other,
                agent.as_deref().map(|a| a.session().path()),
            ),
        ),
    }
}

fn dispatch_worktree_command(state: &mut TuiState, action: WorktreeAction) {
    let msg = match action {
        WorktreeAction::List => {
            let active = state.active_subtab();
            state
                .subtabs()
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let kind = match t.kind {
                        SubTabKind::Main => "main",
                        SubTabKind::Worktree => "worktree",
                        SubTabKind::InPlace => "in-place",
                    };
                    format!(
                        "{}{} [{kind}] {}",
                        if i == active { "*" } else { " " },
                        t.name,
                        t.root
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        WorktreeAction::Add {
            in_place: true,
            name,
        } => {
            if state.subtab_add_in_place(name) {
                "layer-2 tab added (in place)".into()
            } else {
                "cannot add layer-2 tab".into()
            }
        }
        WorktreeAction::Add {
            in_place: false,
            name,
        } => match state.subtab_add_worktree(name) {
            Ok(label) => format!("worktree sub-tab added: {label}"),
            Err(err) => format!("worktree add failed: {err}"),
        },
        WorktreeAction::Select { index } => {
            if state.subtab_select(index) {
                format!("sub-tab selected: {index}")
            } else {
                format!("no such sub-tab: {index}")
            }
        }
        WorktreeAction::Close { index } => {
            if state.subtab_close(index) {
                format!("sub-tab closed: {index}")
            } else {
                format!("cannot close sub-tab: {index}: {}", state.status())
            }
        }
        WorktreeAction::Move { index, target } => {
            if state.subtab_move(index, target) {
                format!("sub-tab moved: {index} -> {target}")
            } else {
                format!("cannot move sub-tab: {index}")
            }
        }
        WorktreeAction::Rename { index, name } => {
            if state.subtab_rename(index, &name) {
                format!("sub-tab renamed: {index} -> {name}")
            } else {
                format!("cannot rename sub-tab: {index}")
            }
        }
        WorktreeAction::Concurrency { index, delta } => {
            if state.subtab_concurrency(index, delta as isize) {
                format!("sub-tab concurrency updated: {index} {delta:+}")
            } else {
                format!("cannot update concurrency: {index}")
            }
        }
    };
    state.push_message(MessageRole::System, msg);
}

fn dispatch_layout_command(state: &mut TuiState, action: LayoutAction) {
    match action {
        LayoutAction::Show { tab } => {
            let target = tab.unwrap_or_else(|| state.workspace_tab());
            let summary = if target == state.workspace_tab() {
                state.workspace_layout_summary()
            } else {
                let model = LayoutModel::new(target);
                let (w, h) = state.workspace_viewport();
                let snap = model.compute(w, h);
                serde_json::json!({ "tab": model.tab, "breakpoint": snap.breakpoint, "visible_panes": snap.visible_panes().map(|p| p.id).collect::<Vec<_>>() })
            };
            state.push_message(
                MessageRole::System,
                format!("layout show:\n{}", bounded_display(&summary.to_string())),
            );
        }
        LayoutAction::Preset { tab } | LayoutAction::Reset { tab } => {
            let is_preset = matches!(action, LayoutAction::Preset { .. });
            let target = tab.unwrap_or_else(|| state.workspace_tab());
            state.set_workspace_tab(target);
            state.reset_workspace_layout();
            state.push_message(
                MessageRole::System,
                format!(
                    "{}: {target}",
                    if is_preset {
                        "layout preset applied"
                    } else {
                        "layout reset"
                    }
                ),
            );
        }
        LayoutAction::Save => {
            state.request_layout_save();
            state.push_message(
                MessageRole::System,
                "layout save requested; preferences will be written at the next checkpoint",
            );
        }
    }
}

fn dispatch_pane_command(state: &mut TuiState, action: PaneAction) {
    match action {
        PaneAction::Show => state.push_message(
            MessageRole::System,
            format!(
                "pane state:\n{}",
                bounded_display(&state.workspace_layout_summary().to_string())
            ),
        ),
        PaneAction::Focus { pane } => {
            let ok = state.focus_workspace_pane(pane);
            push_ok_err(
                state,
                ok,
                format!("pane focused: {pane}"),
                format!("pane unavailable in the active tab: {pane}"),
            );
        }
        PaneAction::Collapse { pane } => {
            let ok = state.set_workspace_pane_collapsed(pane, true);
            push_ok_err(
                state,
                ok,
                format!("pane collapsed: {pane}"),
                format!("pane unavailable in the active tab: {pane}"),
            );
        }
        PaneAction::Expand { pane } => {
            let ok = state.set_workspace_pane_collapsed(pane, false);
            push_ok_err(
                state,
                ok,
                format!("pane expanded: {pane}"),
                format!("pane unavailable in the active tab: {pane}"),
            );
        }
        PaneAction::Toggle { pane } => match state.toggle_workspace_pane(pane) {
            Some(c) => state.push_message(
                MessageRole::System,
                format!("pane {}: {pane}", if c { "collapsed" } else { "expanded" }),
            ),
            None => state.push_message(
                MessageRole::Error,
                format!("pane unavailable in the active tab: {pane}"),
            ),
        },
    }
}

pub(crate) fn format_tree_projection(value: &serde_json::Value) -> String {
    let page = value.get("tree").unwrap_or(value);
    let mut lines = vec![format!(
        "Tree · {} entries",
        page["total"].as_u64().unwrap_or(0)
    )];
    for node in page["nodes"].as_array().into_iter().flatten() {
        lines.push(format!(
            "{} · {}",
            node["entry"]["role"].as_str().unwrap_or("entry"),
            node["annotation"]["name"].as_str().unwrap_or("")
        ));
        lines.push(node["entry"]["id"].as_str().unwrap_or("").to_owned());
    }
    lines.push("Active leaf:".into());
    lines.push(
        value
            .get("active_leaf")
            .unwrap_or(&page["active_leaf"])
            .as_str()
            .unwrap_or("root")
            .into(),
    );
    lines.join("\n")
}

pub(crate) fn format_output_projection(value: &serde_json::Value) -> String {
    value["text"].as_str().map_or_else(
        || format!("Output cleanup removed {} artifact(s)", value["removed"]),
        |text| {
            format!(
                "Output {} · {} bytes {}..{}\n\n```text\n{text}\n```",
                value["artifact_id"].as_str().unwrap_or(""),
                value["stream"].as_str().unwrap_or(""),
                value["raw_start"],
                value["raw_end"]
            )
        },
    )
}

pub(crate) fn format_resource_view(value: &serde_json::Value) -> String {
    if !value["resources"].is_object() {
        return bounded_display(&serde_json::to_string_pretty(value).unwrap_or_default());
    }
    let mut text = String::from("Resource sources (full paths):\n");
    for kind in ["skills", "templates"] {
        for entry in value["resources"][kind]
            .as_array()
            .into_iter()
            .flatten()
            .take(16)
        {
            if let Some(source) = entry["source"].as_str() {
                text.push_str(&format!(
                    "{kind}: {} · {}\n",
                    serde_json::to_string(source).unwrap_or_default(),
                    entry["source_hash"].as_str().unwrap_or("")
                ));
            }
        }
    }
    text.push('\n');
    text.push_str(&serde_json::to_string_pretty(value).unwrap_or_default());
    if text.len() > MAX_MESSAGE_BYTES {
        const NOTICE: &str = "\n[resource detail truncated; source index above]";
        text.truncate(truncate_bytes(&text, MAX_MESSAGE_BYTES - NOTICE.len()).len());
        text.push_str(NOTICE);
    }
    text
}

pub(crate) fn bounded_display(value: &str) -> String {
    inline_token(value, 512)
}

fn format_agent_status(agent: &Agent) -> String {
    let snap = agent.snapshot();
    format!(
        "phase={:?} backend={} model={} active_turn={} session_turns={}",
        snap.phase,
        inline_token(&snap.backend, 96),
        snap.model
            .as_deref()
            .map(|v| inline_token(v, 160))
            .unwrap_or_else(|| "<provider default>".into()),
        snap.active_turn_id
            .as_deref()
            .map(|v| inline_token(v, 96))
            .unwrap_or_else(|| "<none>".into()),
        snap.session.turn_count,
    )
}

fn format_history(agent: Option<&Agent>, state: &TuiState, limit: Option<usize>) -> String {
    let limit = limit.unwrap_or(20).clamp(1, 128);
    if let Some(ag) = agent {
        let turns = match ag.selected_history() {
            Ok(t) => t,
            Err(err) => return format!("history unavailable: {err}"),
        };
        if turns.is_empty() {
            return "history: empty".into();
        }
        let start = turns.len().saturating_sub(limit);
        return turns[start..]
            .iter()
            .map(|t| {
                format!(
                    "{} {}: {}",
                    inline_token(&t.id, 96),
                    format!("{:?}", t.role).to_ascii_lowercase(),
                    bounded_display(&t.content)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    let msgs: Vec<_> = state.messages.iter().rev().take(limit).collect();
    if msgs.is_empty() {
        "history: empty".into()
    } else {
        msgs.into_iter()
            .rev()
            .map(|m| format!("{}: {}", m.role.label(), bounded_display(&m.text)))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn format_diff_view(value: &serde_json::Value) -> String {
    let (path, changed, truncated) = (
        value["path"].as_str().unwrap_or("."),
        value["changed"].as_bool().unwrap_or(false),
        value["truncated"].as_bool().unwrap_or(false),
    );
    let mut rendered = format!(
        "diff {} changed={changed} truncated={truncated}",
        bounded_display(path)
    );
    if let Some(s) = value["status"].as_str().filter(|s| !s.is_empty()) {
        rendered.push_str("\nstatus: ");
        rendered.push_str(s);
    }
    if let Some(d) = value["diff"].as_str().filter(|d| !d.is_empty()) {
        rendered.push('\n');
        rendered.push_str(d);
    }
    rendered
}

fn format_resource_summary(snap: &crate::resources::ResourceSnapshot) -> String {
    format!(
        "resources: files={} dirs={} bytes={} truncated={} processes={}",
        snap.workspace.files,
        snap.workspace.directories,
        snap.workspace.bytes,
        snap.workspace.truncated,
        snap.processes.total
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_synergy_command_fails_deterministically_and_dashboard_switches_mode() {
        assert_eq!(
            slash::parse("/synergy off").unwrap_err(),
            slash::SlashError::RetiredCommand("synergy")
        );
        let mut state = TuiState::default();
        let cmd = slash::parse("/dashboard").unwrap().unwrap();
        assert_eq!(
            dispatch_slash_command(cmd, &mut state, None),
            SlashDispatchAction::Continue
        );
        assert_eq!(state.shell.mode(), PageViewMode::Dashboard);
        assert_eq!(
            slash::parse("/dag").unwrap().unwrap(),
            SlashCommand::Dashboard
        );
    }

    #[test]
    fn resource_source_index_precedes_oversize_unicode_descriptions() {
        let source = format!("/{}/工作/SKILL.md", "long space/".repeat(40));
        let value = serde_json::json!({"resources":{"skills":[
            {"source":"/first/SKILL.md","description":"界".repeat(MAX_MESSAGE_BYTES)},
            {"source":source,"source_hash":"abc"}
        ]}});
        let formatted = format_resource_view(&value);
        assert!(formatted.len() <= MAX_MESSAGE_BYTES);
        assert!(formatted.contains(&source));
        assert!(formatted.ends_with("[resource detail truncated; source index above]"));
    }
}
