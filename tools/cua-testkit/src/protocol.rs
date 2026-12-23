//! Shared wire contract between the Win32 receiver fixture process (`cua-win32-fixture`) and the
//! experiment harness (`cua-fixture-harness`). Every struct here is serialized as JSON across a real
//! process boundary; both sides use these exact definitions.

use serde::{Deserialize, Serialize};

/// `WM_APP` base as defined by Win32.
pub const WM_APP: u32 = 0x8000;
/// Custom message sent to Foreground A's top-level window to dump its live state to `--state-file`.
pub const WM_APP_DUMP_FOREGROUND_A: u32 = WM_APP + 1;
/// Custom message sent to Foreground A's top-level window with `wparam = peer_hwnd` so its
/// timeline log can record live Z-order relative to the background peer (`a_above_b`).
pub const WM_APP_SET_PEER_HWND_A: u32 = WM_APP + 2;
/// Custom message sent to Background Form B's top-level window to destroy and recreate its EDIT.
pub const WM_APP_REBUILD_EDIT_B: u32 = WM_APP + 10;

pub const EDIT_CONTROL_ID: usize = 1001;
pub const BUTTON_CONTROL_ID: usize = 1002;
pub const SAVE_BUTTON_TITLE: &str = "Save Form";
pub const FORM_LABEL_TITLE: &str = "Payload:";

/// Foreground A's prefilled multiline EDIT text.
pub const FOREGROUND_A_INITIAL_TEXT: &str = "USER_FOREGROUND_SELECTION_LINE_1\r\nKEEP_ME_INTACT";
/// Foreground A's initial character selection (`EM_SETSEL`).
pub const FOREGROUND_A_INITIAL_SEL: (u32, u32) = (5, 25);

/// Background Form B's initial EDIT text.
pub const FORM_B_INITIAL_TEXT: &str = "INITIAL_VALUE";
/// Background write payload used by experiment 1.
pub const FORM_B_SAVE_PAYLOAD: &str = "FORM_B_BG_SAVE_PAYLOAD_2026";
/// Approval token carried by the experiment 2 `SavedRef`.
pub const EXP2_APPROVAL_TOKEN: &str = "consent-exp2-v1";

pub const MSG_LBUTTONDOWN: &str = "WM_LBUTTONDOWN";
pub const MSG_MOUSEMOVE: &str = "WM_MOUSEMOVE";
pub const MSG_LBUTTONUP: &str = "WM_LBUTTONUP";
pub const MSG_KILLFOCUS: &str = "WM_KILLFOCUS";

/// Ready line printed on stdout by `--mode foreground-a`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundAReady {
    pub hwnd: u64,
    pub edit_hwnd: u64,
    pub pid: u32,
    pub edit_rect: CanvasRect,
}

/// One real Win32 drag-selection or focus event observed by Foreground A's subclassed EDIT
/// control, appended as a JSONL line to `--timeline-log` on the same `GetTickCount` timeline as
/// Background Form B's save file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundATimelineEntry {
    pub msg: String,
    pub screen_x: i32,
    pub screen_y: i32,
    pub client_x: i32,
    pub client_y: i32,
    pub sel_start: u32,
    pub sel_end: u32,
    pub foreground_hwnd: u64,
    pub a_above_b: bool,
    pub kill_focus_count: u32,
    pub tick_ms: u32,
}

/// State file dumped by Foreground A on `WM_APP + 1`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundAState {
    pub hwnd: u64,
    pub edit_hwnd: u64,
    pub sel_start: u32,
    pub sel_end: u32,
    pub text: String,
    pub kill_focus_count: u32,
    pub activate_count: u32,
    pub foreground_hwnd: u64,
    pub tick_ms: u32,
}

/// Ready line printed on stdout by `--mode background-form-b`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormBReady {
    pub hwnd: u64,
    pub edit_hwnd: u64,
    pub button_hwnd: u64,
    pub pid: u32,
}

/// Save file written by Background Form B when `"Save Form"` receives `BN_CLICKED`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormBSaveFile {
    pub text: String,
    pub modified: bool,
    pub save_count: u32,
    pub edit_hwnd: u64,
    pub tick_ms: u32,
}

/// State file written by Background Form B on `WM_APP + 10` after rebuilding the EDIT control.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormBRebuildState {
    pub old_edit_hwnd: u64,
    pub new_edit_hwnd: u64,
    pub rebuild_count: u32,
}

/// Client-area rectangle of Canvas B in screen physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasRect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

impl CanvasRect {
    pub fn center(&self) -> (i32, i32) {
        (self.left + self.width as i32 / 2, self.top + self.height as i32 / 2)
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && y >= self.top && x.abs_diff(self.left) < self.width && y.abs_diff(self.top) < self.height
    }

