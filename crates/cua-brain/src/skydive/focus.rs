//! Single-app / single-window focus engine, opaque session-bound window tokens,
//! constant-resolution aspect-preserving letterbox rendering & inverse mapping,
//! same-PID popup/dialog following, pause-on-loss state machine, and standard
//! `window_query` / `focus_app` / `bind_target_window` Skydive tools.
//!
//! Aligned with `SETTINGS_IA_REDESIGN_63A.md` §4.5,
//! `donors/lucky-skydive/Sources/Skydive/Session/MacAppFocusController.swift`,
//! and `donors/cua/libs/cua-driver/rust/crates/platform-windows/src/wgc/live.rs`:
//! - Three capture scopes: `desktop`, `app`, `window`.
//! - Session tokens are opaque UUIDs backed by an in-memory runtime registry;
//!   reusable raw Win32 HWNDs are NEVER persisted or serialized into tool outputs.
//! - Single-window frames are letterboxed into constant even dimensions so the
//!   H.264 stream stays stable across resizes; clicks outside `content_rect`
//!   (in black bars) are refused before reaching E1.
//! - Same-PID owned popups/dialogs are automatically followed and reverted when
//!   dismissed.
//! - When the target window closes, minimizes, hides/cloaks, or loses permission,
//!   capture & input immediately pause and report the loss reason — NEVER falling
//!   back silently to full-desktop capture or injection.

use std::collections::HashMap;
use std::sync::Arc;

use divekit_contract::{ContentRect, CoordMapper, Rect};
use image::{Rgba, RgbaImage, imageops::FilterType};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::session::SessionFuture;
use super::tools::{SkydiveToolCallRequest, SkydiveToolExecOutcome, SkydiveToolExecutor};

/// Capture & input scope (`SETTINGS_IA_REDESIGN_63A.md` §4.5).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum FocusScope {
    #[default]
    Desktop,
    App {
        app_id: String,
    },
    Window {
        token: WindowFocusToken,
    },
}

impl FocusScope {
    #[must_use]
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::App { .. } => "app",
            Self::Window { .. } => "window",
        }
    }

    #[must_use]
    pub const fn is_focused(&self) -> bool {
        !matches!(self, Self::Desktop)
    }
}

/// Session-scoped opaque window token. Never serializes a raw OS HWND so
/// recycled handles can never survive across sessions or leak onto disk.
/// Live in-process tokens carry a non-serialized `runtime_handle` so passing a
/// freshly selected live token into [`FocusScope::Window`] preserves its trusted
/// session binding without persisting HWNDs (`B3-F2`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowFocusToken {
    pub session_token: String,
    pub process_name: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_class: Option<String>,
    pub title: String,
    pub bounds: Rect,
    #[serde(skip)]
    runtime_handle: Option<(usize, u32)>,
}

impl WindowFocusToken {
    /// Construct an unbound token for a configured window that is currently closed/missing
    /// so `FocusScope::Window` pauses cleanly instead of expanding to `App` or `Desktop`.
    #[must_use]
    pub fn unbound(
        session_token: impl Into<String>,
        process_name: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        Self {
            session_token: session_token.into(),
            process_name: process_name.into(),
            pid: 0,
            window_class: None,
            title: title.into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            runtime_handle: None,
        }
    }
}

impl WindowFocusToken {
    /// Returns the live in-process `(hwnd, pid)` handle if this token was minted
    /// during the current runtime session. Always `None` after deserialization.
    #[must_use]
    pub const fn runtime_handle(&self) -> Option<(usize, u32)> {
        self.runtime_handle
    }
}

/// Live OS window snapshot used by [`FocusTracker`] and [`RuntimeWindowRegistry`].
/// Raw OS handles (`hwnd`, `owner_hwnd`) are explicitly excluded from serialization.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowDescriptor {
    #[serde(skip)]
    pub hwnd: usize,
    pub pid: u32,
    #[serde(skip)]
    pub owner_hwnd: Option<usize>,
    pub process_name: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_class: Option<String>,
    pub bounds: Rect,
    pub visible: bool,
    pub minimized: bool,
    pub cloaked: bool,
    pub elevated_uipi: bool,
    pub is_popup_or_dialog: bool,
    pub z_order: usize,
}

impl WindowDescriptor {
    /// True when the window is currently capturable and accepts input.
    #[must_use]
    pub fn is_capturable(&self) -> bool {
        self.visible
            && !self.minimized
            && !self.cloaked
            && !self.elevated_uipi
            && self.bounds.width > 0
            && self.bounds.height > 0
    }
}

/// Why a focused app/window or display session paused instead of leaking
/// unauthorized full-desktop frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FocusPauseReason {
    WindowClosed,
    WindowMinimized,
    WindowHiddenOrCloaked,
    PermissionLost,
    AppHasNoVisibleWindows,
    TargetNotBound,
    DisplayDisconnected,
}

impl FocusPauseReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WindowClosed => "window_closed",
            Self::WindowMinimized => "window_minimized",
            Self::WindowHiddenOrCloaked => "window_hidden_or_cloaked",
            Self::PermissionLost => "permission_lost",
            Self::AppHasNoVisibleWindows => "app_has_no_visible_windows",
            Self::TargetNotBound => "target_not_bound",
            Self::DisplayDisconnected => "display_disconnected",
        }
    }
}

