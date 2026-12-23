//! Pure-logic parsing and independent receipt analysis for fixture logs.
//!
//! Every function here is deterministic and testable without a desktop. Real-host runs feed
//! the actual JSONL emitted by the separate `cua-win32-fixture` process into these analyzers;
//! unit tests feed synthetic logs, including the mandatory red case where `WM_LBUTTONUP` lands
//! back at the drag origin (pull-back) and must be judged `Fail`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::protocol::{CanvasEventEntry, MSG_LBUTTONDOWN, MSG_LBUTTONUP, MSG_MOUSEMOVE};

#[derive(Debug, Error)]
pub enum LogParseError {
    #[error("line {line}: {source}")]
    Json {
        line: usize,
        #[source]
        source: serde_json::Error,
    },
}

/// Parses a JSONL canvas event log. Blank lines are ignored; any malformed non-empty line fails.
pub fn parse_canvas_events(jsonl: &str) -> Result<Vec<CanvasEventEntry>, LogParseError> {
    let mut events = Vec::new();
    for (index, line) in jsonl.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: CanvasEventEntry = serde_json::from_str(trimmed).map_err(|source| LogParseError::Json {
            line: index + 1,
            source,
        })?;
        events.push(entry);
    }
    Ok(events)
}

/// Serializes one canvas event as a single JSONL line (without trailing newline).
pub fn encode_canvas_event(event: &CanvasEventEntry) -> Result<String, serde_json::Error> {
    serde_json::to_string(event)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointPx {
    pub x: i32,
    pub y: i32,
}

impl PointPx {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    pub const fn as_tuple(self) -> (i32, i32) {
        (self.x, self.y)
    }
}

impl From<(i32, i32)> for PointPx {
    fn from((x, y): (i32, i32)) -> Self {
        Self { x, y }
    }
}

pub fn distance_px(a: (i32, i32), b: (i32, i32)) -> f64 {
    let dx = f64::from(a.0) - f64::from(b.0);
    let dy = f64::from(a.1) - f64::from(b.1);
    dx.hypot(dy)
}

/// Acceptance criteria for "stop in place without pulling back to origin" (experiment 4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DragStopCriteria {
    pub origin_screen: (i32, i32),
    /// `WM_LBUTTONDOWN` must land near the requested drag origin.
    pub max_down_to_origin_px: f64,
    /// At least this many `WM_MOUSEMOVE` events must arrive between down and up.
    pub min_moves: usize,
    /// `WM_LBUTTONUP` must be emitted at the last `WM_MOUSEMOVE` position.
    pub max_up_to_last_move_px: f64,
    /// Neither the final move nor the release may return near the origin (no pull-back).
    pub min_up_from_origin_px: f64,
}

impl DragStopCriteria {
    pub fn for_origin(origin_screen: (i32, i32)) -> Self {
        Self {
            origin_screen,
            max_down_to_origin_px: 4.0,
            min_moves: 2,
            max_up_to_last_move_px: 4.0,
            min_up_from_origin_px: 15.0,
        }
    }
}

/// Outcome of analyzing one drag segment from a real receiver message log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DragStopAnalysis {
    pub valid: bool,
    pub down_count: usize,
    pub up_count: usize,
    pub move_count_between_down_and_up: usize,
    pub hover_move_count_before_down: usize,
    pub down: Option<PointPx>,
    pub last_move: Option<PointPx>,
    pub up: Option<PointPx>,
    pub down_to_origin_px: Option<f64>,
    pub up_to_last_move_px: Option<f64>,
    pub last_move_to_origin_px: Option<f64>,
    pub up_to_origin_px: Option<f64>,
    pub max_travel_from_origin_px: Option<f64>,
    /// Machine-readable reason codes for every violated criterion.
    pub reasons: Vec<String>,
}