    /// Converts a screen point inside this client rectangle into client-local coordinates.
    pub fn to_client(&self, screen: (i32, i32)) -> (i32, i32) {
        (screen.0 - self.left, screen.1 - self.top)
    }
}

/// Ready line printed on stdout by `--mode canvas-b`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasReady {
    pub hwnd: u64,
    pub pid: u32,
    pub rect: CanvasRect,
}

/// One real Win32 mouse message received by Canvas B, appended as a JSONL line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasEventEntry {
    pub msg: String,
    pub screen_x: i32,
    pub screen_y: i32,
    pub client_x: i32,
    pub client_y: i32,
    pub tick_ms: u32,
}

impl CanvasEventEntry {
    pub fn screen(&self) -> (i32, i32) {
        (self.screen_x, self.screen_y)
    }

    pub fn client(&self) -> (i32, i32) {
        (self.client_x, self.client_y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn protocol_structs_match_brief_json_shapes() {
        let event = CanvasEventEntry {
            msg: MSG_LBUTTONDOWN.to_owned(),
            screen_x: 420,
            screen_y: 330,
            client_x: 20,
            client_y: 30,
            tick_ms: 123_456,
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(
            value,
            json!({
                "msg": "WM_LBUTTONDOWN",
                "screen_x": 420,
                "screen_y": 330,
                "client_x": 20,
                "client_y": 30,
                "tick_ms": 123456
            })
        );
        let decoded: CanvasEventEntry = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, event);

        let save = FormBSaveFile {
            text: FORM_B_SAVE_PAYLOAD.to_owned(),
            modified: true,
            save_count: 1,
            edit_hwnd: 4242,
            tick_ms: 987_654,
        };
        let value = serde_json::to_value(&save).unwrap();
        assert_eq!(
            value,
            json!({
                "text": "FORM_B_BG_SAVE_PAYLOAD_2026",
                "modified": true,
                "save_count": 1,
                "edit_hwnd": 4242,
                "tick_ms": 987654
            })
        );

        let timeline = ForegroundATimelineEntry {
            msg: MSG_MOUSEMOVE.to_owned(),
            screen_x: 120,
            screen_y: 80,
            client_x: 68,
            client_y: 10,
            sel_start: 1,
            sel_end: 12,
            foreground_hwnd: 100,
            a_above_b: true,
            kill_focus_count: 0,
            tick_ms: 987_600,
        };
        let t_val = serde_json::to_value(&timeline).unwrap();
        let t_dec: ForegroundATimelineEntry = serde_json::from_value(t_val).unwrap();
        assert_eq!(t_dec, timeline);

        let ready = CanvasReady {
            hwnd: 100,
            pid: 555,
            rect: CanvasRect {
                left: 400,
                top: 300,
                width: 600,
                height: 400,
            },
        };
        let value = serde_json::to_value(ready).unwrap();
        assert_eq!(value["hwnd"], json!(100));
        assert_eq!(value["pid"], json!(555));
        assert_eq!(value["rect"]["left"], json!(400));
        assert_eq!(value["rect"]["width"], json!(600));
        let decoded: CanvasReady = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, ready);
    }

    #[test]
    fn canvas_rect_center_and_client_conversion() {
        let rect = CanvasRect {
            left: 400,
            top: 300,
            width: 600,
            height: 400,
        };
        assert_eq!(rect.center(), (700, 500));
        assert_eq!(rect.to_client((700, 500)), (300, 200));
        assert!(rect.contains(400, 300));
        assert!(rect.contains(999, 699));
        assert!(!rect.contains(1000, 500));
        assert!(!rect.contains(700, 700));
    }

    #[test]
    fn foreground_defaults_match_contract() {
        assert_eq!(
            FOREGROUND_A_INITIAL_TEXT,
            "USER_FOREGROUND_SELECTION_LINE_1\r\nKEEP_ME_INTACT"
        );
        assert_eq!(FOREGROUND_A_INITIAL_SEL, (5, 25));
        assert_eq!(FORM_B_INITIAL_TEXT, "INITIAL_VALUE");
        assert_eq!(SAVE_BUTTON_TITLE, "Save Form");
        assert_eq!(EDIT_CONTROL_ID, 1001);
        assert_eq!(BUTTON_CONTROL_ID, 1002);
        assert_eq!(WM_APP_DUMP_FOREGROUND_A, 0x8001);
        assert_eq!(WM_APP_SET_PEER_HWND_A, 0x8002);
        assert_eq!(WM_APP_REBUILD_EDIT_B, 0x800A);
    }
}