/// Outcome of evaluating the current [`FocusScope`] against live windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FocusResolution {
    Desktop,
    Active {
        target: WindowDescriptor,
        token: WindowFocusToken,
        followed_popup: bool,
    },
    Paused {
        reason: FocusPauseReason,
        root_token: Option<WindowFocusToken>,
    },
}

/// In-memory session registry mapping opaque UUID `session_token`s to `(hwnd, pid)`
/// pairs. Never persisted; every lookup validates PID identity to block recycled HWNDs.
#[derive(Clone, Debug, Default)]
pub struct RuntimeWindowRegistry {
    handle_to_token: HashMap<(usize, u32), String>,
    token_to_handle: HashMap<String, (usize, u32)>,
}

impl RuntimeWindowRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Issues or reuses the opaque session token for `(desc.hwnd, desc.pid)`.
    pub fn token_for(&mut self, desc: &WindowDescriptor) -> WindowFocusToken {
        let key = (desc.hwnd, desc.pid);
        let session_token = self
            .handle_to_token
            .entry(key)
            .or_insert_with(|| format!("win_{}", Uuid::new_v4().simple()))
            .clone();
        self.token_to_handle.insert(session_token.clone(), key);
        WindowFocusToken {
            session_token,
            process_name: desc.process_name.clone(),
            pid: desc.pid,
            window_class: desc.window_class.clone(),
            title: desc.title.clone(),
            bounds: desc.bounds,
            runtime_handle: Some(key),
        }
    }

    /// Registers a trusted in-process `(session_token, hwnd, pid)` binding.
    pub fn seed_live_token(&mut self, token: &WindowFocusToken) -> Option<(usize, u32)> {
        let key = token.runtime_handle?;
        if key.0 == 0 || key.1 == 0 {
            return None;
        }
        self.handle_to_token
            .insert(key, token.session_token.clone());
        self.token_to_handle
            .insert(token.session_token.clone(), key);
        Some(key)
    }

    /// Resolves `(hwnd, pid)` for a previously issued `session_token`.
    #[must_use]
    pub fn resolve_handle(&self, session_token: &str) -> Option<(usize, u32)> {
        self.token_to_handle.get(session_token).copied()
    }

    /// Finds the live [`WindowDescriptor`] matching `session_token` ONLY if both
    /// `hwnd` and `pid` still match (guarding against OS HWND recycling).
    #[must_use]
    pub fn resolve_live<'a>(
        &self,
        session_token: &str,
        windows: &'a [WindowDescriptor],
    ) -> Option<&'a WindowDescriptor> {
        let (hwnd, pid) = self.resolve_handle(session_token)?;
        windows
            .iter()
            .find(|w| w.hwnd == hwnd && w.pid == pid && pid != 0)
    }
}

