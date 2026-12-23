//! Production Windows single-UIA automation host and WGC/DXGI capture adapter.
//!
//! Moved into `cua-a11y` (W11-01) so the production driver (`deskdive`) and
//! verification harnesses (`tools/cua-testkit`) share the exact same single
//! `WindowsProvider` host, saved-ref capture/authorization gate, root-window
//! and UIPI pre-flight enforcement, and WGC/DXGI capture bridge — with zero
//! dependency on any testkit crate from production code.

use std::sync::Arc;

use serde_json::Value;
use xa11y_core::capture::{Capture, CaptureOptions};
use xa11y_core::{Element, ElementData, Error as A11yError, NodeIdentity, Provider, Role};
use xa11y_windows::WindowsProvider;

use crate::resolve::{AuthorizedRef, ResolveError, SavedRef, SavedRefResolver, resolve_saved_ref_for_action};
use crate::win32_capture::{FrameGeometry, capture_output_covered_by, crop_bgra, screenshot_window_via_wgc_checked};
use crate::win32_uia_bridge::{BridgeError, Win32UiaBridge, is_native_edit_class};

/// Maximum subtree depth walked by the unbounded compatibility [`Win32AutomationHost::snapshot_window`].
const SNAPSHOT_MAX_DEPTH: usize = 10;
/// Maximum elements collected in one window observation.
pub const SNAPSHOT_MAX_ELEMENTS: usize = 512;

/// Production single-UIA-instance host owning the process's `WindowsProvider`.
///
/// Every UIA read, identity probe, saved-ref authorization, value write and
/// activation routes through this host via [`Win32UiaBridge`]; no second
/// `IUIAutomation` client is ever constructed.
pub struct Win32AutomationHost {
    provider: Arc<WindowsProvider>,
}

impl Win32AutomationHost {
    /// Creates the single provider (`SetAutoSetFocus(false)` and the 2 s
    /// transaction timeout are configured by `WindowsProvider::new`).
    pub fn new() -> Result<Self, String> {
        let provider = WindowsProvider::new().map_err(|error| format!("WindowsProvider::new failed: {error}"))?;
        Ok(Self {
            provider: Arc::new(provider),
        })
    }

    /// The single `WindowsProvider` owned by this host.
    pub fn provider(&self) -> &WindowsProvider {
        self.provider.as_ref()
    }

    /// Borrowed single-UIA bridge over this host's provider.
    pub fn bridge(&self) -> Win32UiaBridge<'_> {
        Win32UiaBridge::new(self.provider.as_ref())
    }

    /// Fail-closed UIPI integrity pre-flight for `hwnd`.
    pub fn check_uipi_target(&self, hwnd: isize, operation: &str) -> Result<(), BridgeError> {
        self.bridge().check_uipi_target(hwnd, operation)
    }

    /// Root UIA element of one top-level window (liveness-probed by the provider).
    pub fn window_root(&self, window_hwnd: isize) -> Result<ElementData, String> {
        self.provider
            .window_root_element(window_hwnd)
            .map_err(|error| format!("window_root_element({window_hwnd:#x}) failed: {error}"))
    }

    /// Bounded depth-first observation of one window's subtree. Every discovered
    /// element retains its provider handle.
    pub fn snapshot_window(&self, window_hwnd: isize) -> Result<Vec<ElementData>, String> {
        let root = self.window_root(window_hwnd)?;
        let mut collected = vec![root.clone()];
        let mut stack = vec![(root, 0usize)];
        while let Some((node, depth)) = stack.pop() {
            if depth >= SNAPSHOT_MAX_DEPTH || collected.len() >= SNAPSHOT_MAX_ELEMENTS {
                continue;
            }
            let children = match self.provider.get_children(Some(&node)) {
                Ok(children) => children,
                Err(A11yError::ElementStale { .. }) => continue,
                Err(error) => {
                    return Err(format!("get_children(handle={:#x}) failed: {error}", node.handle));
                }
            };
            for child in children {
                if collected.len() >= SNAPSHOT_MAX_ELEMENTS {
                    break;
                }
                collected.push(child.clone());
                stack.push((child, depth + 1));
            }
        }
        Ok(collected)
    }

    /// Bounded breadth-first capture of one window's subtree through the
    /// shared provider's `xa11y_core::Element::capture`.
    ///
    /// `options` carries the donor depth, root-inclusive node and optional
    /// time budgets; `max_nodes` is clamped to at least 1 because the root is
    /// always a node. Every returned `CapturedNode::element` retains its
    /// provider handle.
    pub fn snapshot_window_bounded(&self, window_hwnd: isize, options: &CaptureOptions) -> Result<Capture, String> {
        let root = self.window_root(window_hwnd)?;
        let element = Element::new(root, Arc::clone(&self.provider) as Arc<dyn Provider>);
        let mut options = options.clone();
        options.max_nodes = options.max_nodes.max(1);
        element
            .capture(&options)
            .map_err(|error| format!("Element::capture(handle={window_hwnd:#x}) failed: {error}"))
    }

    /// Captures a `SavedRef` for `element` and proves uniqueness over one
    /// complete observation of `window_hwnd`.
    pub fn capture_saved_ref(
        &self,
        window_hwnd: isize,
        pid: u32,
        element: &ElementData,
        approval_token: Option<String>,
    ) -> Result<(SavedRef, usize), String> {
        let retained_identity = self
            .provider
            .identity(element)
            .map_err(|error| format!("identity(handle={:#x}) failed: {error}", element.handle))?;
        let class_name = class_name_of(element).or_else(|| self.provider.element_class_name(element).ok().flatten());
        let mut saved = SavedRef {
            window_hwnd,
            pid,
            element_handle: Some(element.handle),
            retained_identity: Some(retained_identity),
            role: element.role,
            name: element.name.clone(),
            automation_id: automation_id_of(element),
            class_name,
            capture_proof_unique: false,
            approval_token,
        };
        let predicate = saved.predicate();
        let matches = self
            .snapshot_window(window_hwnd)?
            .iter()
            .filter(|candidate| predicate.matches(candidate))
            .count();
        saved.capture_proof_unique = matches == 1;
        Ok((saved, matches))
    }

    /// Resolves `entry` through the mandatory replacement-approval continuity
    /// gate (`resolve_saved_ref_for_action`). Any rebuilt element carrying an
    /// approval saved for the destroyed original is unconditionally refused.
    pub fn resolve_for_action(&self, entry: &SavedRef) -> Result<AuthorizedRef, ResolveError> {
        resolve_saved_ref_for_action(&self.bridge(), entry)
    }

    /// The element's own native window handle, when it has one.
    pub fn native_window_handle_of(&self, element: &ElementData) -> Result<Option<isize>, String> {
        self.provider
            .native_window_handle(element)
            .map_err(|error| format!("native_window_handle(handle={:#x}) failed: {error}", element.handle))
    }
}