/// Analyzes the first `WM_LBUTTONDOWN`..`WM_LBUTTONUP` segment of a canvas event log.
///
/// A pull-back (release or final move back near the origin) always produces a reason and
/// `valid == false`, even if up and the final move coincide.
pub fn analyze_drag_stop(events: &[CanvasEventEntry], criteria: &DragStopCriteria) -> DragStopAnalysis {
    let origin = criteria.origin_screen;
    let down_count = count_msg(events, MSG_LBUTTONDOWN);
    let up_count = count_msg(events, MSG_LBUTTONUP);

    let down_index = events.iter().position(|event| event.msg == MSG_LBUTTONDOWN);
    let up_index = down_index.and_then(|down| {
        events
            .iter()
            .enumerate()
            .skip(down + 1)
            .find(|(_, event)| event.msg == MSG_LBUTTONUP)
            .map(|(index, _)| index)
    });

    let mut reasons = Vec::new();
    let down = down_index.map(|index| PointPx::new(events[index].screen_x, events[index].screen_y));
    let up = up_index.map(|index| PointPx::new(events[index].screen_x, events[index].screen_y));

    let hover_move_count_before_down = down_index
        .map(|down_index| {
            events[..down_index]
                .iter()
                .filter(|event| event.msg == MSG_MOUSEMOVE)
                .count()
        })
        .unwrap_or_else(|| count_msg(events, MSG_MOUSEMOVE));

    let moves_between: Vec<&CanvasEventEntry> = match (down_index, up_index) {
        (Some(down_index), Some(up_index)) => events[down_index + 1..up_index]
            .iter()
            .filter(|event| event.msg == MSG_MOUSEMOVE)
            .collect(),
        (Some(down_index), None) => events[down_index + 1..]
            .iter()
            .filter(|event| event.msg == MSG_MOUSEMOVE)
            .collect(),
        _ => Vec::new(),
    };
    let last_move = moves_between
        .last()
        .map(|event| PointPx::new(event.screen_x, event.screen_y));

    let down_to_origin_px = down.map(|point| distance_px(point.as_tuple(), origin));
    let up_to_last_move_px = match (up, last_move) {
        (Some(up), Some(last_move)) => Some(distance_px(up.as_tuple(), last_move.as_tuple())),
        _ => None,
    };
    let last_move_to_origin_px = last_move.map(|point| distance_px(point.as_tuple(), origin));
    let up_to_origin_px = up.map(|point| distance_px(point.as_tuple(), origin));

    let mut max_travel = 0.0_f64;
    if let Some(down_to_origin) = down_to_origin_px {
        max_travel = max_travel.max(down_to_origin);
    }
    for event in &moves_between {
        max_travel = max_travel.max(distance_px((event.screen_x, event.screen_y), origin));
    }
    if let Some(up_to_origin) = up_to_origin_px {
        max_travel = max_travel.max(up_to_origin);
    }
    let max_travel_from_origin_px = down_index.or(up_index).map(|_| max_travel);

    match down_to_origin_px {
        None => reasons.push("missing_down".to_owned()),
        Some(distance) if distance > criteria.max_down_to_origin_px => {
            reasons.push("down_far_from_origin".to_owned());
        }
        Some(_) => {}
    }
    if up_index.is_none() {
        reasons.push("missing_up".to_owned());
    }
    if moves_between.len() < criteria.min_moves {
        reasons.push("too_few_moves".to_owned());
    }
    if let Some(up_to_origin) = up_to_origin_px {
        if up_to_origin < criteria.min_up_from_origin_px {
            reasons.push("up_pulled_back_to_origin".to_owned());
        }
    }
    if let (Some(up_to_last_move), Some(_)) = (up_to_last_move_px, last_move) {
        if up_to_last_move > criteria.max_up_to_last_move_px {
            reasons.push("up_not_at_last_move".to_owned());
        }
    }
    if let Some(last_move_to_origin) = last_move_to_origin_px {
        if last_move_to_origin < criteria.min_up_from_origin_px {
            reasons.push("last_move_pulled_back_to_origin".to_owned());
        }
    }

    DragStopAnalysis {
        valid: reasons.is_empty(),
        down_count,
        up_count,
        move_count_between_down_and_up: moves_between.len(),
        hover_move_count_before_down,
        down,
        last_move,
        up,
        down_to_origin_px,
        up_to_last_move_px,
        last_move_to_origin_px,
        up_to_origin_px,
        max_travel_from_origin_px,
        reasons,
    }
}