/// Sanitizes untrusted application/window labels before prompt injection
/// (ported from `MacAppFocusController.swift:12-28`).
#[must_use]
pub fn sanitize_prompt_label(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_control() || ch == '\n' || ch == '\r' {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let collapsed = cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('<', "(")
        .replace('>', ")");
    if max_chars == 0 {
        return String::new();
    }
    let char_count = collapsed.chars().count();
    if char_count <= max_chars {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Ranks a window/application against a user/model query
/// (ported from `MacAppFocusController.swift:315-335` and `src/desktop/focus.rs`).
#[must_use]
pub fn match_app_score(query: &str, process_name: &str, title: &str, class: Option<&str>) -> u32 {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return 0;
    }
    let proc_lower = process_name.trim().to_ascii_lowercase();
    let proc_stem = proc_lower.strip_suffix(".exe").unwrap_or(&proc_lower);
    let title_lower = title.trim().to_ascii_lowercase();
    let class_lower = class.map(|c| c.trim().to_ascii_lowercase());

    if proc_lower == needle || proc_stem == needle || title_lower == needle {
        return 100;
    }
    if class_lower.as_deref() == Some(needle.as_str()) {
        return 90;
    }
    if proc_stem.starts_with(&needle) || title_lower.starts_with(&needle) {
        return 80;
    }
    if proc_lower.contains(&needle) || title_lower.contains(&needle) {
        return 70;
    }
    let compact_needle = needle.replace(' ', "");
    if !compact_needle.is_empty()
        && (proc_lower.replace(' ', "").contains(&compact_needle)
            || title_lower.replace(' ', "").contains(&compact_needle))
    {
        return 60;
    }
    0
}

/// Strict executable/application identity check used by [`FocusScope::App`]
/// authorization (`B3-F2`). Matches ONLY process executable basename (or its
/// `.exe`-stripped stem), NEVER window title text so a browser tab titled
/// `"notepad.exe documentation"` can never hijack `app_id = "notepad.exe"`.
#[must_use]
pub fn matches_app_identity(app_id: &str, process_name: &str) -> bool {
    let needle = app_id.trim().to_ascii_lowercase();
    let proc_lower = process_name.trim().to_ascii_lowercase();
    if needle.is_empty() || proc_lower.is_empty() {
        return false;
    }
    let needle_stem = needle.strip_suffix(".exe").unwrap_or(&needle);
    let proc_stem = proc_lower.strip_suffix(".exe").unwrap_or(&proc_lower);
    proc_lower == needle || proc_stem == needle_stem
}

/// Explicit window authorization constraint applied to token issuance,
/// `focus_app`, and `bind_target_window` (`B3-F2`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedWindowPolicy {
    /// When `Some`, only windows whose executable identity matches an entry are authorized.
    pub allowed_apps: Option<Vec<String>>,
    /// When `Some`, only these live root HWNDs (and their directly owned popups) are authorized.
    #[serde(skip)]
    pub allowed_hwnds: Option<Vec<usize>>,
}

impl AllowedWindowPolicy {
    #[must_use]
    pub fn is_window_allowed(
        &self,
        win: &WindowDescriptor,
        all_windows: &[WindowDescriptor],
    ) -> bool {
        if let Some(ref apps) = self.allowed_apps {
            if !apps
                .iter()
                .any(|allowed| matches_app_identity(allowed, &win.process_name))
            {
                return false;
            }
        }
        if let Some(ref hwnds) = self.allowed_hwnds {
            let direct = hwnds.contains(&win.hwnd);
            let owned = hwnds
                .iter()
                .any(|&root_hwnd| is_owned_by_root(all_windows, win, root_hwnd));
            if !direct && !owned {
                return false;
            }
        }
        true
    }
}

/// Stateful focus tracker handling `desktop` / `app` / `window` scopes,
/// strict owner-chain popup auto-following, authorization allowlist, and
/// fail-closed pause on loss.
#[derive(Clone, Debug, Default)]
pub struct FocusTracker {
    scope: FocusScope,
    registry: RuntimeWindowRegistry,
    allowed_policy: AllowedWindowPolicy,
    root_handle: Option<(usize, u32)>,
    last_pause_reason: Option<FocusPauseReason>,
    active_followed_popup: Option<(usize, u32)>,
    last_active_target: Option<(usize, u32)>,
}

impl FocusTracker {
    #[must_use]
    pub fn new(scope: FocusScope) -> Self {
        let mut registry = RuntimeWindowRegistry::new();
        let root_handle = match &scope {
            FocusScope::Window { token } => registry.seed_live_token(token),
            _ => None,
        };
        Self {
            scope,
            registry,
            allowed_policy: AllowedWindowPolicy::default(),
            root_handle,
            last_pause_reason: None,
            active_followed_popup: None,
            last_active_target: root_handle,
        }
    }

    #[must_use]
    pub fn with_allowed_policy(mut self, policy: AllowedWindowPolicy) -> Self {
        self.allowed_policy = policy;
        self
    }

    pub fn set_allowed_policy(&mut self, policy: AllowedWindowPolicy) {
        self.allowed_policy = policy;
    }

    #[must_use]
    pub fn allowed_policy(&self) -> &AllowedWindowPolicy {
        &self.allowed_policy
    }

    #[must_use]
    pub fn is_window_allowed(
        &self,
        win: &WindowDescriptor,
        all_windows: &[WindowDescriptor],
    ) -> bool {
        self.allowed_policy.is_window_allowed(win, all_windows)
    }

    /// Returns the currently active authorized `(hwnd, pid)` target (root window
    /// or followed owned popup) when focused and unpaused; `None` in desktop scope
    /// or while paused.
    #[must_use]
    pub fn active_target_handle(&self) -> Option<(usize, u32)> {
        if !self.scope.is_focused() || self.last_pause_reason.is_some() {
            return None;
        }
        self.last_active_target
    }

    #[must_use]
    pub fn scope(&self) -> &FocusScope {
        &self.scope
    }

    #[must_use]
    pub fn registry(&self) -> &RuntimeWindowRegistry {
        &self.registry
    }

    pub fn registry_mut(&mut self) -> &mut RuntimeWindowRegistry {
        &mut self.registry
    }

    #[must_use]
    pub fn last_pause_reason(&self) -> Option<FocusPauseReason> {
        self.last_pause_reason
    }

    /// Switches back to desktop scope.
    pub fn set_desktop_scope(&mut self) {
        self.scope = FocusScope::Desktop;
        self.root_handle = None;
        self.last_pause_reason = None;
        self.active_followed_popup = None;
        self.last_active_target = None;
    }

    /// Binds to a stable application executable identity (`FocusScope::App`).
    pub fn bind_app(&mut self, app_id: impl Into<String>) {
        self.scope = FocusScope::App {
            app_id: app_id.into(),
        };
        self.root_handle = None;
        self.last_pause_reason = None;
        self.active_followed_popup = None;
        self.last_active_target = None;
    }

    /// Binds to one specific live window (`FocusScope::Window`), returning its
    /// opaque [`WindowFocusToken`] without exposing its raw HWND.
    pub fn bind_window(&mut self, desc: &WindowDescriptor) -> WindowFocusToken {
        let token = self.registry.token_for(desc);
        self.root_handle = Some((desc.hwnd, desc.pid));
        self.scope = FocusScope::Window {
            token: token.clone(),
        };
        self.last_pause_reason = None;
        self.active_followed_popup = None;
        self.last_active_target = Some((desc.hwnd, desc.pid));
        token
    }

    /// Evaluates the current focus target against `windows`.
    ///
    /// Guarantees:
    /// - Never returns `FocusResolution::Desktop` while in `App` or `Window` scope.
    /// - `FocusScope::App` matches ONLY stable executable process identity (never title).
    /// - Follows visible non-minimized popups ONLY when their `owner_hwnd` chain
    ///   terminates at the bound root window, and reverts when dismissed.
    /// - Immediately pauses with a concrete [`FocusPauseReason`] when the window
    ///   is closed, minimized, hidden/cloaked, unauthorized, or elevated (UIPI).
    pub fn evaluate(&mut self, windows: &[WindowDescriptor]) -> FocusResolution {
        match self.scope.clone() {
            FocusScope::Desktop => {
                self.last_pause_reason = None;
                self.active_followed_popup = None;
                self.last_active_target = None;
                FocusResolution::Desktop
            }
            FocusScope::Window { token } => {
                let target_handle = self
                    .root_handle
                    .or_else(|| self.registry.resolve_handle(&token.session_token))
                    .or_else(|| self.registry.seed_live_token(&token));
                let Some((root_hwnd, root_pid)) = target_handle else {
                    self.last_pause_reason = Some(FocusPauseReason::TargetNotBound);
                    self.last_active_target = None;
                    return FocusResolution::Paused {
                        reason: FocusPauseReason::TargetNotBound,
                        root_token: Some(token),
                    };
                };

                let root = windows
                    .iter()
                    .find(|w| w.hwnd == root_hwnd && w.pid == root_pid && root_pid != 0);

                if let Some(root_win) = root {
                    if !self.allowed_policy.is_window_allowed(root_win, windows) {
                        self.active_followed_popup = None;
                        self.last_active_target = None;
                        self.last_pause_reason = Some(FocusPauseReason::PermissionLost);
                        return FocusResolution::Paused {
                            reason: FocusPauseReason::PermissionLost,
                            root_token: Some(token),
                        };
                    }

                    if let Some(popup) = find_active_owned_popup(windows, root_win) {
                        if popup.elevated_uipi {
                            self.last_pause_reason = Some(FocusPauseReason::PermissionLost);
                            self.last_active_target = None;
                            return FocusResolution::Paused {
                                reason: FocusPauseReason::PermissionLost,
                                root_token: Some(token),
                            };
                        }
                        let popup_token = self.registry.token_for(popup);
                        self.last_pause_reason = None;
                        self.active_followed_popup = Some((popup.hwnd, popup.pid));
                        self.last_active_target = Some((popup.hwnd, popup.pid));
                        return FocusResolution::Active {
                            target: popup.clone(),
                            token: popup_token,
                            followed_popup: true,
                        };
                    }

                    self.active_followed_popup = None;
                    if root_win.elevated_uipi {
                        self.last_pause_reason = Some(FocusPauseReason::PermissionLost);
                        self.last_active_target = None;
                        return FocusResolution::Paused {
                            reason: FocusPauseReason::PermissionLost,
                            root_token: Some(token),
                        };
                    }
                    if root_win.minimized {
                        self.last_pause_reason = Some(FocusPauseReason::WindowMinimized);
                        self.last_active_target = None;
                        return FocusResolution::Paused {
                            reason: FocusPauseReason::WindowMinimized,
                            root_token: Some(token),
                        };
                    }
                    if !root_win.visible
                        || root_win.cloaked
                        || root_win.bounds.width == 0
                        || root_win.bounds.height == 0
                    {
                        self.last_pause_reason = Some(FocusPauseReason::WindowHiddenOrCloaked);
                        self.last_active_target = None;
                        return FocusResolution::Paused {
                            reason: FocusPauseReason::WindowHiddenOrCloaked,
                            root_token: Some(token),
                        };
                    }

                    let refreshed = self.registry.token_for(root_win);
                    self.last_pause_reason = None;
                    self.last_active_target = Some((root_win.hwnd, root_win.pid));
                    FocusResolution::Active {
                        target: root_win.clone(),
                        token: refreshed,
                        followed_popup: false,
                    }
                } else {
                    self.active_followed_popup = None;
                    self.last_active_target = None;
                    self.last_pause_reason = Some(FocusPauseReason::WindowClosed);
                    FocusResolution::Paused {
                        reason: FocusPauseReason::WindowClosed,
                        root_token: Some(token),
                    }
                }
            }
            FocusScope::App { app_id } => {
                // B3-F2: Strictly match executable process identity (never title text)
                // and honor any explicit allowed-window policy.
                let mut matched: Vec<&WindowDescriptor> = windows
                    .iter()
                    .filter(|w| {
                        matches_app_identity(&app_id, &w.process_name)
                            && self.allowed_policy.is_window_allowed(w, windows)
                    })
                    .collect();
                if matched.is_empty() {
                    self.last_pause_reason = Some(FocusPauseReason::AppHasNoVisibleWindows);
                    self.last_active_target = None;
                    return FocusResolution::Paused {
                        reason: FocusPauseReason::AppHasNoVisibleWindows,
                        root_token: None,
                    };
                }
                matched.sort_by_key(|w| w.z_order);

                if let Some(capturable_root) = matched.iter().copied().find(|w| w.is_capturable()) {
                    if let Some(popup) = find_active_owned_popup(windows, capturable_root) {
                        if popup.elevated_uipi {
                            self.last_pause_reason = Some(FocusPauseReason::PermissionLost);
                            self.last_active_target = None;
                            return FocusResolution::Paused {
                                reason: FocusPauseReason::PermissionLost,
                                root_token: None,
                            };
                        }
                        if popup.is_capturable() {
                            let popup_token = self.registry.token_for(popup);
                            self.last_pause_reason = None;
                            self.active_followed_popup = Some((popup.hwnd, popup.pid));
                            self.last_active_target = Some((popup.hwnd, popup.pid));
                            return FocusResolution::Active {
                                target: popup.clone(),
                                token: popup_token,
                                followed_popup: true,
                            };
                        }
                    }
                    let tok = self.registry.token_for(capturable_root);
                    self.last_pause_reason = None;
                    self.active_followed_popup = None;
                    self.last_active_target = Some((capturable_root.hwnd, capturable_root.pid));
                    return FocusResolution::Active {
                        target: capturable_root.clone(),
                        token: tok,
                        followed_popup: false,
                    };
                }

                let reason = if matched.iter().any(|w| w.elevated_uipi) {
                    FocusPauseReason::PermissionLost
                } else if matched.iter().any(|w| w.minimized) {
                    FocusPauseReason::WindowMinimized
                } else {
                    FocusPauseReason::WindowHiddenOrCloaked
                };
                self.last_pause_reason = Some(reason);
                self.active_followed_popup = None;
                self.last_active_target = None;
                FocusResolution::Paused {
                    reason,
                    root_token: None,
                }
            }
        }
    }
}

/// Walks the Win32 `owner_hwnd` chain (bounded, cycle-safe) to prove that
/// `candidate` is directly or transitively owned by `root_hwnd` (`B3-F2`).
pub fn is_owned_by_root(
    windows: &[WindowDescriptor],
    candidate: &WindowDescriptor,
    root_hwnd: usize,
) -> bool {
    if candidate.hwnd == root_hwnd || root_hwnd == 0 {
        return false;
    }
    let mut current_owner = candidate.owner_hwnd;
    let mut depth = 0usize;
    while let Some(owner) = current_owner {
        if owner == root_hwnd {
            return true;
        }
        depth += 1;
        if depth >= 16 {
            break;
        }
        current_owner = windows
            .iter()
            .find(|w| w.hwnd == owner)
            .and_then(|w| w.owner_hwnd);
    }
    false
}

fn find_active_owned_popup<'a>(
    windows: &'a [WindowDescriptor],
    root: &WindowDescriptor,
) -> Option<&'a WindowDescriptor> {
    let mut popups: Vec<&WindowDescriptor> = windows
        .iter()
        .filter(|w| {
            w.hwnd != root.hwnd
                && w.pid == root.pid
                && w.pid != 0
                && w.visible
                && !w.minimized
                && !w.cloaked
                && w.bounds.width > 0
                && w.bounds.height > 0
                && is_owned_by_root(windows, w, root.hwnd)
        })
        .collect();
    popups.sort_by_key(|w| w.z_order);
    popups.first().copied()
}