impl SavedRefResolver for Win32AutomationHost {
    fn resolve_strict(&self, entry: &SavedRef) -> Result<(ElementData, NodeIdentity), ResolveError> {
        self.bridge().resolve_strict(entry)
    }

    fn enumerate_window_elements(
        &self,
        window_hwnd: isize,
        pid: u32,
    ) -> Result<Vec<(ElementData, NodeIdentity)>, ResolveError> {
        self.bridge().enumerate_window_elements(window_hwnd, pid)
    }
}

/// Raw BGRA frame returned by the production WGC/DXGI capture host.
#[derive(Clone, Debug)]
pub struct CapturedBgraFrame {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub geometry: FrameGeometry,
}

/// Production WGC (hardware + WARP) and DXGI Desktop Duplication capture host
/// backing `deskdive`'s `WindowCaptureExtensions` ladder.
#[derive(Clone, Copy, Debug, Default)]
pub struct WgcDxgiCaptureHost;

impl WgcDxgiCaptureHost {
    /// Captures a fullscreen window via DXGI Desktop Duplication when the window
    /// covers one monitor cleanly, returning `Ok(None)` so non-fullscreen
    /// windows fall through the capture ladder.
    pub fn capture_dxgi_fullscreen(
        &self,
        hwnd: isize,
        left: i32,
        top: i32,
        width: u32,
        height: u32,
    ) -> Result<Option<CapturedBgraFrame>, String> {
        let width_i32 = i32::try_from(width).map_err(|_| format!("invalid capture width {width} for {hwnd:#x}"))?;
        let height_i32 = i32::try_from(height).map_err(|_| format!("invalid capture height {height} for {hwnd:#x}"))?;
        let (Some(right), Some(bottom)) = (left.checked_add(width_i32), top.checked_add(height_i32)) else {
            return Ok(None);
        };
        let Ok(output) = capture_output_covered_by(left, top, right, bottom) else {
            return Ok(None);
        };
        let source = FrameGeometry {
            left: output.desktop_rect.left,
            top: output.desktop_rect.top,
            width: output.desktop_rect.right - output.desktop_rect.left,
            height: output.desktop_rect.bottom - output.desktop_rect.top,
        };
        let frame = FrameGeometry {
            left,
            top,
            width: width_i32,
            height: height_i32,
        };
        let cropped = crop_bgra(&output.bgra, output.width, output.height, source, frame)
            .ok_or_else(|| format!("DXGI frame crop for hwnd {hwnd:#x} produced no pixels"))?;
        Ok(Some(CapturedBgraFrame {
            bgra: cropped,
            width,
            height,
            geometry: frame,
        }))
    }

    /// Captures one window via Windows.Graphics.Capture (hardware + WARP
    /// fallback) with checked non-black validation.
    pub fn capture_wgc(&self, hwnd: isize) -> Result<CapturedBgraFrame, String> {
        let (bgra, width, height, geometry) = screenshot_window_via_wgc_checked(hwnd)
            .map_err(|error| format!("WGC capture for hwnd {hwnd:#x} failed: {error}"))?;
        Ok(CapturedBgraFrame {
            bgra,
            width,
            height,
            geometry,
        })
    }
}

/// Window class name recorded on an element's raw metadata, when exposed.
pub fn class_name_of(element: &ElementData) -> Option<String> {
    element.raw.get("class_name").and_then(Value::as_str).map(str::to_owned)
}

/// Automation id recorded on an element's raw metadata, when exposed.
pub fn automation_id_of(element: &ElementData) -> Option<String> {
    element
        .raw
        .get("automation_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Whether `element` is a text edit control: a UIA text role or a native Edit/RichEdit class.
pub fn is_edit_control(element: &ElementData) -> bool {
    matches!(element.role, Role::TextField | Role::TextArea)
        || class_name_of(element).is_some_and(|class| is_native_edit_class(&class))
}

/// First edit control in a window snapshot.
pub fn find_edit(controls: &[ElementData]) -> Option<&ElementData> {
    controls.iter().find(|element| is_edit_control(element))
}

/// Named button in a window snapshot, preferring `Role::Button`.
pub fn find_button_named<'a>(controls: &'a [ElementData], name: &str) -> Option<&'a ElementData> {
    controls
        .iter()
        .find(|element| element.role == Role::Button && element.name.as_deref() == Some(name))
        .or_else(|| controls.iter().find(|element| element.name.as_deref() == Some(name)))
}