/// Summary of click delivery observed by the canvas receiver (experiment 3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClickAnalysis {
    pub down_count: usize,
    pub up_count: usize,
    pub has_paired_click: bool,
    pub down: Option<PointPx>,
    pub up: Option<PointPx>,
    pub down_to_expected_px: Option<f64>,
    pub up_to_expected_px: Option<f64>,
    pub up_to_down_px: Option<f64>,
}

pub fn analyze_click(events: &[CanvasEventEntry], expected_screen: (i32, i32)) -> ClickAnalysis {
    let down_index = events.iter().position(|event| event.msg == MSG_LBUTTONDOWN);
    let up_index = down_index.and_then(|down| {
        events
            .iter()
            .enumerate()
            .skip(down + 1)
            .find(|(_, event)| event.msg == MSG_LBUTTONUP)
            .map(|(index, _)| index)
    });
    let down = down_index.map(|index| PointPx::new(events[index].screen_x, events[index].screen_y));
    let up = up_index.map(|index| PointPx::new(events[index].screen_x, events[index].screen_y));
    ClickAnalysis {
        down_count: count_msg(events, MSG_LBUTTONDOWN),
        up_count: count_msg(events, MSG_LBUTTONUP),
        has_paired_click: down.is_some() && up.is_some(),
        down,
        up,
        down_to_expected_px: down.map(|point| distance_px(point.as_tuple(), expected_screen)),
        up_to_expected_px: up.map(|point| distance_px(point.as_tuple(), expected_screen)),
        up_to_down_px: match (down, up) {
            (Some(down), Some(up)) => Some(distance_px(down.as_tuple(), up.as_tuple())),
            _ => None,
        },
    }
}