// ---------------------------------------------------------------------------
// Constant-resolution aspect-preserving letterbox layout & inverse mapping
// ---------------------------------------------------------------------------

/// Constant-resolution letterbox geometry mapping a variable-sized single window
/// into an even-dimensioned video canvas (`canvas_width x canvas_height`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetterboxLayout {
    pub canvas_width: u32,
    pub canvas_height: u32,
    pub source_width: u32,
    pub source_height: u32,
    /// Active scaled window pixels inside the canvas (black bars lie outside).
    pub content_rect: ContentRect,
}

impl LetterboxLayout {
    /// Computes centered aspect-preserving placement inside an even canvas.
    #[must_use]
    pub fn compute(source_w: u32, source_h: u32, canvas_w: u32, canvas_h: u32) -> Self {
        let cw = (canvas_w.max(2) & !1).max(2);
        let ch = (canvas_h.max(2) & !1).max(2);
        if source_w == 0 || source_h == 0 {
            return Self {
                canvas_width: cw,
                canvas_height: ch,
                source_width: source_w,
                source_height: source_h,
                content_rect: ContentRect::full(cw, ch),
            };
        }

        let scale = (f64::from(cw) / f64::from(source_w))
            .min(f64::from(ch) / f64::from(source_h));
        let scaled_w = ((f64::from(source_w) * scale).round() as u32).clamp(1, cw);
        let scaled_h = ((f64::from(source_h) * scale).round() as u32).clamp(1, ch);
        let offset_x = (cw - scaled_w) / 2;
        let offset_y = (ch - scaled_h) / 2;

        Self {
            canvas_width: cw,
            canvas_height: ch,
            source_width: source_w,
            source_height: source_h,
            content_rect: ContentRect {
                x: offset_x,
                y: offset_y,
                width: scaled_w,
                height: scaled_h,
            },
        }
    }

    /// True iff `(frame_x, frame_y)` falls inside the active window image (not in
    /// the black letterbox/pillarbox margin).
    #[must_use]
    pub fn contains_frame_point(&self, frame_x: i32, frame_y: i32) -> bool {
        if frame_x < 0 || frame_y < 0 {
            return false;
        }
        let ux = frame_x as u32;
        let uy = frame_y as u32;
        let r = self.content_rect;
        ux >= r.x && uy >= r.y && ux < r.x.saturating_add(r.width) && uy < r.y.saturating_add(r.height)
    }

    /// Constructs the canonical [`CoordMapper`] for this letterboxed window frame.
    pub fn coord_mapper(
        &self,
        source_bounds: Rect,
        window_bounds: Rect,
    ) -> Result<CoordMapper, divekit_contract::ContractError> {
        CoordMapper::new(
            source_bounds,
            window_bounds,
            (self.canvas_width, self.canvas_height),
            Some(self.content_rect),
        )
    }

    /// Maps a frame pixel `(frame_x, frame_y)` back to virtual-desktop physical
    /// pixels inside `window_bounds`, rejecting any point in the black bars.
    pub fn map_frame_to_window_physical(
        &self,
        frame_x: i32,
        frame_y: i32,
        window_bounds: Rect,
    ) -> Result<(i32, i32), String> {
        if !self.contains_frame_point(frame_x, frame_y) {
            return Err(format!(
                "frame point ({frame_x}, {frame_y}) lies in letterbox padding outside {:?}",
                self.content_rect
            ));
        }
        let mapper = self
            .coord_mapper(window_bounds, window_bounds)
            .map_err(|err| err.to_string())?;
        mapper
            .frame_pixel_to_physical(frame_x, frame_y)
            .map_err(|err| err.to_string())
    }