fn count_msg(events: &[CanvasEventEntry], msg: &str) -> usize {
    events.iter().filter(|event| event.msg == msg).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(msg: &str, screen: (i32, i32), client: (i32, i32), tick_ms: u32) -> CanvasEventEntry {
        CanvasEventEntry {
            msg: msg.to_owned(),
            screen_x: screen.0,
            screen_y: screen.1,
            client_x: client.0,
            client_y: client.1,
            tick_ms,
        }
    }

    #[test]
    fn parses_valid_jsonl_and_ignores_blank_lines() {
        let log = "\
{\"msg\":\"WM_LBUTTONDOWN\",\"screen_x\":420,\"screen_y\":330,\"client_x\":20,\"client_y\":30,\"tick_ms\":100}
\n
{\"msg\":\"WM_LBUTTONUP\",\"screen_x\":460,\"screen_y\":330,\"client_x\":60,\"client_y\":30,\"tick_ms\":180}
";
        let events = parse_canvas_events(log).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].msg, "WM_LBUTTONDOWN");
        assert_eq!(events[0].screen(), (420, 330));
        assert_eq!(events[0].client(), (20, 30));
        assert_eq!(events[0].tick_ms, 100);
        assert_eq!(events[1].msg, "WM_LBUTTONUP");
    }

    #[test]
    fn malformed_line_reports_line_number() {
        let log = "{\"msg\":\"WM_MOUSEMOVE\",\"screen_x\":1,\"screen_y\":2,\"client_x\":3,\"client_y\":4,\"tick_ms\":5}\nnot json\n";
        let error = parse_canvas_events(log).unwrap_err();
        match error {
            LogParseError::Json { line, .. } => assert_eq!(line, 2),
        }
    }

    #[test]
    fn stop_in_place_mid_drag_is_valid_even_with_hover_moves() {
        let events = vec![
            // Cursor glides to the drag origin before the button goes down.
            event(MSG_MOUSEMOVE, (398, 500), (38, 200), 10),
            event(MSG_MOUSEMOVE, (400, 500), (40, 200), 20),
            event(MSG_LBUTTONDOWN, (400, 500), (40, 200), 30),
            event(MSG_MOUSEMOVE, (460, 500), (100, 200), 45),
            event(MSG_MOUSEMOVE, (560, 500), (200, 200), 60),
            event(MSG_MOUSEMOVE, (680, 500), (320, 200), 78),
            event(MSG_LBUTTONUP, (680, 500), (320, 200), 82),
        ];
        let criteria = DragStopCriteria::for_origin((400, 500));
        let analysis = analyze_drag_stop(&events, &criteria);
        assert!(analysis.valid, "unexpected reasons: {:?}", analysis.reasons);
        assert_eq!(analysis.down_count, 1);
        assert_eq!(analysis.up_count, 1);
        assert_eq!(analysis.move_count_between_down_and_up, 3);
        assert_eq!(analysis.hover_move_count_before_down, 2);
        assert_eq!(analysis.down.unwrap().as_tuple(), (400, 500));
        assert_eq!(analysis.last_move.unwrap().as_tuple(), (680, 500));
        assert_eq!(analysis.up.unwrap().as_tuple(), (680, 500));
        assert_eq!(analysis.up_to_last_move_px, Some(0.0));
        assert_eq!(analysis.up_to_origin_px, Some(280.0));
        assert!(analysis.max_travel_from_origin_px.unwrap() >= 280.0);
    }

    #[test]
    fn release_returning_to_origin_is_fail() {
        // RED CASE: the drag progresses, then a final reversal parks the release at the origin.
        let events = vec![
            event(MSG_LBUTTONDOWN, (400, 500), (40, 200), 30),
            event(MSG_MOUSEMOVE, (500, 500), (140, 200), 45),
            event(MSG_MOUSEMOVE, (620, 500), (260, 200), 60),
            event(MSG_MOUSEMOVE, (402, 500), (42, 200), 75),
            event(MSG_LBUTTONUP, (400, 500), (40, 200), 80),
        ];
        let criteria = DragStopCriteria::for_origin((400, 500));
        let analysis = analyze_drag_stop(&events, &criteria);
        assert!(!analysis.valid);
        assert!(analysis.reasons.contains(&"up_pulled_back_to_origin".to_owned()));
        assert!(analysis.reasons.contains(&"last_move_pulled_back_to_origin".to_owned()));
        assert_eq!(analysis.up_to_origin_px, Some(0.0));
    }

    #[test]
    fn release_back_at_origin_after_progress_is_fail_even_if_last_move_was_far() {
        // The cursor stops at 340 px, then the button-up message itself arrives back at origin.
        let events = vec![
            event(MSG_LBUTTONDOWN, (400, 500), (40, 200), 30),
            event(MSG_MOUSEMOVE, (500, 500), (140, 200), 45),
            event(MSG_MOUSEMOVE, (740, 500), (380, 200), 60),
            event(MSG_LBUTTONUP, (400, 500), (40, 200), 80),
        ];
        let analysis = analyze_drag_stop(&events, &DragStopCriteria::for_origin((400, 500)));
        assert!(!analysis.valid);
        assert!(analysis.reasons.contains(&"up_pulled_back_to_origin".to_owned()));
        assert!(analysis.reasons.contains(&"up_not_at_last_move".to_owned()));
    }

    #[test]
    fn up_far_from_origin_but_not_at_last_move_is_fail() {
        let events = vec![
            event(MSG_LBUTTONDOWN, (400, 500), (40, 200), 30),
            event(MSG_MOUSEMOVE, (500, 500), (140, 200), 45),
            event(MSG_MOUSEMOVE, (700, 500), (340, 200), 60),
            event(MSG_LBUTTONUP, (640, 500), (280, 200), 80),
        ];
        let analysis = analyze_drag_stop(&events, &DragStopCriteria::for_origin((400, 500)));
        assert!(!analysis.valid);
        assert!(analysis.reasons.contains(&"up_not_at_last_move".to_owned()));
        assert!(!analysis.reasons.contains(&"up_pulled_back_to_origin".to_owned()));
        assert_eq!(analysis.up_to_last_move_px, Some(60.0));
    }

    #[test]
    fn missing_up_or_too_few_moves_is_fail() {
        let events = vec![
            event(MSG_LBUTTONDOWN, (400, 500), (40, 200), 30),
            event(MSG_MOUSEMOVE, (460, 500), (100, 200), 45),
        ];
        let analysis = analyze_drag_stop(&events, &DragStopCriteria::for_origin((400, 500)));
        assert!(!analysis.valid);
        assert!(analysis.reasons.contains(&"missing_up".to_owned()));
        assert!(analysis.reasons.contains(&"too_few_moves".to_owned()));

        let only_up = vec![event(MSG_LBUTTONUP, (460, 500), (100, 200), 45)];
        let analysis = analyze_drag_stop(&only_up, &DragStopCriteria::for_origin((400, 500)));
        assert!(!analysis.valid);
        assert!(analysis.reasons.contains(&"missing_down".to_owned()));
    }

    #[test]
    fn down_far_from_origin_is_fail() {
        let events = vec![
            event(MSG_LBUTTONDOWN, (420, 500), (60, 200), 30),
            event(MSG_MOUSEMOVE, (520, 500), (160, 200), 45),
            event(MSG_MOUSEMOVE, (620, 500), (260, 200), 60),
            event(MSG_LBUTTONUP, (620, 500), (260, 200), 80),
        ];
        let analysis = analyze_drag_stop(&events, &DragStopCriteria::for_origin((400, 500)));
        assert!(!analysis.valid);
        assert!(analysis.reasons.contains(&"down_far_from_origin".to_owned()));
    }

    #[test]
    fn click_analysis_handles_absent_and_delivered_clicks() {
        let none: Vec<CanvasEventEntry> = Vec::new();
        let analysis = analyze_click(&none, (700, 500));
        assert_eq!(analysis.down_count, 0);
        assert_eq!(analysis.up_count, 0);
        assert!(!analysis.has_paired_click);

        // A hover move alone must not count as a click.
        let hover = vec![event(MSG_MOUSEMOVE, (700, 500), (300, 200), 10)];
        let analysis = analyze_click(&hover, (700, 500));
        assert_eq!(analysis.down_count, 0);
        assert!(!analysis.has_paired_click);

        let clicked = vec![
            event(MSG_MOUSEMOVE, (700, 500), (300, 200), 10),
            event(MSG_LBUTTONDOWN, (700, 500), (300, 200), 20),
            event(MSG_LBUTTONUP, (701, 501), (301, 201), 30),
        ];
        let analysis = analyze_click(&clicked, (700, 500));
        assert!(analysis.has_paired_click);
        assert_eq!(analysis.down_count, 1);
        assert_eq!(analysis.up_count, 1);
        assert_eq!(analysis.down_to_expected_px, Some(0.0));
        assert!((analysis.up_to_down_px.unwrap() - std::f64::consts::SQRT_2).abs() < 1e-9);
    }

    #[test]
    fn encode_canvas_event_roundtrips_through_parser() {
        let entry = event(MSG_LBUTTONDOWN, (10, 20), (1, 2), 99);
        let encoded = encode_canvas_event(&entry).unwrap();
        let mut log = encoded;
        log.push('\n');
        let parsed = parse_canvas_events(&log).unwrap();
        assert_eq!(parsed, vec![entry]);
    }
}