    /// Scales `source` into a constant-resolution `canvas_w x canvas_h` RGBA image
    /// with black letterbox bars.
    #[must_use]
    pub fn render_rgba(source: &RgbaImage, canvas_w: u32, canvas_h: u32) -> (RgbaImage, Self) {
        let (sw, sh) = source.dimensions();
        let layout = Self::compute(sw, sh, canvas_w, canvas_h);
        let mut canvas = RgbaImage::from_pixel(
            layout.canvas_width,
            layout.canvas_height,
            Rgba([0, 0, 0, 255]),
        );
        if sw == 0 || sh == 0 {
            return (canvas, layout);
        }
        let r = layout.content_rect;
        let scaled = if (sw, sh) == (r.width, r.height) {
            source.clone()
        } else {
            image::imageops::resize(source, r.width, r.height, FilterType::Triangle)
        };
        for dy in 0..r.height {
            for dx in 0..r.width {
                canvas.put_pixel(r.x + dx, r.y + dy, *scaled.get_pixel(dx, dy));
            }
        }
        (canvas, layout)
    }

    /// Scales tightly packed BGRA pixels into a constant-resolution BGRA canvas
    /// with opaque black letterbox bars (`[0, 0, 0, 255]`).
    pub fn render_bgra(
        src_bgra: &[u8],
        src_w: u32,
        src_h: u32,
        canvas_w: u32,
        canvas_h: u32,
    ) -> Result<(Vec<u8>, Self), String> {
        let expected = (src_w as usize)
            .checked_mul(src_h as usize)
            .and_then(|v| v.checked_mul(4))
            .ok_or_else(|| "source dimensions overflow".to_owned())?;
        if src_bgra.len() < expected || src_w == 0 || src_h == 0 {
            return Err(format!(
                "invalid BGRA source buffer: len={}, expected={expected} ({src_w}x{src_h})",
                src_bgra.len()
            ));
        }
        let mut rgba_pixels = vec![0u8; expected];
        for (dst, src) in rgba_pixels
            .chunks_exact_mut(4)
            .zip(src_bgra[..expected].chunks_exact(4))
        {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 255;
        }
        let rgba_img = RgbaImage::from_raw(src_w, src_h, rgba_pixels)
            .ok_or_else(|| "failed to build source RgbaImage".to_owned())?;
        let (canvas_rgba, layout) = Self::render_rgba(&rgba_img, canvas_w, canvas_h);
        let mut out_bgra =
            vec![0u8; (layout.canvas_width as usize) * (layout.canvas_height as usize) * 4];
        for (dst, src) in out_bgra
            .chunks_exact_mut(4)
            .zip(canvas_rgba.as_raw().chunks_exact(4))
        {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = src[3];
        }
        Ok((out_bgra, layout))
    }
}

// ---------------------------------------------------------------------------
// Standard `window_query` / `focus_app` / `bind_target_window` tools
// ---------------------------------------------------------------------------

/// Result returned when focusing an app or binding a window target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusBindReceipt {
    pub scope: String,
    pub token: WindowFocusToken,
    pub activated: bool,
    pub released_inputs_count: usize,
    pub observation_id: u64,
}

/// Host port backing `window_query`, `focus_app`, and `bind_target_window`.
pub trait FocusController: Send + Sync {
    /// Lists visible windows (read-only; never changes foreground focus).
    fn query_windows(
        &self,
        app_filter: Option<String>,
        title_filter: Option<String>,
    ) -> SessionFuture<'_, Result<Vec<WindowFocusToken>, String>>;

    /// Focuses (unminimizes & activates) a matching running application and
    /// optionally scopes capture to that application.
    fn focus_app(
        &self,
        app_query: String,
        bind_scope: bool,
    ) -> SessionFuture<'_, Result<FocusBindReceipt, String>>;

    /// Binds single-window WGC focus to an opaque `session_token` returned by
    /// `window_query`. Releases held inputs and invalidates old frames first.
    fn bind_target_window(
        &self,
        session_token: String,
    ) -> SessionFuture<'_, Result<FocusBindReceipt, String>>;
}

/// Pre-projected flat Skydive wire tool declaration for `window_query`.
#[must_use]
pub fn window_query_wire_tool() -> Value {
    json!({
        "type": "function",
        "name": "window_query",
        "description": "List visible windows with session_token, process_name, title and bounds [x,y,width,height]. If truncated, filter by app or title. An app filter includes untitled windows.",
        "parameters": {
            "type": "object",
            "properties": {
                "app": {
                    "type": "string",
                    "description": "Optional case-insensitive process/application name filter."
                },
                "title": {
                    "type": "string",
                    "description": "Optional case-insensitive window title substring filter."
                }
            },
            "required": []
        }
    })
}

/// Pre-projected flat Skydive wire tool declaration for `focus_app`.
#[must_use]
pub fn focus_app_wire_tool() -> Value {
    json!({
        "type": "function",
        "name": "focus_app",
        "description": "Bring a running application to the foreground (restoring if minimized) and optionally scope Skydive focus to that application.",
        "parameters": {
            "type": "object",
            "properties": {
                "app": {
                    "type": "string",
                    "description": "Application process name or window title query."
                },
                "bind_scope": {
                    "type": "boolean",
                    "description": "When true, restrict Skydive capture and input to this application until unbound."
                }
            },
            "required": ["app"]
        }
    })
}

/// Pre-projected flat Skydive wire tool declaration for `bind_target_window`.
#[must_use]
pub fn bind_target_window_wire_tool() -> Value {
    json!({
        "type": "function",
        "name": "bind_target_window",
        "description": "Bind single-window WGC focus to an opaque session_token returned by window_query. Pauses immediately if the window closes or minimizes.",
        "parameters": {
            "type": "object",
            "properties": {
                "session_token": {
                    "type": "string",
                    "description": "Opaque session_token returned by window_query."
                }
            },
            "required": ["session_token"]
        }
    })
}

/// [`SkydiveToolExecutor`] implementing `window_query`, `focus_app`, and `bind_target_window`.
pub struct FocusToolExecutor {
    controller: Arc<dyn FocusController>,
}

impl FocusToolExecutor {
    #[must_use]
    pub fn new(controller: Arc<dyn FocusController>) -> Self {
        Self { controller }
    }
}

fn parse_optional_string_arg(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Err(format!("Field `{key}` must be a non-empty string when provided."))
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(format!("Field `{key}` must be a string.")),
    }
}

impl SkydiveToolExecutor for FocusToolExecutor {
    fn wire_tools(&self) -> Vec<Value> {
        vec![
            window_query_wire_tool(),
            focus_app_wire_tool(),
            bind_target_window_wire_tool(),
        ]
    }

    fn execute_tool<'a>(
        &'a self,
        call: SkydiveToolCallRequest,
    ) -> SessionFuture<'a, SkydiveToolExecOutcome> {
        Box::pin(async move {
            let Some(args_obj) = call.arguments.as_object() else {
                return SkydiveToolExecOutcome::failed(
                    "invalid_arguments",
                    "Tool arguments must be a JSON object.",
                    false,
                );
            };
            match call.name.as_str() {
                "window_query" => {
                    for key in args_obj.keys() {
                        if key != "app" && key != "title" {
                            return SkydiveToolExecOutcome::failed(
                                "invalid_arguments",
                                format!("window_query received unexpected parameter {key:?}."),
                                false,
                            );
                        }
                    }
                    let app = match parse_optional_string_arg(args_obj, "app") {
                        Ok(val) => val,
                        Err(msg) => {
                            return SkydiveToolExecOutcome::failed("invalid_arguments", msg, false);
                        }
                    };
                    let title = match parse_optional_string_arg(args_obj, "title") {
                        Ok(val) => val,
                        Err(msg) => {
                            return SkydiveToolExecOutcome::failed("invalid_arguments", msg, false);
                        }
                    };
                    let include_untitled = app.is_some();
                    match self.controller.query_windows(app, title).await {
                        Ok(windows) => {
                            let windows: Vec<_> = windows
                                .into_iter()
                                .filter(|w| w.bounds.width > 0 && w.bounds.height > 0)
                                .filter(|w| include_untitled || !w.title.trim().is_empty())
                                .map(|w| {
                                    let Rect { x, y, width, height } = w.bounds;
                                    json!({
                                        "session_token": w.session_token,
                                        "process_name": w.process_name,
                                        "title": w.title,
                                        "bounds": [x, y, width, height],
                                    })
                                })
                                .collect();
                            let payload = json!({
                                "count": windows.len(),
                                "windows": windows,
                            });
                            SkydiveToolExecOutcome::succeeded_json(&payload, true)
                        }
                        Err(err) => {
                            SkydiveToolExecOutcome::failed("window_query_failed", err, false)
                        }
                    }
                }
                "focus_app" => {
                    for key in args_obj.keys() {
                        if key != "app" && key != "bind_scope" {
                            return SkydiveToolExecOutcome::failed(
                                "invalid_arguments",
                                format!("focus_app received unexpected parameter {key:?}."),
                                false,
                            );
                        }
                    }
                    let Some(app) = args_obj
                        .get("app")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                    else {
                        return SkydiveToolExecOutcome::failed(
                            "invalid_arguments",
                            "focus_app requires a non-empty string field `app`.",
                            false,
                        );
                    };
                    let bind_scope = match args_obj.get("bind_scope") {
                        None => false,
                        Some(Value::Bool(b)) => *b,
                        Some(_) => {
                            return SkydiveToolExecOutcome::failed(
                                "invalid_arguments",
                                "focus_app `bind_scope` must be a boolean.",
                                false,
                            );
                        }
                    };
                    match self.controller.focus_app(app, bind_scope).await {
                        Ok(receipt) => {
                            let payload =
                                serde_json::to_value(&receipt).unwrap_or_else(|_| json!({}));
                            SkydiveToolExecOutcome::succeeded_json(&payload, false)
                        }
                        Err(err) => SkydiveToolExecOutcome::failed("focus_app_failed", err, false),
                    }
                }
                "bind_target_window" => {
                    for key in args_obj.keys() {
                        if key != "session_token" {
                            return SkydiveToolExecOutcome::failed(
                                "invalid_arguments",
                                format!("bind_target_window received unexpected parameter {key:?}."),
                                false,
                            );
                        }
                    }
                    let Some(session_token) = args_obj
                        .get("session_token")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                    else {
                        return SkydiveToolExecOutcome::failed(
                            "invalid_arguments",
                            "bind_target_window requires a non-empty string field `session_token`.",
                            false,
                        );
                    };
                    match self.controller.bind_target_window(session_token).await {
                        Ok(receipt) => {
                            let payload =
                                serde_json::to_value(&receipt).unwrap_or_else(|_| json!({}));
                            SkydiveToolExecOutcome::succeeded_json(&payload, false)
                        }
                        Err(err) => {
                            SkydiveToolExecOutcome::failed("bind_target_window_failed", err, false)
                        }
                    }
                }
                other => SkydiveToolExecOutcome::failed(
                    "unknown_focus_tool",
                    format!("Unsupported focus tool {other:?}."),
                    false,
                ),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_win(
        hwnd: usize,
        pid: u32,
        owner: Option<usize>,
        title: &str,
        bounds: Rect,
        popup: bool,
        z_order: usize,
    ) -> WindowDescriptor {
        WindowDescriptor {
            hwnd,
            pid,
            owner_hwnd: owner,
            process_name: "notepad.exe".to_owned(),
            title: title.to_owned(),
            window_class: Some("Notepad".to_owned()),
            bounds,
            visible: true,
            minimized: false,
            cloaked: false,
            elevated_uipi: false,
            is_popup_or_dialog: popup,
            z_order,
        }
    }

    #[test]
    fn letterbox_inverse_maps_window_and_rejects_black_bars() {
        let win_bounds = Rect {
            x: -1000,
            y: 120,
            width: 400,
            height: 800,
        };
        // 400x800 (1:2 portrait) inside 1280x720 -> scaled 360x720 centered at x=460..820
        let layout = LetterboxLayout::compute(400, 800, 1280, 720);
        assert_eq!(layout.canvas_width, 1280);
        assert_eq!(layout.canvas_height, 720);
        assert_eq!(
            layout.content_rect,
            ContentRect {
                x: 460,
                y: 0,
                width: 360,
                height: 720,
            }
        );

        // Left & right black bars must be rejected.
        assert!(layout.map_frame_to_window_physical(100, 360, win_bounds).is_err());
        assert!(layout.map_frame_to_window_physical(459, 360, win_bounds).is_err());
        assert!(layout.map_frame_to_window_physical(820, 360, win_bounds).is_err());

        // Center of active window maps cleanly inside negative-origin window bounds.
        let (px, py) = layout
            .map_frame_to_window_physical(640, 360, win_bounds)
            .unwrap();
        assert!(win_bounds.contains(px, py));
        assert!((px - (-800)).abs() <= 2);
        assert!((py - 520).abs() <= 2);
    }

    #[test]
    fn focus_tracker_follows_same_pid_popup_and_pauses_when_closed() {
        let root_bounds = Rect {
            x: 100,
            y: 100,
            width: 800,
            height: 600,
        };
        let popup_bounds = Rect {
            x: 200,
            y: 200,
            width: 400,
            height: 250,
        };
        let root = make_win(0x1001, 4242, None, "Notes - Notepad", root_bounds, false, 1);
        let popup = make_win(0x1002, 4242, Some(0x1001), "Save As", popup_bounds, true, 0);

        let mut tracker = FocusTracker::default();
        let token = tracker.bind_window(&root);
        // Token serialization must never contain the raw hwnd.
        let serialized = serde_json::to_string(&token).unwrap();
        assert!(!serialized.contains("0x1001"));
        assert!(!serialized.contains("4097"));

        // With popup open, tracker follows popup automatically.
        match tracker.evaluate(&[popup.clone(), root.clone()]) {
            FocusResolution::Active {
                target,
                followed_popup,
                ..
            } => {
                assert!(followed_popup);
                assert_eq!(target.hwnd, 0x1002);
                assert_eq!(target.bounds, popup_bounds);
            }
            other => panic!("expected Active popup, got {other:?}"),
        }

        // When popup closes, tracker reverts smoothly to root window.
        match tracker.evaluate(&[root.clone()]) {
            FocusResolution::Active {
                target,
                followed_popup,
                ..
            } => {
                assert!(!followed_popup);
                assert_eq!(target.hwnd, 0x1001);
            }
            other => panic!("expected Active root, got {other:?}"),
        }

        // When root closes (or HWND recycled by another PID), tracker pauses immediately.
        let recycled = make_win(0x1001, 9999, None, "Other App", root_bounds, false, 0);
        match tracker.evaluate(&[recycled]) {
            FocusResolution::Paused { reason, .. } => {
                assert_eq!(reason, FocusPauseReason::WindowClosed);
            }
            other => panic!("expected Paused WindowClosed, got {other:?}"),
        }
    }

    #[test]
    fn unbound_closed_window_pauses_instead_of_expanding_to_same_app_or_desktop() {
        let token = WindowFocusToken::unbound("closed:0xdeadbeef", "notepad.exe", "Old Doc");
        let mut tracker = FocusTracker::new(FocusScope::Window { token });
        let sibling_window = make_win(
            0x2002,
            4242,
            None,
            "Other Notepad Window",
            Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            false,
            0,
        );
        match tracker.evaluate(&[sibling_window]) {
            FocusResolution::Paused { reason, .. } => {
                assert_eq!(reason, FocusPauseReason::TargetNotBound);
            }
            other => panic!(
                "closed bound window must pause, never expand to sibling/desktop: {other:?}"
            ),
        }
    }
}
