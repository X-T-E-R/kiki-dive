//! Cross-platform behavior matrix for the WU-3.1 pure-logic desktop ports.
//!
//! The matrix below runs unchanged on every host OS. It sweeps the
//! `text_verify` port across representative text shapes, both peer offset
//! encodings and several chunk sizes, covering:
//!
//! - text readback boundaries: empty, ASCII, accented Latin, combining marks,
//!   CJK punctuation, CRLF multiline, astral emoji, ZWJ sequences and
//!   page-sized fields;
//! - UTF-16 surrogate pair protection at chunk boundaries, including the
//!   one-unit chunk progress guard;
//! - scalar <-> UTF-16 offset conversion and rejection of surrogate interiors;
//! - password fields that are never read back;
//! - scalar-based readback preview truncation;
//! - readback failure, timeout and bounded retry behaviour.
//!
//! It also sweeps the macOS, Wayland, portal/session capability matrices,
//! the W31-01 cancellable portal typing and cleanup-failure regressions, the
//! W31-02 capture-surface pointer dispatch regressions, and the W0
//! overlay-decoupling static regression over the workspace sources.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
};

use wu_3_1_tests::{
    background_keyboard::{
        BackgroundDeliveryReport, BackgroundKeyboardError, FocusGuard, FocusTarget, MAX_TEXT_UTF16, PidKeySink,
        ProcessIdentity, TEXT_CHUNK_BUDGET_MS, TEXT_CHUNK_UTF16, holds_focus, planned_chunk_count, preflight_text,
        press_chord_guarded, text_chunks, type_text_guarded,
    },
    compositor::{
        CompositorKind, CoordSpace, GlobalCoord, InputDomainClass, LocalCoord, SessionEnv, WindowLocalCoord,
        allows_strict_background, capabilities_for, detect_compositor, probe_layer_shell_with,
    },
    remote_desktop::{
        AXIS_HORIZONTAL, AXIS_VERTICAL, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, CaptureSurfaceMapping, CleanupFailure,
        DeviceKind, HeldPortalInput, InputRouteDecision, PortalInputAction, PortalInputSessionState, PortalInputSink,
        PortalRefusal, PortalStep, PortalStreamSpec, PortalTextError, PortalTextReport, ResolvedPortalPointerTarget,
        dispatch_pointer_move_from_capture, env_token_contains, is_eis_fallback_dbus_error, keysym_for_char,
        map_logical_to_stream, map_stream_to_eis_logical, release_all_with_sink, route_decision, select_stream,
        should_try_eis, type_text_cancellable,
    },
    session::{
        Detection, InputSharingClass, Outcome, Probe, Session, WaylandInputReadiness, choose_session_capabilities,
        detect_with,
    },
    text_verify::{
        EDITABLE_TEXT_READ_CHUNK_UNITS, EditableTextReadbackError, EditableTextSetOutcome, MAX_REPORTED_READBACK_CHARS,
        OffsetEncoding, TextReadbackSource, detect_offset_encoding, scalar_offset_to_utf16, text_readback_matches,
        truncate_readback_preview, utf16_offset_to_scalar, verify_editable_text_sync,
    },
    window_scope::{
        K_AX_ERROR_CANNOT_COMPLETE, TopLevelCandidate, WindowOwner, WindowScope, decide_window_scope, scope_from_owner,
    },
};

const TEXT_CASES: &[(&str, &str)] = &[
    ("ascii", "The quick brown fox jumps over the lazy dog"),
    ("latin_extended", "café naïve résumé — déjà vu"),
    ("cjk_punctuation", "中文输入测试，标点。"),
    ("combining_mark", "e\u{0301}clair"),
    ("multiline_crlf", "first line\r\nsecond line\nthird line\n"),
    ("astral_emoji", "🦀 emoji 🧪 and 𐐷 astral"),
    ("zwj_sequence", "family 👨‍👩‍👧‍👦 sequence"),
    ("trailing_newline", "trailing newline\n"),
];

const CHUNK_SIZES: &[usize] = &[0, 1, 2, 3, 7, 64, EDITABLE_TEXT_READ_CHUNK_UNITS];

/// Strict in-memory peer modeled on the donor's `FakeText`
/// (`donors/computer-use-linux/src/atspi_tree.rs:2649-2716`): offsets that do
/// not land on a scalar boundary are rejected with `Failed`.
struct PeerText {
    contents: String,
    encoding: OffsetEncoding,
    count_reads: usize,
    calls: Vec<(i32, i32)>,
    fail_count: Option<EditableTextReadbackError>,
    fail_get: Option<EditableTextReadbackError>,
    negative_count: bool,
    /// Replaces `contents` once `character_count` has been read this many
    /// times.
    publish: Option<(usize, String)>,
}

impl PeerText {
    fn new(contents: &str, encoding: OffsetEncoding) -> Self {
        Self {
            contents: contents.to_string(),
            encoding,
            count_reads: 0,
            calls: Vec::new(),
            fail_count: None,
            fail_get: None,
            negative_count: false,
            publish: None,
        }
    }

    fn encoding_of(contents: &str, encoding: OffsetEncoding) -> i32 {
        let count = match encoding {
            OffsetEncoding::UnicodeScalar => contents.chars().count(),
            OffsetEncoding::Utf16CodeUnit => contents.encode_utf16().count(),
        };
        i32::try_from(count).expect("matrix text fits in i32")
    }

    fn offset_to_byte(&self, offset: i32) -> Option<usize> {
        if offset < 0 {
            return None;
        }
        let offset = offset as usize;
        match self.encoding {
            OffsetEncoding::UnicodeScalar => self
                .contents
                .char_indices()
                .map(|(byte_index, _)| byte_index)
                .chain(std::iter::once(self.contents.len()))
                .nth(offset),
            OffsetEncoding::Utf16CodeUnit => {
                let mut utf16_offset = 0usize;
                for (byte_index, character) in self.contents.char_indices() {
                    if utf16_offset == offset {
                        return Some(byte_index);
                    }
                    utf16_offset += character.len_utf16();
                }
                (utf16_offset == offset).then_some(self.contents.len())
            }
        }
    }
}

impl TextReadbackSource for PeerText {
    fn character_count(&mut self) -> Result<i32, EditableTextReadbackError> {
        self.count_reads += 1;
        if let Some(error) = self.fail_count {
            return Err(error);
        }
        if self.negative_count {
            return Ok(-1);
        }
        if let Some((after_reads, contents)) = self.publish.clone()
            && self.count_reads >= after_reads
        {
            self.contents = contents;
            self.publish = None;
        }
        Ok(Self::encoding_of(&self.contents, self.encoding))
    }

    fn get_text(&mut self, start: i32, end: i32) -> Result<String, EditableTextReadbackError> {
        self.calls.push((start, end));
        if let Some(error) = self.fail_get {
            return Err(error);
        }
        if start < 0 || end < start {
            return Err(EditableTextReadbackError::Failed);
        }
        let start = self.offset_to_byte(start).ok_or(EditableTextReadbackError::Failed)?;
        let end = self.offset_to_byte(end).ok_or(EditableTextReadbackError::Failed)?;
        Ok(self.contents[start..end].to_string())
    }
}

#[test]
fn text_readback_boundary_matrix_verifies_both_offset_encodings() {
    for (name, text) in TEXT_CASES {
        let scalars = text.chars().count();
        let utf16 = text.encode_utf16().count();
        for encoding in [OffsetEncoding::UnicodeScalar, OffsetEncoding::Utf16CodeUnit] {
            let peer_count = PeerText::encoding_of(text, encoding);
            let expected_encoding = if scalars == utf16 {
                OffsetEncoding::UnicodeScalar
            } else {
                encoding
            };
            assert_eq!(
                detect_offset_encoding(peer_count, text),
                Some(expected_encoding),
                "{name} {encoding:?}"
            );

            for &chunk in CHUNK_SIZES {
                let mut peer = PeerText::new(text, encoding);
                assert_eq!(
                    text_readback_matches(&mut peer, text, chunk),
                    Ok(true),
                    "{name} {encoding:?} chunk={chunk}"
                );
                assert!(!peer.calls.is_empty(), "{name}: readback must read text");
                assert!(
                    peer.calls.iter().all(|&(start, end)| start >= 0 && end > start),
                    "{name} {encoding:?} chunk={chunk}: empty or reversed read {:?}",
                    peer.calls
                );
                if encoding == OffsetEncoding::UnicodeScalar {
                    let chunk = chunk.max(1);
                    assert_eq!(peer.calls.len(), scalars.div_ceil(chunk), "{name} chunk={chunk}");
                    for window in peer.calls.windows(2) {
                        assert_eq!(window[0].1, window[1].0, "{name} chunk={chunk}");
                    }
                    let last_start = ((scalars - 1) / chunk * chunk) as i32;
                    assert_eq!(
                        peer.calls.last().copied(),
                        Some((last_start, peer_count)),
                        "{name} chunk={chunk}"
                    );
                }
            }

            let mut peer = PeerText::new(text, encoding);
            assert_eq!(
                verify_editable_text_sync(false, &mut peer, text, 2),
                EditableTextSetOutcome::Verified,
                "{name} {encoding:?}"
            );
        }
    }

    // Empty field: verified without reading text.
    for encoding in [OffsetEncoding::UnicodeScalar, OffsetEncoding::Utf16CodeUnit] {
        let mut peer = PeerText::new("", encoding);
        assert_eq!(text_readback_matches(&mut peer, "", 64), Ok(true));
        assert!(peer.calls.is_empty());
        assert_eq!(
            verify_editable_text_sync(false, &mut peer, "", 1),
            EditableTextSetOutcome::Verified
        );
    }
}

#[test]
fn text_readback_boundary_matrix_rejects_corruption_and_length_drift() {
    for (name, text) in TEXT_CASES {
        let mut corrupted = text.to_string();
        let last = corrupted.pop().expect("matrix text is non-empty");
        corrupted.push(if last == '!' { '?' } else { '!' });
        for encoding in [OffsetEncoding::UnicodeScalar, OffsetEncoding::Utf16CodeUnit] {
            let mut peer = PeerText::new(&corrupted, encoding);
            assert_eq!(
                text_readback_matches(&mut peer, text, 64),
                Ok(false),
                "{name} {encoding:?}"
            );
            assert!(!peer.calls.is_empty(), "{name} {encoding:?}");
            assert_eq!(
                verify_editable_text_sync(false, &mut peer, text, 2),
                EditableTextSetOutcome::MismatchAfterDeadline,
                "{name} {encoding:?}"
            );

            // A longer field diverges on length and never reads text.
            let mut longer = text.to_string();
            longer.push('x');
            let mut peer = PeerText::new(&longer, encoding);
            assert_eq!(
                text_readback_matches(&mut peer, text, 64),
                Ok(false),
                "{name} {encoding:?}"
            );
            assert!(peer.calls.is_empty(), "{name} {encoding:?}");
        }
    }

    // ASCII case changes and CRLF normalisation are not read back as verified.
    for (stored, requested) in [
        ("Hello", "hello"),
        ("first\nsecond\n", "first\r\nsecond\n"),
        ("ＡＢＣ", "ABC"),
    ] {
        let mut peer = PeerText::new(stored, OffsetEncoding::UnicodeScalar);
        assert_eq!(text_readback_matches(&mut peer, requested, 4096), Ok(false));
    }
}

#[test]
fn surrogate_pair_matrix_guards_chunk_boundaries() {
    // Donor page-sized case: the crab's surrogate pair straddles the default
    // 4096-unit chunk boundary.
    let page_sized = format!("{}🦀é{}", "a".repeat(4095), "内容\n".repeat(1200));
    let page_units = page_sized.encode_utf16().count();
    assert!(page_units > EDITABLE_TEXT_READ_CHUNK_UNITS);

    let mut utf16_peer = PeerText::new(&page_sized, OffsetEncoding::Utf16CodeUnit);
    assert_eq!(
        text_readback_matches(&mut utf16_peer, &page_sized, EDITABLE_TEXT_READ_CHUNK_UNITS),
        Ok(true)
    );
    assert!(utf16_peer.calls.len() >= 2);
    assert_eq!(utf16_peer.calls[0], (0, 4095));
    assert_eq!(utf16_peer.calls[1].0, 4095);

    let mut scalar_peer = PeerText::new(&page_sized, OffsetEncoding::UnicodeScalar);
    assert_eq!(
        text_readback_matches(&mut scalar_peer, &page_sized, EDITABLE_TEXT_READ_CHUNK_UNITS),
        Ok(true)
    );
    assert_eq!(scalar_peer.calls[0], (0, 4096));

    // Smaller chunks never land inside a surrogate pair and still verify both
    // page-sized peers.
    for chunk in [64, 127, 1024] {
        for encoding in [OffsetEncoding::UnicodeScalar, OffsetEncoding::Utf16CodeUnit] {
            let mut peer = PeerText::new(&page_sized, encoding);
            assert_eq!(
                text_readback_matches(&mut peer, &page_sized, chunk),
                Ok(true),
                "{encoding:?} chunk={chunk}"
            );
            if encoding == OffsetEncoding::Utf16CodeUnit {
                for &(start, end) in &peer.calls {
                    assert!(
                        utf16_offset_to_scalar(&page_sized, start as usize).is_some()
                            && utf16_offset_to_scalar(&page_sized, end as usize).is_some(),
                        "chunk boundary {start}..{end} split a surrogate pair"
                    );
                }
            }
        }
    }

    // One-unit chunks must advance over every astral scalar instead of
    // shrinking a chunk to nothing.
    for text in ["🦀", "🦀a", "a🦀", "🦀🦀", "a🦀b🦀c"] {
        for chunk in [0, 1] {
            let mut peer = PeerText::new(text, OffsetEncoding::Utf16CodeUnit);
            assert_eq!(
                text_readback_matches(&mut peer, text, chunk),
                Ok(true),
                "{text:?} chunk={chunk}"
            );
            assert_eq!(
                peer.calls[0].1 - peer.calls[0].0,
                if text.starts_with('🦀') { 2 } else { 1 },
                "{text:?} chunk={chunk}"
            );
            assert!(peer.calls.len() <= text.encode_utf16().count());
        }
    }

    // Every chunk boundary in a multi-astral string is a scalar boundary.
    let mixed = "x🦀y𐐷z🧪";
    for chunk in 2..8 {
        let mut peer = PeerText::new(mixed, OffsetEncoding::Utf16CodeUnit);
        assert_eq!(
            text_readback_matches(&mut peer, mixed, chunk),
            Ok(true),
            "chunk={chunk}"
        );
        for &(start, end) in &peer.calls {
            assert!(utf16_offset_to_scalar(mixed, start as usize).is_some());
            assert!(utf16_offset_to_scalar(mixed, end as usize).is_some());
        }
    }
}

#[test]
fn offset_conversion_matrix_round_trips_and_rejects_surrogate_interiors() {
    let single_astral = "🦀";
    let cases = TEXT_CASES
        .iter()
        .map(|(_, text)| *text)
        .chain(std::iter::once(single_astral))
        .chain(std::iter::once(""));

    for text in cases {
        let scalars = text.chars().count();
        let mut expected_utf16 = 0usize;
        for (scalar, character) in text.chars().enumerate() {
            assert_eq!(
                scalar_offset_to_utf16(text, scalar),
                Some(expected_utf16),
                "{text:?} scalar={scalar}"
            );
            assert_eq!(
                utf16_offset_to_scalar(text, expected_utf16),
                Some(scalar),
                "{text:?} utf16={expected_utf16}"
            );
            if character.len_utf16() == 2 {
                assert_eq!(
                    utf16_offset_to_scalar(text, expected_utf16 + 1),
                    None,
                    "{text:?}: interior of {character:?} must be rejected"
                );
            } else {
                assert_eq!(
                    utf16_offset_to_scalar(text, expected_utf16 + 1),
                    Some(scalar + 1),
                    "{text:?} scalar={scalar}"
                );
            }
            expected_utf16 += character.len_utf16();
        }
        assert_eq!(scalar_offset_to_utf16(text, scalars), Some(expected_utf16));
        assert_eq!(utf16_offset_to_scalar(text, expected_utf16), Some(scalars));
        assert_eq!(scalar_offset_to_utf16(text, scalars + 1), None);
        assert_eq!(utf16_offset_to_scalar(text, expected_utf16 + 1), None);
    }
}

#[test]
fn password_matrix_never_reads_the_text_source() {
    let bullets = "•".repeat(8);
    let mut cases: Vec<&str> = TEXT_CASES.iter().map(|(_, text)| *text).collect();
    cases.push(bullets.as_str());
    cases.push("hunter2");
    cases.push("");
    for text in cases {
        for max_attempts in [0, 1, 3, 8] {
            for encoding in [OffsetEncoding::UnicodeScalar, OffsetEncoding::Utf16CodeUnit] {
                let mut peer = PeerText::new(text, encoding);
                peer.fail_count = Some(EditableTextReadbackError::TimedOut);
                peer.fail_get = Some(EditableTextReadbackError::Failed);
                assert_eq!(
                    verify_editable_text_sync(true, &mut peer, text, max_attempts),
                    EditableTextSetOutcome::PasswordUnverifiable,
                    "{text:?} attempts={max_attempts} {encoding:?}"
                );
                assert_eq!(peer.count_reads, 0);
                assert!(peer.calls.is_empty());
            }
        }
    }
}

#[test]
fn preview_truncation_matrix_stays_on_scalar_boundaries() {
    for (name, text) in TEXT_CASES {
        let (preview, truncated) = truncate_readback_preview(text);
        let scalars = text.chars().count();
        assert_eq!(truncated, scalars > MAX_REPORTED_READBACK_CHARS, "{name}");
        assert_eq!(
            preview.chars().count(),
            scalars.min(MAX_REPORTED_READBACK_CHARS),
            "{name}"
        );
        if truncated {
            assert!(text.starts_with(&preview), "{name}");
        } else {
            assert_eq!(preview, *text, "{name}");
        }
    }

    let page_sized = format!("{}🦀é{}", "a".repeat(4095), "内容\n".repeat(1200));
    let (preview, truncated) = truncate_readback_preview(&page_sized);
    assert!(truncated);
    assert_eq!(preview.chars().count(), MAX_REPORTED_READBACK_CHARS);
    assert!(page_sized.starts_with(&preview));

    let astral = "🦀".repeat(300);
    let (preview, truncated) = truncate_readback_preview(&astral);
    assert!(truncated);
    assert_eq!(preview, "🦀".repeat(MAX_REPORTED_READBACK_CHARS));
    assert_eq!(preview.encode_utf16().count(), MAX_REPORTED_READBACK_CHARS * 2);

    // Exactly 256 scalars stays intact even when the last scalar is astral.
    let exact = format!("{}🦀", "a".repeat(MAX_REPORTED_READBACK_CHARS - 1));
    assert_eq!(exact.chars().count(), MAX_REPORTED_READBACK_CHARS);
    assert_eq!(truncate_readback_preview(&exact), (exact.clone(), false));
    let over = format!("{exact}z");
    let (preview, truncated) = truncate_readback_preview(&over);
    assert!(truncated);
    assert_eq!(preview, exact);
}

#[test]
fn failure_timeout_and_retry_matrix_reports_structured_outcomes() {
    for text in ["ascii retry target", "🦀 matrix retry 𐐷"] {
        for encoding in [OffsetEncoding::UnicodeScalar, OffsetEncoding::Utf16CodeUnit] {
            let context = format!("{text:?} {encoding:?}");

            // Character-count failures are terminal and not retried.
            for (error, expected) in [
                (
                    EditableTextReadbackError::Failed,
                    EditableTextSetOutcome::ReadbackFailed,
                ),
                (
                    EditableTextReadbackError::TimedOut,
                    EditableTextSetOutcome::ReadbackTimedOut,
                ),
            ] {
                let mut peer = PeerText::new(text, encoding);
                peer.fail_count = Some(error);
                assert_eq!(
                    verify_editable_text_sync(false, &mut peer, text, 3),
                    expected,
                    "{context} count error"
                );
                assert_eq!(peer.count_reads, 1, "{context}");
                assert!(peer.calls.is_empty(), "{context}");

                let mut peer = PeerText::new(text, encoding);
                peer.fail_get = Some(error);
                assert_eq!(
                    verify_editable_text_sync(false, &mut peer, text, 3),
                    expected,
                    "{context} get_text error"
                );
                assert_eq!(peer.count_reads, 1, "{context}");
                assert_eq!(peer.calls.len(), 1, "{context}");
            }

            let mut peer = PeerText::new(text, encoding);
            peer.negative_count = true;
            assert_eq!(
                verify_editable_text_sync(false, &mut peer, text, 3),
                EditableTextSetOutcome::ReadbackFailed,
                "{context} negative count"
            );
            assert_eq!(peer.count_reads, 1, "{context}");
            assert!(peer.calls.is_empty(), "{context}");

            // Publication after N count reads verifies only when an attempt
            // reaches N; the attempt cap is clamped to at least one.
            for publish_at in 1..=3 {
                for max_attempts in 0..=4 {
                    let attempts = max_attempts.max(1);
                    let mut peer = PeerText::new("stale", encoding);
                    peer.publish = Some((publish_at, text.to_string()));
                    let expected = if attempts >= publish_at {
                        EditableTextSetOutcome::Verified
                    } else {
                        EditableTextSetOutcome::MismatchAfterDeadline
                    };
                    assert_eq!(
                        verify_editable_text_sync(false, &mut peer, text, max_attempts),
                        expected,
                        "{context} publish_at={publish_at} attempts={attempts}"
                    );
                    assert_eq!(
                        peer.count_reads,
                        attempts.min(publish_at),
                        "{context} publish_at={publish_at} attempts={attempts}"
                    );
                }
            }

            // A persistent same-length mismatch uses every attempt and quotes
            // one read per attempt.
            let mut stored = String::new();
            let mut replaced = false;
            for ch in text.chars() {
                if !replaced && ch.is_ascii_alphabetic() {
                    stored.push(if ch == '!' { '?' } else { '!' });
                    replaced = true;
                } else {
                    stored.push(ch);
                }
            }
            assert!(replaced);
            assert_eq!(stored.chars().count(), text.chars().count());
            assert_eq!(stored.encode_utf16().count(), text.encode_utf16().count());
            let mut peer = PeerText::new(&stored, encoding);
            assert_eq!(
                verify_editable_text_sync(false, &mut peer, text, 4),
                EditableTextSetOutcome::MismatchAfterDeadline,
                "{context} persistent mismatch"
            );
            assert_eq!(peer.count_reads, 4, "{context}");
            assert_eq!(peer.calls.len(), 4, "{context}");
        }
    }
}

// ---------------------------------------------------------------------------
// macOS window scoping (src/desktop/macos/window_scope.rs)
// ---------------------------------------------------------------------------

fn panel_service_mismatch() -> WindowOwner {
    WindowOwner::ForeignPid {
        owner_pid: 900,
        owner_app_name: "Open and Save Panel Service".into(),
    }
}

#[test]
fn macos_window_scope_same_pid_windows_keep_menu_bar_and_dialogs_drop_it() {
    let never_called = || -> WindowOwner { panic!("owner lookup must be skipped when a candidate claims the id") };

    // Normal same-PID windows: the menu bar stays, only the requested window is
    // walked, and sibling windows are left out.
    let windows = [
        TopLevelCandidate::new("AXMenuBar", None),
        TopLevelCandidate::new("AXWindow", Some(11)).with_subrole("AXStandardWindow"),
        TopLevelCandidate::new("AXWindow", Some(22)).with_subrole("AXStandardWindow"),
        TopLevelCandidate::new("AXWindow", Some(33)).with_subrole("AXStandardWindow"),
    ];
    let decision = decide_window_scope(&windows, 22, None, never_called);
    assert_eq!(decision.scope, WindowScope::Matched);
    assert!(decision.scope.is_matched());
    assert_eq!(decision.walk, vec![0, 2]);
    let decision = decide_window_scope(&windows, 11, None, never_called);
    assert_eq!(decision.scope, WindowScope::Matched);
    assert_eq!(decision.walk, vec![0, 1]);

    // A matched normal window still keeps a sibling top-level sheet.
    let with_sheet = [
        TopLevelCandidate::new("AXMenuBar", None),
        TopLevelCandidate::new("AXSheet", None),
        TopLevelCandidate::new("AXWindow", Some(11)),
    ];
    let decision = decide_window_scope(&with_sheet, 11, None, never_called);
    assert_eq!(decision.scope, WindowScope::Matched);
    assert_eq!(decision.walk, vec![0, 1, 2]);

    // Dialogs, system dialogs, sheets and AppKit file panels exclude the menu bar.
    let dialog_variants = [
        TopLevelCandidate::new("AXWindow", Some(22)).with_subrole("AXDialog"),
        TopLevelCandidate::new("AXWindow", Some(22)).with_subrole("AXSystemDialog"),
        TopLevelCandidate::new("AXWindow", Some(22)).with_subrole("AXSheet"),
        TopLevelCandidate::new("AXWindow", Some(22))
            .with_subrole("AXStandardWindow")
            .with_identifier("open-panel"),
        TopLevelCandidate::new("AXWindow", Some(22))
            .with_subrole("AXStandardWindow")
            .with_identifier("save-panel"),
    ];
    for dialog in dialog_variants {
        assert!(dialog.is_dialog_like(), "{dialog:?}");
        let candidates = [
            TopLevelCandidate::new("AXMenuBar", None),
            TopLevelCandidate::new("AXWindow", Some(11)).with_subrole("AXStandardWindow"),
            dialog.clone(),
        ];
        let decision = decide_window_scope(&candidates, 22, None, never_called);
        assert_eq!(decision.scope, WindowScope::Matched, "{dialog:?}");
        assert_eq!(decision.walk, vec![2], "{dialog:?}");
    }
    assert!(
        !TopLevelCandidate::new("AXWindow", Some(11))
            .with_subrole("AXStandardWindow")
            .is_dialog_like()
    );
    assert!(!TopLevelCandidate::new("AXMenuBar", None).is_dialog_like());

    // A sheet's own id walks only the sheet, never the menu bar or its parent.
    let sheet_candidates = [
        TopLevelCandidate::new("AXMenuBar", None),
        TopLevelCandidate::new("AXSheet", None),
        TopLevelCandidate::new("AXWindow", Some(11)),
        TopLevelCandidate::new("AXWindow", Some(167)),
        TopLevelCandidate::new("AXSheet", Some(15304)),
    ];
    let decision = decide_window_scope(&sheet_candidates, 15304, None, never_called);
    assert_eq!(decision.scope, WindowScope::Matched);
    assert_eq!(decision.walk, vec![4]);
    let decision = decide_window_scope(&sheet_candidates[..4], 167, None, never_called);
    assert_eq!(decision.scope, WindowScope::Matched);
    assert_eq!(decision.walk, vec![0, 1, 3]);
}

#[test]
fn macos_window_scope_unresolved_and_foreign_ids_walk_nothing() {
    let candidates = [
        TopLevelCandidate::new("AXMenuBar", None),
        TopLevelCandidate::new("AXSheet", None),
        TopLevelCandidate::new("AXWindow", Some(11)),
        // ViewBridge-remoted panel window whose AX window id SPI failed.
        TopLevelCandidate::new("AXWindow", None),
    ];
    let owners = [
        (
            "same-pid unresolved",
            WindowOwner::SamePid,
            WindowScope::AxUnresolved {
                ax_window_count: 2,
                ax_windows_error: None,
            },
        ),
        ("not found", WindowOwner::Unknown, WindowScope::NotFound),
        (
            "owner pid mismatch",
            panel_service_mismatch(),
            WindowScope::OwnerPidMismatch {
                owner_pid: 900,
                owner_app_name: "Open and Save Panel Service".into(),
            },
        ),
    ];
    for (label, owner, expected) in owners {
        let decision = decide_window_scope(&candidates, 67340, None, || owner.clone());
        assert_eq!(decision.scope, expected, "{label}");
        assert!(!decision.scope.is_matched(), "{label}");
        assert!(
            decision.walk.is_empty(),
            "{label}: failure scopes must never walk the menu bar"
        );
    }

    // An AXWindows read error survives when no AX window claims the id.
    let menu_only = [TopLevelCandidate::new("AXMenuBar", None)];
    let decision = decide_window_scope(&menu_only, 67340, Some(K_AX_ERROR_CANNOT_COMPLETE), || {
        WindowOwner::SamePid
    });
    assert_eq!(
        decision.scope,
        WindowScope::AxUnresolved {
            ax_window_count: 0,
            ax_windows_error: Some(K_AX_ERROR_CANNOT_COMPLETE),
        }
    );
    assert!(decision.walk.is_empty());

    // A top-level sheet without the requested id is not a wildcard.
    let sheet_only = [
        TopLevelCandidate::new("AXSheet", None),
        TopLevelCandidate::new("AXMenuBar", None),
    ];
    let decision = decide_window_scope(&sheet_only, 67340, None, || WindowOwner::SamePid);
    assert_eq!(
        decision.scope,
        WindowScope::AxUnresolved {
            ax_window_count: 0,
            ax_windows_error: None,
        }
    );
    assert!(decision.walk.is_empty());

    // Empty candidate list never walks anything for any owner.
    for owner in [WindowOwner::SamePid, WindowOwner::Unknown, panel_service_mismatch()] {
        let decision = decide_window_scope(&[], 11, None, || owner.clone());
        assert!(!decision.scope.is_matched());
        assert!(decision.walk.is_empty());
    }

    assert_eq!(scope_from_owner(&WindowOwner::SamePid), None);
    assert_eq!(scope_from_owner(&WindowOwner::Unknown), Some(WindowScope::NotFound));
    assert_eq!(
        scope_from_owner(&panel_service_mismatch()),
        Some(WindowScope::OwnerPidMismatch {
            owner_pid: 900,
            owner_app_name: "Open and Save Panel Service".into(),
        })
    );
}

// ---------------------------------------------------------------------------
// macOS background segmented input (src/desktop/macos/background_keyboard.rs)
// ---------------------------------------------------------------------------

fn focus_target() -> FocusTarget {
    FocusTarget {
        process: ProcessIdentity {
            pid: 4242,
            start_token: 77,
        },
        window_id: 0x1111,
        element_id: 0x2222,
    }
}

fn next_bool(queue: &RefCell<VecDeque<bool>>) -> bool {
    let mut queue = queue.borrow_mut();
    if queue.len() > 1
        && let Some(value) = queue.pop_front()
    {
        return value;
    }
    queue.front().copied().unwrap_or(false)
}

fn next_focus(queue: &RefCell<VecDeque<Option<(u32, u64)>>>) -> Option<(u32, u64)> {
    let mut queue = queue.borrow_mut();
    if queue.len() > 1
        && let Some(value) = queue.pop_front()
    {
        return value;
    }
    queue.front().copied().flatten()
}

struct ScriptedGuard {
    granted: RefCell<VecDeque<bool>>,
    alive: RefCell<VecDeque<bool>>,
    focus: RefCell<VecDeque<Option<(u32, u64)>>>,
    access_reads: Cell<usize>,
    alive_reads: Cell<usize>,
    focus_reads: Cell<usize>,
}

impl ScriptedGuard {
    fn holding(target: FocusTarget) -> Self {
        Self {
            granted: RefCell::new(VecDeque::from([true])),
            alive: RefCell::new(VecDeque::from([true])),
            focus: RefCell::new(VecDeque::from([Some((target.window_id, target.element_id))])),
            access_reads: Cell::new(0),
            alive_reads: Cell::new(0),
            focus_reads: Cell::new(0),
        }
    }

    fn with_granted(self, values: impl IntoIterator<Item = bool>) -> Self {
        *self.granted.borrow_mut() = values.into_iter().collect();
        self
    }

    fn with_alive(self, values: impl IntoIterator<Item = bool>) -> Self {
        *self.alive.borrow_mut() = values.into_iter().collect();
        self
    }

    fn with_focus(self, values: impl IntoIterator<Item = Option<(u32, u64)>>) -> Self {
        *self.focus.borrow_mut() = values.into_iter().collect();
        self
    }
}

impl FocusGuard for ScriptedGuard {
    fn accessibility_granted(&self) -> bool {
        self.access_reads.set(self.access_reads.get() + 1);
        next_bool(&self.granted)
    }

    fn process_alive(&self, _identity: ProcessIdentity) -> bool {
        self.alive_reads.set(self.alive_reads.get() + 1);
        next_bool(&self.alive)
    }

    fn focused_window_and_element(&self, _pid: i32) -> Option<(u32, u64)> {
        self.focus_reads.set(self.focus_reads.get() + 1);
        next_focus(&self.focus)
    }
}

#[derive(Default)]
struct RecordingPidSink {
    chunks: Vec<(i32, Vec<u16>)>,
    chords: Vec<(i32, Vec<String>)>,
    chunk_attempts: usize,
    chord_attempts: usize,
    fail_chunk_at: Option<usize>,
    fail_chord: bool,
}

impl PidKeySink for RecordingPidSink {
    fn send_utf16_chunk(&mut self, pid: i32, chunk: &[u16]) -> Result<(), String> {
        self.chunk_attempts += 1;
        if self.fail_chunk_at == Some(self.chunk_attempts) {
            return Err("chunk rejected by sink".to_owned());
        }
        self.chunks.push((pid, chunk.to_vec()));
        Ok(())
    }

    fn send_key_chord(&mut self, pid: i32, chord: &[String]) -> Result<(), String> {
        self.chord_attempts += 1;
        if self.fail_chord {
            return Err("chord rejected by sink".to_owned());
        }
        self.chords.push((pid, chord.to_vec()));
        Ok(())
    }
}

fn assert_chunk_contract(chunks: &[Vec<u16>], expected: &str) {
    for chunk in chunks {
        assert!(!chunk.is_empty(), "chunks must never be empty");
        assert!(
            chunk.len() <= TEXT_CHUNK_UTF16,
            "chunk of {} units exceeds limit",
            chunk.len()
        );
        let first = chunk.first().copied().unwrap_or(0);
        let last = chunk.last().copied().unwrap_or(0);
        assert!(!(0xDC00..=0xDFFF).contains(&first), "chunk starts with a low surrogate");
        assert!(!(0xD800..=0xDBFF).contains(&last), "chunk ends with a high surrogate");
    }
    let units: Vec<u16> = chunks.iter().flatten().copied().collect();
    assert_eq!(
        String::from_utf16(&units).expect("chunks must form valid UTF-16"),
        expected
    );
}

#[test]
fn macos_background_keyboard_chunk_matrix_preserves_surrogate_boundaries() {
    assert_eq!(TEXT_CHUNK_UTF16, 32);
    assert_eq!(TEXT_CHUNK_BUDGET_MS, 400);
    assert_eq!(MAX_TEXT_UTF16, 1_000_000);

    // 31 ASCII units + surrogate pair: the pair starts a new chunk instead of
    // splitting across the 32-unit boundary.
    let text = format!("{}😀tail", "a".repeat(TEXT_CHUNK_UTF16 - 1));
    let chunks = text_chunks(&text).expect("text fits chunk limits");
    assert_eq!(planned_chunk_count(&text), Ok(chunks.len()));
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].len(), 31);
    assert!(chunks[0].iter().all(|&unit| unit == u16::from(b'a')));
    assert_eq!(&chunks[1][..2], &[0xD83D, 0xDE00]);
    assert_eq!(chunks[1].len(), 6);
    assert_chunk_contract(&chunks, &text);

    // The pair fits exactly into 32 units when it occupies units 30 and 31.
    let exact = format!("{}😀b", "a".repeat(TEXT_CHUNK_UTF16 - 2));
    let chunks = text_chunks(&exact).expect("text fits chunk limits");
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].len(), TEXT_CHUNK_UTF16);
    assert_eq!(&chunks[0][30..32], &[0xD83D, 0xDE00]);
    assert_eq!(chunks[1], vec![u16::from(b'b')]);
    assert_chunk_contract(&chunks, &exact);

    for (sample, expected_chunks) in [
        (String::new(), 0usize),
        ("a".repeat(TEXT_CHUNK_UTF16), 1),
        ("a".repeat(TEXT_CHUNK_UTF16 + 1), 2),
        ("😀".repeat(TEXT_CHUNK_UTF16 / 2), 1),
        ("😀".repeat(TEXT_CHUNK_UTF16 / 2 + 1), 2),
        ("a🦀b".to_owned(), 1),
        (format!("{}{}", "x".repeat(31), "🦀🦀🦀"), 2),
    ] {
        let chunks = text_chunks(&sample).expect("text fits chunk limits");
        assert_eq!(chunks.len(), expected_chunks);
        assert_eq!(planned_chunk_count(&sample), Ok(expected_chunks));
        assert_chunk_contract(&chunks, &sample);
    }
    assert_eq!(text_chunks("").expect("empty text is valid"), Vec::<Vec<u16>>::new());
}

#[test]
fn macos_background_keyboard_preflight_rejects_oversized_and_expired_payloads() {
    let target = focus_target();
    let oversized = "x".repeat(MAX_TEXT_UTF16 + 1);
    assert_eq!(
        planned_chunk_count(&oversized),
        Err(BackgroundKeyboardError::TextTooLarge)
    );
    assert_eq!(text_chunks(&oversized), Err(BackgroundKeyboardError::TextTooLarge));
    assert_eq!(BackgroundKeyboardError::TextTooLarge.delivered_prefix(), None);
    assert_eq!(
        preflight_text(&oversized, u64::MAX),
        Err(BackgroundKeyboardError::TextTooLarge)
    );
    let surrogate_heavy = "😀".repeat(MAX_TEXT_UTF16 / 2 + 1);
    assert!(surrogate_heavy.encode_utf16().count() > MAX_TEXT_UTF16);
    assert_eq!(
        planned_chunk_count(&surrogate_heavy),
        Err(BackgroundKeyboardError::TextTooLarge)
    );

    // Exact UTF-16 limit and its exact deadline budget.
    let largest = "x".repeat(MAX_TEXT_UTF16);
    let total = MAX_TEXT_UTF16 / TEXT_CHUNK_UTF16;
    assert_eq!(planned_chunk_count(&largest), Ok(total));
    let required = TEXT_CHUNK_BUDGET_MS * total as u64;
    assert_eq!(preflight_text(&largest, required), Ok(total));
    let deadline = preflight_text(&largest, required - 1).expect_err("exact deadline must reject");
    assert_eq!(
        deadline,
        BackgroundKeyboardError::DeadlineExceeded {
            delivered_chunks: 0,
            total_chunks: total,
            required_ms: required,
            remaining_ms: required - 1,
        }
    );
    assert_eq!(deadline.delivered_prefix(), Some((0, total)));

    // Two-chunk deadline boundary.
    let two_chunks = "a".repeat(TEXT_CHUNK_UTF16 + 1);
    assert_eq!(preflight_text(&two_chunks, 2 * TEXT_CHUNK_BUDGET_MS), Ok(2));
    let deadline = preflight_text(&two_chunks, 2 * TEXT_CHUNK_BUDGET_MS - 1).expect_err("two-chunk deadline");
    assert_eq!(
        deadline,
        BackgroundKeyboardError::DeadlineExceeded {
            delivered_chunks: 0,
            total_chunks: 2,
            required_ms: 800,
            remaining_ms: 799,
        }
    );
    assert_eq!(deadline.delivered_prefix(), Some((0, 2)));

    // Guarded delivery sends nothing when preflight rejects the payload.
    let guard = ScriptedGuard::holding(target);
    let mut sink = RecordingPidSink::default();
    assert_eq!(
        type_text_guarded(&guard, &mut sink, target, &oversized, u64::MAX),
        Err(BackgroundKeyboardError::TextTooLarge)
    );
    let guarded_deadline =
        type_text_guarded(&guard, &mut sink, target, &two_chunks, 100).expect_err("guarded deadline");
    assert_eq!(
        guarded_deadline,
        BackgroundKeyboardError::DeadlineExceeded {
            delivered_chunks: 0,
            total_chunks: 2,
            required_ms: 800,
            remaining_ms: 100,
        }
    );
    assert_eq!(guarded_deadline.delivered_prefix(), Some((0, 2)));
    assert_eq!(sink.chunk_attempts, 0);
    assert_eq!(guard.focus_reads.get(), 0);
}

#[test]
fn macos_background_keyboard_permission_revocation_stops_delivery() {
    let target = focus_target();
    let multi_chunk = "a".repeat(2 * TEXT_CHUNK_UTF16 + 6);
    assert_eq!(text_chunks(&multi_chunk).expect("fits limits").len(), 3);

    // Revoked before the first chunk: nothing is sent and the failure still
    // carries the planned chunk total.
    let guard = ScriptedGuard::holding(target).with_granted([false]);
    let mut sink = RecordingPidSink::default();
    let pre_revoked = type_text_guarded(&guard, &mut sink, target, "hello", u64::MAX)
        .expect_err("permission revoked before first chunk");
    assert_eq!(
        pre_revoked,
        BackgroundKeyboardError::PermissionRevoked {
            setting: "Accessibility",
            delivered_chunks: 0,
            total_chunks: 1,
        }
    );
    assert_eq!(pre_revoked.delivered_prefix(), Some((0, 1)));
    assert_eq!(sink.chunk_attempts, 0);
    assert_eq!(guard.alive_reads.get(), 0);
    assert_eq!(guard.focus_reads.get(), 0);

    let multi_revoked = type_text_guarded(&guard, &mut sink, target, &multi_chunk, u64::MAX)
        .expect_err("permission revoked before multi-chunk delivery");
    assert_eq!(
        multi_revoked,
        BackgroundKeyboardError::PermissionRevoked {
            setting: "Accessibility",
            delivered_chunks: 0,
            total_chunks: 3,
        }
    );
    assert_eq!(multi_revoked.delivered_prefix(), Some((0, 3)));
    assert_eq!(sink.chunk_attempts, 0);

    // Revoked between chunk 1 and chunk 2: exactly one of three chunks is
    // delivered and the failure reports that prefix.
    let guard = ScriptedGuard::holding(target).with_granted([true, true, false]);
    let mut sink = RecordingPidSink::default();
    let between_first_and_second = type_text_guarded(&guard, &mut sink, target, &multi_chunk, u64::MAX)
        .expect_err("permission revoked between chunk 1 and chunk 2");
    assert_eq!(
        between_first_and_second,
        BackgroundKeyboardError::PermissionRevoked {
            setting: "Accessibility",
            delivered_chunks: 1,
            total_chunks: 3,
        }
    );
    assert_eq!(between_first_and_second.delivered_prefix(), Some((1, 3)));
    assert!(between_first_and_second.to_string().contains("1 of 3 chunks delivered"));
    assert_eq!(sink.chunk_attempts, 1);
    assert_eq!(sink.chunks.len(), 1);
    assert_eq!(guard.access_reads.get(), 3);
    assert_eq!(guard.focus_reads.get(), 1);

    // Revoked between chunk 2 and chunk 3: two of three chunks are delivered.
    let guard = ScriptedGuard::holding(target).with_granted([true, true, true, false]);
    let mut sink = RecordingPidSink::default();
    let before_third = type_text_guarded(&guard, &mut sink, target, &multi_chunk, u64::MAX)
        .expect_err("permission revoked before chunk 3");
    assert_eq!(
        before_third,
        BackgroundKeyboardError::PermissionRevoked {
            setting: "Accessibility",
            delivered_chunks: 2,
            total_chunks: 3,
        }
    );
    assert_eq!(before_third.delivered_prefix(), Some((2, 3)));
    assert_eq!(sink.chunk_attempts, 2);
    assert_eq!(sink.chunks.len(), 2);
    assert_eq!(guard.access_reads.get(), 4);
    assert_eq!(guard.focus_reads.get(), 2);
}

#[test]
fn macos_background_keyboard_mid_stream_guard_aborts() {
    let target = focus_target();
    let multi_chunk = "a".repeat(2 * TEXT_CHUNK_UTF16 + 6);

    // Same PID switches to another window between chunks: the first chunk is
    // delivered and the mismatch reports 1 of 3 chunks.
    let other_window = target.window_id + 55;
    let guard = ScriptedGuard::holding(target).with_focus([
        Some((target.window_id, target.element_id)),
        Some((other_window, target.element_id)),
    ]);
    let mut sink = RecordingPidSink::default();
    let mismatch = type_text_guarded(&guard, &mut sink, target, &multi_chunk, u64::MAX)
        .expect_err("window switched between chunks");
    assert_eq!(
        mismatch,
        BackgroundKeyboardError::WindowMismatch {
            expected_window_id: target.window_id,
            actual_window_id: Some(other_window),
            delivered_chunks: 1,
            total_chunks: 3,
        }
    );
    assert_eq!(mismatch.delivered_prefix(), Some((1, 3)));
    assert!(mismatch.to_string().contains("1 of 3 chunks delivered"));
    assert_eq!(sink.chunk_attempts, 1);
    assert_eq!(sink.chunks.len(), 1);
    assert_eq!(guard.focus_reads.get(), 2);

    // A second window switch after two chunks reports 2 of 3.
    let guard = ScriptedGuard::holding(target).with_focus([
        Some((target.window_id, target.element_id)),
        Some((target.window_id, target.element_id)),
        Some((other_window, target.element_id)),
    ]);
    let mut sink = RecordingPidSink::default();
    let late_mismatch = type_text_guarded(&guard, &mut sink, target, &multi_chunk, u64::MAX)
        .expect_err("window switched before chunk 3");
    assert_eq!(
        late_mismatch,
        BackgroundKeyboardError::WindowMismatch {
            expected_window_id: target.window_id,
            actual_window_id: Some(other_window),
            delivered_chunks: 2,
            total_chunks: 3,
        }
    );
    assert_eq!(late_mismatch.delivered_prefix(), Some((2, 3)));
    assert_eq!(sink.chunk_attempts, 2);
    assert_eq!(sink.chunks.len(), 2);
    assert_eq!(guard.focus_reads.get(), 3);

    // Mid-stream focus drift inside the same window reports exact progress.
    let guard = ScriptedGuard::holding(target).with_focus([
        Some((target.window_id, target.element_id)),
        Some((target.window_id, target.element_id)),
        Some((target.window_id, target.element_id + 9)),
    ]);
    let mut sink = RecordingPidSink::default();
    let focus_lost = type_text_guarded(&guard, &mut sink, target, &multi_chunk, u64::MAX)
        .expect_err("focus moved to another element");
    assert_eq!(
        focus_lost,
        BackgroundKeyboardError::FocusLost {
            delivered_chunks: 2,
            total_chunks: 3,
        }
    );
    assert_eq!(focus_lost.delivered_prefix(), Some((2, 3)));
    assert_eq!(sink.chunk_attempts, 2);
    assert_eq!(sink.chunks.len(), 2);
    assert_eq!(guard.focus_reads.get(), 3);

    // Focus disappearing mid-stream also reports delivered/total progress.
    let two_chunks = "a".repeat(TEXT_CHUNK_UTF16 + 1);
    let guard = ScriptedGuard::holding(target).with_focus([Some((target.window_id, target.element_id)), None]);
    let mut sink = RecordingPidSink::default();
    let focus_gone =
        type_text_guarded(&guard, &mut sink, target, &two_chunks, u64::MAX).expect_err("focused window disappeared");
    assert_eq!(
        focus_gone,
        BackgroundKeyboardError::FocusLost {
            delivered_chunks: 1,
            total_chunks: 2,
        }
    );
    assert_eq!(focus_gone.delivered_prefix(), Some((1, 2)));
    assert_eq!(sink.chunk_attempts, 1);

    // Process exit before and during delivery reports the exact prefix.
    let guard = ScriptedGuard::holding(target).with_alive([false]);
    let mut sink = RecordingPidSink::default();
    let exited_before =
        type_text_guarded(&guard, &mut sink, target, "hello", u64::MAX).expect_err("process exited before first chunk");
    assert_eq!(
        exited_before,
        BackgroundKeyboardError::ProcessExited {
            pid: target.process.pid,
            delivered_chunks: 0,
            total_chunks: 1,
        }
    );
    assert_eq!(exited_before.delivered_prefix(), Some((0, 1)));
    assert_eq!(sink.chunk_attempts, 0);

    let guard = ScriptedGuard::holding(target).with_alive([true, false]);
    let mut sink = RecordingPidSink::default();
    let exited_mid = type_text_guarded(&guard, &mut sink, target, &multi_chunk, u64::MAX)
        .expect_err("process exited between chunks");
    assert_eq!(
        exited_mid,
        BackgroundKeyboardError::ProcessExited {
            pid: target.process.pid,
            delivered_chunks: 1,
            total_chunks: 3,
        }
    );
    assert_eq!(exited_mid.delivered_prefix(), Some((1, 3)));
    assert_eq!(sink.chunk_attempts, 1);

    let guard = ScriptedGuard::holding(target).with_alive([true, true, false]);
    let mut sink = RecordingPidSink::default();
    let exited_late = type_text_guarded(&guard, &mut sink, target, &multi_chunk, u64::MAX)
        .expect_err("process exited before chunk 3");
    assert_eq!(
        exited_late,
        BackgroundKeyboardError::ProcessExited {
            pid: target.process.pid,
            delivered_chunks: 2,
            total_chunks: 3,
        }
    );
    assert_eq!(exited_late.delivered_prefix(), Some((2, 3)));
    assert_eq!(sink.chunk_attempts, 2);
}

#[test]
fn macos_background_keyboard_delivery_report_and_sink_failure_progress() {
    let target = focus_target();
    let text = format!("{}😀{}", "a".repeat(31), "b".repeat(38));
    let expected_chunks = text_chunks(&text).expect("fits limits");
    assert_eq!(expected_chunks.len(), 3);

    let guard = ScriptedGuard::holding(target);
    let mut sink = RecordingPidSink::default();
    let report = type_text_guarded(&guard, &mut sink, target, &text, 3 * TEXT_CHUNK_BUDGET_MS)
        .expect("guarded delivery succeeds");
    assert_eq!(
        report,
        BackgroundDeliveryReport {
            delivered_chunks: 3,
            total_chunks: 3,
            target_pid: target.process.pid,
            target_window_id: target.window_id,
        }
    );
    assert_eq!(sink.chunk_attempts, 3);
    assert_eq!(
        sink.chunks.iter().map(|(_, chunk)| chunk.clone()).collect::<Vec<_>>(),
        expected_chunks
    );
    assert!(sink.chunks.iter().all(|(pid, _)| *pid == target.process.pid));
    assert_eq!(guard.access_reads.get(), 4);
    assert_eq!(guard.alive_reads.get(), 3);
    assert_eq!(guard.focus_reads.get(), 3);

    // Empty payload preflights with zero chunks and touches nothing.
    let mut sink = RecordingPidSink::default();
    let report = type_text_guarded(&guard, &mut sink, target, "", 0).expect("empty payload");
    assert_eq!(
        report,
        BackgroundDeliveryReport {
            delivered_chunks: 0,
            total_chunks: 0,
            target_pid: target.process.pid,
            target_window_id: target.window_id,
        }
    );
    assert_eq!(sink.chunk_attempts, 0);

    // Sink failure reports the delivered prefix.
    let guard = ScriptedGuard::holding(target);
    let mut sink = RecordingPidSink {
        fail_chunk_at: Some(2),
        ..Default::default()
    };
    let sink_failed = type_text_guarded(&guard, &mut sink, target, &text, u64::MAX).expect_err("sink failure");
    assert_eq!(
        sink_failed,
        BackgroundKeyboardError::SinkFailed {
            reason: "chunk rejected by sink".to_owned(),
            delivered_chunks: 1,
            total_chunks: 3,
        }
    );
    assert_eq!(sink_failed.delivered_prefix(), Some((1, 3)));
    assert_eq!(sink.chunk_attempts, 2);
    assert_eq!(sink.chunks.len(), 1);
}

#[test]
fn macos_background_keyboard_chord_and_focus_gate_matrix() {
    let target = focus_target();
    let wrong_window = target.window_id + 7;
    let chord = vec!["cmd".to_owned(), "c".to_owned()];

    // holds_focus requires granted permission, a live process and the exact target.
    let guard = ScriptedGuard::holding(target);
    assert_eq!(holds_focus(&guard, target), Ok(true));
    assert_eq!(guard.focus_reads.get(), 1);
    let wrong_window_guard = ScriptedGuard::holding(target).with_focus([Some((wrong_window, target.element_id))]);
    assert_eq!(holds_focus(&wrong_window_guard, target), Ok(false));
    let wrong_element_guard =
        ScriptedGuard::holding(target).with_focus([Some((target.window_id, target.element_id + 1))]);
    assert_eq!(holds_focus(&wrong_element_guard, target), Ok(false));
    let no_focus_guard = ScriptedGuard::holding(target).with_focus([None]);
    assert_eq!(holds_focus(&no_focus_guard, target), Ok(false));
    let revoked = ScriptedGuard::holding(target).with_granted([false]);
    let revoked_error = holds_focus(&revoked, target).expect_err("revoked holds_focus");
    assert_eq!(
        revoked_error,
        BackgroundKeyboardError::PermissionRevoked {
            setting: "Accessibility",
            delivered_chunks: 0,
            total_chunks: 0,
        }
    );
    assert_eq!(revoked_error.delivered_prefix(), Some((0, 0)));
    assert_eq!(revoked.focus_reads.get(), 0);
    let exited = ScriptedGuard::holding(target).with_alive([false]);
    assert_eq!(holds_focus(&exited, target), Ok(false));
    assert_eq!(exited.focus_reads.get(), 0);

    // press_chord_guarded success.
    let guard = ScriptedGuard::holding(target);
    let mut sink = RecordingPidSink::default();
    assert_eq!(press_chord_guarded(&guard, &mut sink, target, &chord), Ok(()));
    assert_eq!(sink.chord_attempts, 1);
    assert_eq!(sink.chords, vec![(target.process.pid, chord.clone())]);
    assert_eq!(guard.access_reads.get(), 1);
    assert_eq!(guard.alive_reads.get(), 1);
    assert_eq!(guard.focus_reads.get(), 1);

    // Every guard failure aborts before the sink is touched and reports 0 of 1.
    let failing_guards: Vec<(ScriptedGuard, BackgroundKeyboardError)> = vec![
        (
            ScriptedGuard::holding(target).with_granted([false]),
            BackgroundKeyboardError::PermissionRevoked {
                setting: "Accessibility",
                delivered_chunks: 0,
                total_chunks: 1,
            },
        ),
        (
            ScriptedGuard::holding(target).with_alive([false]),
            BackgroundKeyboardError::ProcessExited {
                pid: target.process.pid,
                delivered_chunks: 0,
                total_chunks: 1,
            },
        ),
        (
            ScriptedGuard::holding(target).with_focus([Some((wrong_window, target.element_id))]),
            BackgroundKeyboardError::WindowMismatch {
                expected_window_id: target.window_id,
                actual_window_id: Some(wrong_window),
                delivered_chunks: 0,
                total_chunks: 1,
            },
        ),
        (
            ScriptedGuard::holding(target).with_focus([Some((target.window_id, target.element_id + 1))]),
            BackgroundKeyboardError::FocusLost {
                delivered_chunks: 0,
                total_chunks: 1,
            },
        ),
        (
            ScriptedGuard::holding(target).with_focus([None]),
            BackgroundKeyboardError::FocusLost {
                delivered_chunks: 0,
                total_chunks: 1,
            },
        ),
    ];
    for (guard, expected) in failing_guards {
        assert_eq!(expected.delivered_prefix(), Some((0, 1)), "{expected:?}");
        let mut sink = RecordingPidSink::default();
        assert_eq!(press_chord_guarded(&guard, &mut sink, target, &chord), Err(expected));
        assert_eq!(sink.chord_attempts, 0);
        assert!(sink.chords.is_empty());
    }

    // Invalid pid, non-positive pid, and sink failure.
    for pid in [0, -1] {
        let invalid = FocusTarget {
            process: ProcessIdentity {
                pid,
                start_token: target.process.start_token,
            },
            ..target
        };
        let guard = ScriptedGuard::holding(target);
        let mut sink = RecordingPidSink::default();
        let invalid_pid = press_chord_guarded(&guard, &mut sink, invalid, &chord).expect_err("non-positive pid");
        assert_eq!(
            invalid_pid,
            BackgroundKeyboardError::ProcessExited {
                pid,
                delivered_chunks: 0,
                total_chunks: 1,
            }
        );
        assert_eq!(invalid_pid.delivered_prefix(), Some((0, 1)));
        assert_eq!(sink.chord_attempts, 0);
        assert_eq!(guard.alive_reads.get(), 0);
        assert_eq!(guard.focus_reads.get(), 0);
    }
    let guard = ScriptedGuard::holding(target);
    let mut sink = RecordingPidSink {
        fail_chord: true,
        ..Default::default()
    };
    let sink_failed = press_chord_guarded(&guard, &mut sink, target, &chord).expect_err("chord sink failure");
    assert_eq!(
        sink_failed,
        BackgroundKeyboardError::SinkFailed {
            reason: "chord rejected by sink".to_owned(),
            delivered_chunks: 0,
            total_chunks: 1,
        }
    );
    assert_eq!(sink_failed.delivered_prefix(), Some((0, 1)));
    assert_eq!(sink.chord_attempts, 1);
}

// ---------------------------------------------------------------------------
// Linux Wayland compositor routing and capabilities (compositor.rs)
// ---------------------------------------------------------------------------

fn compositor_matrix() -> Vec<(&'static str, SessionEnv<'static>, CompositorKind)> {
    vec![
        (
            "x11",
            SessionEnv {
                xdg_session_type: Some("x11"),
                display: Some(":0"),
                xdg_current_desktop: Some("GNOME"),
                ..SessionEnv::default()
            },
            CompositorKind::X11,
        ),
        (
            "gnome",
            SessionEnv {
                xdg_session_type: Some("wayland"),
                wayland_display: Some("wayland-0"),
                display: Some(":0"),
                xdg_current_desktop: Some("ubuntu:GNOME"),
                ..SessionEnv::default()
            },
            CompositorKind::Gnome,
        ),
        (
            "kde",
            SessionEnv {
                xdg_session_type: Some("wayland"),
                wayland_display: Some("wayland-0"),
                xdg_current_desktop: Some("KDE"),
                kde_full_session: Some("true"),
                ..SessionEnv::default()
            },
            CompositorKind::Kde,
        ),
        (
            "sway",
            SessionEnv {
                xdg_session_type: Some("wayland"),
                wayland_display: Some("wayland-0"),
                xdg_current_desktop: Some("sway"),
                ..SessionEnv::default()
            },
            CompositorKind::Sway,
        ),
        (
            "hyprland",
            SessionEnv {
                xdg_session_type: Some("wayland"),
                wayland_display: Some("wayland-0"),
                xdg_current_desktop: Some("Hyprland"),
                ..SessionEnv::default()
            },
            CompositorKind::Hyprland,
        ),
        (
            "cosmic",
            SessionEnv {
                xdg_session_type: Some("wayland"),
                wayland_display: Some("wayland-0"),
                xdg_current_desktop: Some("COSMIC"),
                ..SessionEnv::default()
            },
            CompositorKind::Cosmic,
        ),
        (
            "unknown",
            SessionEnv {
                xdg_session_type: Some("wayland"),
                wayland_display: Some("wayland-1"),
                ..SessionEnv::default()
            },
            CompositorKind::Unknown,
        ),
    ]
}

#[test]
fn linux_compositor_routing_and_honest_capabilities_matrix() {
    let matrix = compositor_matrix();
    for (name, env, expected) in &matrix {
        assert_eq!(detect_compositor(env), *expected, "{name}");
    }

    // DESKTOP_SESSION fallback and DISPLAY-only X11 evidence.
    assert_eq!(
        detect_compositor(&SessionEnv {
            desktop_session: Some("/usr/share/wayland-sessions/plasma.desktop"),
            ..SessionEnv::default()
        }),
        CompositorKind::Kde
    );
    assert_eq!(
        detect_compositor(&SessionEnv {
            display: Some(":0"),
            ..SessionEnv::default()
        }),
        CompositorKind::X11
    );
    assert_eq!(detect_compositor(&SessionEnv::default()), CompositorKind::Unknown);
    // Explicit XDG_SESSION_TYPE=x11 keeps X11 even with Wayland-looking variables.
    assert_eq!(
        detect_compositor(&SessionEnv {
            xdg_session_type: Some("x11"),
            display: Some(":0"),
            hyprland_signature: Some("_leak"),
            xdg_current_desktop: Some("Hyprland"),
            ..SessionEnv::default()
        }),
        CompositorKind::X11
    );

    // Runtime signatures outrank leaked KDE session variables.
    let leaked_kde = |extra: SessionEnv<'static>| SessionEnv {
        xdg_session_type: Some("wayland"),
        xdg_current_desktop: Some("KDE"),
        desktop_session: Some("plasma"),
        kde_full_session: Some("true"),
        display: Some(":0"),
        ..extra
    };
    assert_eq!(
        detect_compositor(&leaked_kde(SessionEnv {
            hyprland_signature: Some("_abc123"),
            ..SessionEnv::default()
        })),
        CompositorKind::Hyprland
    );
    assert_eq!(
        detect_compositor(&leaked_kde(SessionEnv {
            sway_sock: Some("/run/user/1000/sway-ipc.1000.1.sock"),
            ..SessionEnv::default()
        })),
        CompositorKind::Sway
    );

    // Every compositor is honest about sharing the seat and about AT-SPI coordinates.
    for (name, env, expected) in &matrix {
        for granted in [false, true] {
            let caps = capabilities_for(env, granted);
            assert_eq!(caps.compositor, *expected, "{name}");
            assert_eq!(
                caps.atspi_coords_are_global,
                *expected == CompositorKind::X11,
                "{name}: AT-SPI coordinates are global only on X11"
            );
            let expected_domain = if *expected == CompositorKind::X11 || granted {
                InputDomainClass::SharedForeground
            } else {
                InputDomainClass::Unavailable
            };
            assert_eq!(
                caps.pointer_keyboard_domain, expected_domain,
                "{name} granted={granted}"
            );
            assert_ne!(
                caps.pointer_keyboard_domain,
                InputDomainClass::TargetedBackground,
                "{name}: virtual input must never claim targeted background"
            );
            assert!(!caps.strict_background_allowed, "{name}");
            assert!(!allows_strict_background(&caps), "{name}");
            assert!(!caps.targeted_background_keyboard, "{name}");
            assert!(!caps.capture_route.is_empty(), "{name}");
            assert!(!caps.pointer_keyboard_route.is_empty(), "{name}");
        }
    }

    let find = |kind: CompositorKind| -> SessionEnv<'static> {
        matrix
            .iter()
            .find(|(_, _, expected)| *expected == kind)
            .map(|(_, env, _)| *env)
            .expect("compositor matrix covers every family")
    };

    let x11 = capabilities_for(&find(CompositorKind::X11), false);
    assert_eq!(
        (x11.capture_route, x11.pointer_keyboard_route),
        ("x11-composite", "xtest")
    );
    assert_eq!(x11.pointer_keyboard_domain, InputDomainClass::SharedForeground);
    assert!(x11.atspi_coords_are_global);
    assert!(!x11.supports_portal_remote_desktop);
    assert!(!x11.supports_eis_pointer);
    assert!(!x11.supports_layer_shell_probe);

    let expected_routes = [
        (CompositorKind::Gnome, "portal-screencast", true, true, true),
        (CompositorKind::Kde, "kwin-screenshot2", true, false, true),
        (CompositorKind::Sway, "grim wlr-screencopy", true, false, true),
        (CompositorKind::Hyprland, "grim wlr-screencopy", true, false, true),
        (CompositorKind::Cosmic, "portal-screencast", true, true, true),
        (CompositorKind::Unknown, "portal-screencast", true, false, true),
    ];
    for (kind, capture_route, portal, eis, layer_shell) in expected_routes {
        let caps = capabilities_for(&find(kind), false);
        assert_eq!(caps.capture_route, capture_route, "{kind:?}");
        assert_eq!(caps.supports_portal_remote_desktop, portal, "{kind:?}");
        assert_eq!(caps.supports_eis_pointer, eis, "{kind:?}");
        assert_eq!(caps.supports_layer_shell_probe, layer_shell, "{kind:?}");
        assert!(!caps.atspi_coords_are_global, "{kind:?}");
        assert!(!caps.strict_background_allowed, "{kind:?}");
    }

    let route_tokens = [
        (CompositorKind::Gnome, "eis pointer"),
        (CompositorKind::Kde, "kwin fake_input"),
        (CompositorKind::Sway, "wlr virtual input"),
        (CompositorKind::Hyprland, "hyprland virtual keyboard/mouse"),
        (CompositorKind::Cosmic, "portal-remote-desktop + eis"),
        (CompositorKind::Unknown, "portal-remote-desktop"),
    ];
    for (kind, token) in route_tokens {
        let caps = capabilities_for(&find(kind), false);
        assert!(
            caps.pointer_keyboard_route.contains(token),
            "{kind:?}: {}",
            caps.pointer_keyboard_route
        );
    }

    // Hyprland opt-in marks targeted background keyboard but never allows strict background.
    let mut hypr = find(CompositorKind::Hyprland);
    hypr.hyprland_background_opt_in = true;
    for granted in [false, true] {
        let caps = capabilities_for(&hypr, granted);
        assert!(caps.targeted_background_keyboard);
        let expected_domain = if granted {
            InputDomainClass::SharedForeground
        } else {
            InputDomainClass::Unavailable
        };
        assert_eq!(caps.pointer_keyboard_domain, expected_domain);
        assert!(!caps.strict_background_allowed);
        assert!(!allows_strict_background(&caps));
    }

    // Unknown compositor without Wayland evidence reports no portal or layer-shell support.
    let bare = capabilities_for(&SessionEnv::default(), false);
    assert_eq!(bare.compositor, CompositorKind::Unknown);
    assert!(!bare.supports_portal_remote_desktop);
    assert!(!bare.supports_layer_shell_probe);
    assert_eq!(bare.pointer_keyboard_domain, InputDomainClass::Unavailable);

    let calls = Cell::new(0);
    assert_eq!(
        probe_layer_shell_with(|| {
            calls.set(calls.get() + 1);
            Some(true)
        }),
        Some(true)
    );
    assert_eq!(calls.get(), 1);
    assert_eq!(probe_layer_shell_with(|| Some(false)), Some(false));
    assert_eq!(probe_layer_shell_with(|| None), None);
}

#[test]
fn linux_compositor_local_coords_require_explicit_window_origin() {
    let local = LocalCoord::new("win-7", 40, -15);
    let alias: WindowLocalCoord = LocalCoord {
        window_id: "win-7".into(),
        x: 40,
        y: -15,
    };
    assert_eq!(local, alias);
    assert_eq!(local.coord_space(), CoordSpace::WindowLocal);

    let origin = GlobalCoord::new(100, 200);
    assert_eq!(origin.coord_space(), CoordSpace::GlobalScreen);
    let global = local.to_global(origin);
    assert_eq!(global, GlobalCoord { x: 140, y: 185 });
    assert_eq!(global.coord_space(), CoordSpace::GlobalScreen);

    // A local origin is not a global origin: translating a window-local point
    // must add the window origin the caller observed.
    assert_eq!(
        LocalCoord::new("win-9", 0, 0).to_global(GlobalCoord::new(1920, 1080)),
        GlobalCoord::new(1920, 1080)
    );
    assert_ne!(
        LocalCoord::new("win-9", 40, -15).to_global(GlobalCoord::new(0, 0)),
        GlobalCoord::new(0, 0)
    );
    // Saturation avoids overflow panics at i32 extremes.
    assert_eq!(
        LocalCoord::new("edge", i32::MAX, i32::MIN).to_global(GlobalCoord::new(1, -1)),
        GlobalCoord::new(i32::MAX, i32::MIN)
    );
}

// ---------------------------------------------------------------------------
// Portal / EIS input state machine (remote_desktop.rs)
// ---------------------------------------------------------------------------

fn portal_stream(position: Option<(i32, i32)>, size: Option<(i32, i32)>, pixel_scale: f64) -> PortalStreamSpec {
    PortalStreamSpec {
        node_id: 7,
        position,
        size,
        pixel_scale,
    }
}

#[test]
fn portal_refusal_matrix_distinguishes_cancel_and_backend_failure() {
    fn assert_error<E: std::error::Error>() {}
    assert_error::<PortalRefusal>();

    let steps = [
        PortalStep::CreateSession,
        PortalStep::SelectDevices,
        PortalStep::SelectSources,
        PortalStep::Start,
    ];
    for step in steps {
        let cancelled = PortalRefusal::from_response_code(step, 1);
        assert_eq!(cancelled, PortalRefusal::Cancelled, "{step:?}");
        assert!(!cancelled.failed_before_dialog(), "{step:?}");
        let backend_refused = PortalRefusal::from_response_code(step, 2);
        assert_eq!(backend_refused, PortalRefusal::Failed { step }, "{step:?}");
        assert_eq!(
            backend_refused.failed_before_dialog(),
            step == PortalStep::CreateSession,
            "{step:?}"
        );
        let other_failure = PortalRefusal::from_response_code(step, 7);
        assert_eq!(other_failure, PortalRefusal::Failed { step }, "{step:?}");
        assert_eq!(
            other_failure.failed_before_dialog(),
            step == PortalStep::CreateSession,
            "{step:?}"
        );
        assert!(!step.name().is_empty(), "{step:?}");
    }
    let early = PortalRefusal::from_response_code(PortalStep::CreateSession, 2);
    assert!(early.to_string().contains("without success"));
    assert!(PortalRefusal::Cancelled.to_string().contains("cancelled"));
    assert_eq!(PortalStep::CreateSession.name(), "RemoteDesktop CreateSession");
}

#[test]
fn portal_eis_routing_matrix_matches_compositor_eligibility() {
    // COSMIC always tries EIS for both devices, with or without the opt-in.
    for kind in [DeviceKind::Keyboard, DeviceKind::Pointer] {
        for opt_in in [false, true] {
            assert!(should_try_eis(Some("COSMIC"), kind, opt_in), "{kind:?} opt_in={opt_in}");
            assert!(should_try_eis(Some("cosmic"), kind, opt_in), "{kind:?} opt_in={opt_in}");
        }
        assert_eq!(
            route_decision(Some("COSMIC"), kind, false, true),
            InputRouteDecision::Eis
        );
        assert_eq!(
            route_decision(Some("COSMIC"), kind, false, false),
            InputRouteDecision::PortalDbus
        );
    }

    // GNOME tries EIS only for the pointer and only with the opt-in.
    assert!(should_try_eis(Some("ubuntu:GNOME"), DeviceKind::Pointer, true));
    assert!(!should_try_eis(Some("ubuntu:GNOME"), DeviceKind::Pointer, false));
    assert!(!should_try_eis(Some("GNOME"), DeviceKind::Keyboard, true));
    assert_eq!(
        route_decision(Some("GNOME"), DeviceKind::Pointer, true, true),
        InputRouteDecision::Eis
    );
    assert_eq!(
        route_decision(Some("GNOME"), DeviceKind::Pointer, true, false),
        InputRouteDecision::PortalDbus
    );
    assert_eq!(
        route_decision(Some("GNOME"), DeviceKind::Keyboard, true, true),
        InputRouteDecision::PortalDbus
    );

    // KDE / Sway / Hyprland never try EIS.
    for desktop in ["KDE", "sway", "Hyprland"] {
        for kind in [DeviceKind::Keyboard, DeviceKind::Pointer] {
            assert!(!should_try_eis(Some(desktop), kind, true), "{desktop} {kind:?}");
            assert_eq!(
                route_decision(Some(desktop), kind, true, true),
                InputRouteDecision::PortalDbus,
                "{desktop} {kind:?}"
            );
        }
    }
    assert!(!should_try_eis(None, DeviceKind::Pointer, true));
    assert!(!should_try_eis(Some(""), DeviceKind::Pointer, true));

    // ConnectToEIS fallback policy.
    for name in [
        "org.freedesktop.DBus.Error.UnknownMethod",
        "org.freedesktop.DBus.Error.NotSupported",
        "org.freedesktop.portal.Error.NotSupported",
    ] {
        assert!(is_eis_fallback_dbus_error(name, false), "{name}");
        assert!(is_eis_fallback_dbus_error(name, true), "{name}");
    }
    assert!(!is_eis_fallback_dbus_error(
        "org.freedesktop.DBus.Error.AccessDenied",
        false
    ));
    assert!(is_eis_fallback_dbus_error(
        "org.freedesktop.DBus.Error.AccessDenied",
        true
    ));
    assert!(is_eis_fallback_dbus_error("org.freedesktop.DBus.Error.NoReply", true));
    assert!(!is_eis_fallback_dbus_error("org.freedesktop.DBus.Error.Timeout", false));
    assert!(!is_eis_fallback_dbus_error("", false));
    assert!(!is_eis_fallback_dbus_error("", true));

    assert!(env_token_contains(Some("ubuntu:GNOME"), "gnome"));
    assert!(env_token_contains(Some("KDE;COSMIC"), "cosmic"));
    assert!(!env_token_contains(Some("KDE"), "gnome"));
    assert!(!env_token_contains(None, "gnome"));
}

#[test]
fn portal_stream_mapping_matrix_honors_fractional_scale_and_rejects_invalid() {
    // Fractional scale 1.25: stream pixels divided by scale plus monitor origin.
    let scaled = portal_stream(Some((1920, 0)), Some((1920, 1080)), 1.25);
    assert_eq!(
        map_stream_to_eis_logical(&scaled, 160.0, 40.0),
        Ok((1920.0 + 128.0, 32.0))
    );
    let (sx, sy) = map_stream_to_eis_logical(&scaled, 160.0, 40.0).expect("scaled mapping");
    assert_eq!(map_logical_to_stream(&scaled, sx, sy), Ok((160.0, 40.0)));

    // Scale 2.0 round-trip.
    let hidpi = portal_stream(Some((0, 0)), Some((1280, 720)), 2.0);
    assert_eq!(map_stream_to_eis_logical(&hidpi, 200.0, 100.0), Ok((100.0, 50.0)));
    assert_eq!(map_logical_to_stream(&hidpi, 100.0, 50.0), Ok((200.0, 100.0)));

    // Clamping to the logical stream rectangle.
    let bounded = portal_stream(Some((0, 0)), Some((100, 50)), 1.0);
    assert_eq!(map_logical_to_stream(&bounded, 500.0, -10.0), Ok((99.0, 0.0)));
    assert_eq!(map_logical_to_stream(&bounded, 99.9, 49.9), Ok((99.0, 49.0)));

    // EIS mapping requires position but not size; the D-Bus inverse requires both.
    assert_eq!(
        map_stream_to_eis_logical(&portal_stream(Some((10, 20)), None, 1.0), 5.0, 5.0),
        Ok((15.0, 25.0))
    );
    assert!(map_stream_to_eis_logical(&portal_stream(None, None, 1.0), 1.0, 1.0).is_err());
    assert!(map_stream_to_eis_logical(&portal_stream(None, Some((100, 100)), 1.0), 1.0, 1.0).is_err());
    assert!(map_logical_to_stream(&portal_stream(None, Some((100, 100)), 1.0), 1.0, 1.0).is_err());
    assert!(map_logical_to_stream(&portal_stream(Some((0, 0)), None, 1.0), 1.0, 1.0).is_err());

    // Invalid pixel scales are rejected by both directions.
    for bad_scale in [0.0, -0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let stream = portal_stream(Some((0, 0)), Some((100, 100)), bad_scale);
        assert!(
            map_stream_to_eis_logical(&stream, 1.0, 1.0).is_err(),
            "scale={bad_scale}"
        );
        assert!(map_logical_to_stream(&stream, 1.0, 1.0).is_err(), "scale={bad_scale}");
    }

    // Non-positive logical sizes are rejected by the D-Bus inverse.
    for bad_size in [(0, 100), (100, 0), (-10, 100), (100, -10)] {
        let stream = portal_stream(Some((0, 0)), Some(bad_size), 1.0);
        assert!(map_logical_to_stream(&stream, 1.0, 1.0).is_err(), "size={bad_size:?}");
    }

    // Non-finite coordinates are rejected by both directions.
    for (x, y) in [
        (f64::NAN, 0.0),
        (0.0, f64::NAN),
        (f64::INFINITY, 0.0),
        (0.0, f64::NEG_INFINITY),
    ] {
        let stream = portal_stream(Some((0, 0)), Some((100, 100)), 1.0);
        assert!(map_stream_to_eis_logical(&stream, x, y).is_err(), "({x}, {y})");
        assert!(map_logical_to_stream(&stream, x, y).is_err(), "({x}, {y})");
    }

    assert!(
        map_stream_to_eis_logical(&portal_stream(None, None, 1.0), 1.0, 1.0)
            .expect_err("missing position")
            .contains("no global position")
    );
    assert!(
        map_logical_to_stream(&portal_stream(Some((0, 0)), None, 1.0), 1.0, 1.0)
            .expect_err("missing size")
            .contains("no logical size")
    );

    // Stream selection across multi-monitor rectangles.
    let streams = vec![
        portal_stream(Some((0, 0)), Some((1920, 1080)), 1.0),
        PortalStreamSpec {
            node_id: 8,
            position: Some((1920, 0)),
            size: Some((1280, 720)),
            pixel_scale: 2.0,
        },
        portal_stream(None, Some((100, 100)), 1.0),
        portal_stream(Some((5000, 5000)), Some((0, 100)), 1.0),
    ];
    assert_eq!(select_stream(&streams, 10.0, 10.0).map(|s| s.node_id), Some(7));
    assert_eq!(select_stream(&streams, 1919.9, 1079.9).map(|s| s.node_id), Some(7));
    assert_eq!(select_stream(&streams, 1920.0, 0.0).map(|s| s.node_id), Some(8));
    assert_eq!(select_stream(&streams, 3199.9, 719.9).map(|s| s.node_id), Some(8));
    assert_eq!(select_stream(&streams, 3200.0, 0.0), None);
    assert_eq!(select_stream(&streams, 5000.0, 5005.0), None);
    assert_eq!(select_stream(&streams, -0.1, 0.0), None);
}

#[test]
fn portal_input_session_state_matrix_revokes_fail_closed_and_releases_reverse() {
    assert_eq!((BTN_LEFT, BTN_MIDDLE, BTN_RIGHT), (0x110, 0x112, 0x111));
    assert_eq!((AXIS_VERTICAL, AXIS_HORIZONTAL), (0, 1));

    let mut state = PortalInputSessionState::new(InputRouteDecision::PortalDbus, true, true);
    assert!(state.is_valid());
    assert_eq!(state.route(), InputRouteDecision::PortalDbus);
    assert!(state.keyboard_granted());
    assert!(state.pointer_granted());
    state.record_button(BTN_LEFT, true).expect("pointer granted");
    state.record_button(BTN_MIDDLE, true).expect("pointer granted");
    state.record_button(BTN_RIGHT, true).expect("pointer granted");
    state.record_button(BTN_MIDDLE, true).expect("idempotent press");
    state.record_keysym(0x61, true).expect("keyboard granted");
    state.record_keysym(0xffe3, true).expect("keyboard granted");
    state.record_keysym(0x61, true).expect("idempotent press");
    assert_eq!(state.held_buttons(), &[BTN_LEFT, BTN_MIDDLE, BTN_RIGHT]);
    assert_eq!(state.held_keysyms(), &[0x61, 0xffe3]);
    state.record_button(BTN_MIDDLE, false).expect("release recorded");
    state
        .record_button(BTN_MIDDLE, false)
        .expect("release of unheld is a no-op");
    assert_eq!(state.held_buttons(), &[BTN_LEFT, BTN_RIGHT]);
    assert_eq!(state.held_keysyms(), &[0x61, 0xffe3]);
    assert_eq!(
        state.held_inputs(),
        &[
            HeldPortalInput::PointerButton(BTN_LEFT),
            HeldPortalInput::PointerButton(BTN_RIGHT),
            HeldPortalInput::Keysym(0x61),
            HeldPortalInput::Keysym(0xffe3),
        ]
    );
    // Releases follow true cross-device reverse press order: the last key is
    // released first, then the buttons in reverse press order.
    assert_eq!(
        state.plan_release_all(),
        vec![
            PortalInputAction::KeysymRelease(0xffe3),
            PortalInputAction::KeysymRelease(0x61),
            PortalInputAction::PointerButtonRelease(BTN_RIGHT),
            PortalInputAction::PointerButtonRelease(BTN_LEFT),
        ]
    );
    assert!(state.held_buttons().is_empty());
    assert!(state.held_keysyms().is_empty());
    assert!(state.held_inputs().is_empty());
    assert!(state.plan_release_all().is_empty());

    // Revocation fails closed for every readiness gate and record call while
    // retaining the ledger until cleanup drains it in reverse order.
    let mut state = PortalInputSessionState::new(InputRouteDecision::Eis, true, true);
    state.record_button(BTN_LEFT, true).expect("pointer granted");
    state.record_button(BTN_RIGHT, true).expect("pointer granted");
    state.record_keysym(0x61, true).expect("keyboard granted");
    state.revoke();
    assert!(!state.is_valid());
    assert!(
        state
            .ensure_pointer_ready()
            .expect_err("revoked pointer")
            .contains("no longer valid")
    );
    assert!(
        state
            .ensure_keyboard_ready()
            .expect_err("revoked keyboard")
            .contains("no longer valid")
    );
    for pressed in [true, false] {
        assert!(state.record_button(BTN_LEFT, pressed).is_err());
        assert!(state.record_keysym(0x61, pressed).is_err());
    }
    assert_eq!(state.held_buttons(), &[BTN_LEFT, BTN_RIGHT]);
    assert_eq!(state.held_keysyms(), &[0x61]);
    assert_eq!(
        state.held_inputs(),
        &[
            HeldPortalInput::PointerButton(BTN_LEFT),
            HeldPortalInput::PointerButton(BTN_RIGHT),
            HeldPortalInput::Keysym(0x61),
        ]
    );
    assert_eq!(
        state.plan_release_all(),
        vec![
            PortalInputAction::KeysymRelease(0x61),
            PortalInputAction::PointerButtonRelease(BTN_RIGHT),
            PortalInputAction::PointerButtonRelease(BTN_LEFT),
        ]
    );
    assert!(state.held_buttons().is_empty());
    assert!(state.held_keysyms().is_empty());
    assert!(state.held_inputs().is_empty());
    assert!(state.ensure_pointer_ready().is_err());
    assert!(state.plan_release_all().is_empty());

    // Missing grants fail closed per device.
    let mut keyboard_missing = PortalInputSessionState::new(InputRouteDecision::PortalDbus, false, true);
    assert!(keyboard_missing.ensure_pointer_ready().is_ok());
    assert!(
        keyboard_missing
            .ensure_keyboard_ready()
            .expect_err("missing keyboard")
            .contains("not granted")
    );
    assert!(keyboard_missing.record_button(BTN_LEFT, true).is_ok());
    assert!(keyboard_missing.record_keysym(0x61, true).is_err());
    assert!(keyboard_missing.held_keysyms().is_empty());

    let mut pointer_missing = PortalInputSessionState::new(InputRouteDecision::Eis, true, false);
    assert!(pointer_missing.ensure_pointer_ready().is_err());
    assert!(pointer_missing.ensure_keyboard_ready().is_ok());
    assert!(pointer_missing.record_button(BTN_LEFT, true).is_err());
    assert!(pointer_missing.record_keysym(0x61, true).is_ok());
    assert!(pointer_missing.held_buttons().is_empty());

    let mut none_granted = PortalInputSessionState::new(InputRouteDecision::PortalDbus, false, false);
    assert!(none_granted.ensure_pointer_ready().is_err());
    assert!(none_granted.ensure_keyboard_ready().is_err());
    assert!(none_granted.record_button(BTN_LEFT, true).is_err());
    assert!(none_granted.record_keysym(0x61, true).is_err());
    assert!(none_granted.held_buttons().is_empty());
    assert!(none_granted.held_keysyms().is_empty());
    assert!(none_granted.plan_release_all().is_empty());
}

// ---------------------------------------------------------------------------
// Portal W31-01 regressions: cancellable typing and cleanup failure ledger
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortalSinkCall {
    Button { button: i32, pressed: bool },
    Keysym { keysym: i32, pressed: bool },
}

/// Blocking portal sink: every call is announced on `calls` and the sink waits
/// for one permit before returning, so the test thread controls exactly when
/// the next press or release proceeds.
struct ChannelPortalSink {
    calls: Sender<PortalSinkCall>,
    permits: Receiver<()>,
}

impl PortalInputSink for ChannelPortalSink {
    fn send_pointer_button(&mut self, button: i32, pressed: bool) -> Result<(), String> {
        self.calls
            .send(PortalSinkCall::Button { button, pressed })
            .map_err(|_| "call receiver closed".to_owned())?;
        self.permits.recv().map_err(|_| "permit sender closed".to_owned())
    }

    fn send_keyboard_keysym(&mut self, keysym: i32, pressed: bool) -> Result<(), String> {
        self.calls
            .send(PortalSinkCall::Keysym { keysym, pressed })
            .map_err(|_| "call receiver closed".to_owned())?;
        self.permits.recv().map_err(|_| "permit sender closed".to_owned())
    }
}

fn drive_cancellable_typing(
    state: &Arc<Mutex<PortalInputSessionState>>,
    text: &str,
    cancelled: &Arc<AtomicBool>,
    cancel_on_first_press: bool,
) -> (Result<PortalTextReport, PortalTextError>, Vec<PortalSinkCall>) {
    let (calls_tx, calls_rx) = mpsc::channel();
    let (permits_tx, permits_rx) = mpsc::channel();
    let worker_state = Arc::clone(state);
    let worker_cancelled = Arc::clone(cancelled);
    let worker_text = text.to_owned();
    let worker = thread::spawn(move || {
        let mut sink = ChannelPortalSink {
            calls: calls_tx,
            permits: permits_rx,
        };
        type_text_cancellable(&worker_state, &mut sink, &worker_text, &worker_cancelled)
    });
    let mut calls = Vec::new();
    while let Ok(call) = calls_rx.recv() {
        if cancel_on_first_press && calls.is_empty() {
            assert!(
                matches!(call, PortalSinkCall::Keysym { pressed: true, .. }),
                "first call must be the first character press, got {call:?}"
            );
            cancelled.store(true, Ordering::Release);
        }
        calls.push(call);
        permits_tx
            .send(())
            .expect("typing worker must still be waiting for this call to finish");
    }
    let result = worker.join().expect("typing worker thread must not panic");
    (result, calls)
}

#[test]
fn w31_01_cancellable_text_stops_after_first_char_and_restarts_clean() {
    let state = Arc::new(Mutex::new(PortalInputSessionState::new(
        InputRouteDecision::PortalDbus,
        true,
        true,
    )));
    let cancelled = Arc::new(AtomicBool::new(false));

    // Cancel as soon as the first character press reaches the blocking sink.
    let (result, calls) = drive_cancellable_typing(&state, "abcde", &cancelled, true);
    assert_eq!(
        calls,
        vec![
            PortalSinkCall::Keysym {
                keysym: keysym_for_char('a'),
                pressed: true,
            },
            PortalSinkCall::Keysym {
                keysym: keysym_for_char('a'),
                pressed: false,
            },
        ],
        "only the first character may be sent as a press/release pair"
    );
    assert_eq!(
        result,
        Err(PortalTextError::Cancelled {
            delivered_chars: 1,
            total_chars: 5,
            cleanup_failures: Vec::new(),
        })
    );
    let suffix_keysyms = ['b', 'c', 'd', 'e'].map(keysym_for_char);
    let touches_suffix = |call: &PortalSinkCall| match call {
        PortalSinkCall::Keysym { keysym, .. } => suffix_keysyms.contains(keysym),
        PortalSinkCall::Button { .. } => false,
    };
    assert!(
        !calls.iter().any(touches_suffix),
        "remaining characters b..e must never be sent"
    );
    {
        let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(guard.is_valid());
        assert!(
            guard.held_inputs().is_empty(),
            "first key must be released before cancel returns"
        );
        assert!(guard.held_buttons().is_empty());
        assert!(guard.held_keysyms().is_empty());
        assert!(guard.last_cleanup_failures().is_empty());
    }

    // Reset cancellation and type a fresh string: only "ok" is sent, with no
    // stale suffix leaking from the cancelled "abcde" run.
    cancelled.store(false, Ordering::Release);
    let (result, calls) = drive_cancellable_typing(&state, "ok", &cancelled, false);
    assert_eq!(
        result,
        Ok(PortalTextReport {
            delivered_chars: 2,
            total_chars: 2,
        })
    );
    assert_eq!(
        calls,
        vec![
            PortalSinkCall::Keysym {
                keysym: keysym_for_char('o'),
                pressed: true,
            },
            PortalSinkCall::Keysym {
                keysym: keysym_for_char('o'),
                pressed: false,
            },
            PortalSinkCall::Keysym {
                keysym: keysym_for_char('k'),
                pressed: true,
            },
            PortalSinkCall::Keysym {
                keysym: keysym_for_char('k'),
                pressed: false,
            },
        ],
        "second run must send only the new string"
    );
    assert!(
        !calls.iter().any(touches_suffix),
        "no suffix from the cancelled run may leak into the restarted typing"
    );
    let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(guard.is_valid());
    assert!(guard.held_inputs().is_empty());
    assert!(guard.last_cleanup_failures().is_empty());
}

#[derive(Default)]
struct CleanupCallSink {
    calls: Vec<PortalSinkCall>,
    fail_pointer_release: Option<i32>,
    fail_keysym_release: Option<i32>,
}

impl PortalInputSink for CleanupCallSink {
    fn send_pointer_button(&mut self, button: i32, pressed: bool) -> Result<(), String> {
        self.calls.push(PortalSinkCall::Button { button, pressed });
        if !pressed && self.fail_pointer_release == Some(button) {
            return Err(format!("injected pointer release failure for button {button}"));
        }
        Ok(())
    }

    fn send_keyboard_keysym(&mut self, keysym: i32, pressed: bool) -> Result<(), String> {
        self.calls.push(PortalSinkCall::Keysym { keysym, pressed });
        if !pressed && self.fail_keysym_release == Some(keysym) {
            return Err(format!("injected keysym release failure for 0x{keysym:x}"));
        }
        Ok(())
    }
}

#[test]
fn w31_01_release_all_records_failed_release_and_retries_in_cross_device_reverse_order() {
    let state = Arc::new(Mutex::new(PortalInputSessionState::new(
        InputRouteDecision::PortalDbus,
        true,
        true,
    )));
    {
        let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.record_button(BTN_LEFT, true).expect("pointer granted");
        guard.record_keysym(0xffe1, true).expect("keyboard granted");
        guard.record_button(BTN_RIGHT, true).expect("pointer granted");
        guard.record_keysym(0x61, true).expect("keyboard granted");
        assert_eq!(
            guard.held_inputs(),
            &[
                HeldPortalInput::PointerButton(BTN_LEFT),
                HeldPortalInput::Keysym(0xffe1),
                HeldPortalInput::PointerButton(BTN_RIGHT),
                HeldPortalInput::Keysym(0x61),
            ]
        );
        assert_eq!(guard.held_buttons(), &[BTN_LEFT, BTN_RIGHT]);
        assert_eq!(guard.held_keysyms(), &[0xffe1, 0x61]);
    }

    // Inject a release failure on Button(BTN_RIGHT): every release is still
    // attempted in true cross-device reverse press order.
    let mut sink = CleanupCallSink {
        fail_pointer_release: Some(BTN_RIGHT),
        ..Default::default()
    };
    let cleanup_error = release_all_with_sink(&state, &mut sink).expect_err("injected release failure must surface");
    assert_eq!(
        sink.calls,
        vec![
            PortalSinkCall::Keysym {
                keysym: 0x61,
                pressed: false,
            },
            PortalSinkCall::Button {
                button: BTN_RIGHT,
                pressed: false,
            },
            PortalSinkCall::Keysym {
                keysym: 0xffe1,
                pressed: false,
            },
            PortalSinkCall::Button {
                button: BTN_LEFT,
                pressed: false,
            },
        ],
        "cleanup must attempt releases in true cross-device reverse press order"
    );
    let expected_failure = CleanupFailure {
        input: HeldPortalInput::PointerButton(BTN_RIGHT),
        error: format!("injected pointer release failure for button {BTN_RIGHT}"),
    };
    let expected_failures = vec![expected_failure.clone()];
    assert_eq!(cleanup_error.failures, expected_failures);
    assert_eq!(
        cleanup_error.remaining_held,
        vec![HeldPortalInput::PointerButton(BTN_RIGHT)]
    );
    assert!(
        cleanup_error
            .to_string()
            .contains("failed to release 1 held portal input")
    );
    {
        let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(guard.held_inputs(), &[HeldPortalInput::PointerButton(BTN_RIGHT)]);
        assert_eq!(guard.held_buttons(), &[BTN_RIGHT]);
        assert!(guard.held_keysyms().is_empty());
        assert_eq!(guard.last_cleanup_failures(), expected_failures.as_slice());
    }

    // Retrying cleanup releases the one remaining input and clears both the
    // ledger and the recorded cleanup failures.
    let mut retry_sink = CleanupCallSink::default();
    release_all_with_sink(&state, &mut retry_sink).expect("retry must release the remaining button");
    assert_eq!(
        retry_sink.calls,
        vec![PortalSinkCall::Button {
            button: BTN_RIGHT,
            pressed: false,
        }]
    );
    let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(guard.held_inputs().is_empty());
    assert!(guard.held_buttons().is_empty());
    assert!(guard.held_keysyms().is_empty());
    assert!(guard.last_cleanup_failures().is_empty());
}

// ---------------------------------------------------------------------------
// Portal W31-02 regressions: capture-point stream binding and dispatch
// ---------------------------------------------------------------------------

fn stream_spec(
    node_id: u32,
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
    pixel_scale: f64,
) -> PortalStreamSpec {
    PortalStreamSpec {
        node_id,
        position,
        size,
        pixel_scale,
    }
}

fn capture_surface(
    id: &str,
    portal_node_id: Option<u32>,
    physical_origin: (i32, i32),
    physical_size: (u32, u32),
    logical_origin: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
) -> CaptureSurfaceMapping {
    CaptureSurfaceMapping {
        id: id.to_owned(),
        portal_node_id,
        physical_origin,
        physical_size,
        logical_origin,
        logical_size,
    }
}

fn assert_dispatch_rejected(
    state: &Arc<Mutex<PortalInputSessionState>>,
    surfaces: &[CaptureSurfaceMapping],
    streams: &[PortalStreamSpec],
    x: i32,
    y: i32,
    expected_fragment: &str,
) {
    let calls = Cell::new(0usize);
    let result = dispatch_pointer_move_from_capture(state, surfaces, streams, x, y, |_, _, _| {
        calls.set(calls.get() + 1);
        Ok(())
    });
    let error = result.expect_err("dispatch must fail closed");
    assert_eq!(
        calls.get(),
        0,
        "send_motion must not be called when rejecting {expected_fragment:?}: {error}"
    );
    assert!(
        error.contains(expected_fragment),
        "expected error containing {expected_fragment:?}, got {error:?}"
    );
}

#[test]
fn w31_02_pointer_dispatch_resolves_secondary_tracked_and_negative_screens() {
    let pointer_state = Arc::new(Mutex::new(PortalInputSessionState::new(
        InputRouteDecision::PortalDbus,
        false,
        true,
    )));

    // Two logical streams, but only the right screen is observed: its capture
    // frame starts at physical (0,0) while its logical origin is (1920,0).
    // Capture point (100,100) must bind to node 20 at logical (2020,100),
    // never to the left stream node 10.
    let dual_streams = vec![
        stream_spec(10, Some((0, 0)), Some((1920, 1080)), 1.0),
        stream_spec(20, Some((1920, 0)), Some((1920, 1080)), 1.0),
    ];
    let right_only = capture_surface(
        "portal-right",
        Some(20),
        (0, 0),
        (1920, 1080),
        Some((1920, 0)),
        Some((1920, 1080)),
    );
    let mut sent = Vec::new();
    let target = dispatch_pointer_move_from_capture(
        &pointer_state,
        std::slice::from_ref(&right_only),
        &dual_streams,
        100,
        100,
        |node_id, local_x, local_y| {
            sent.push((node_id, local_x, local_y));
            Ok(())
        },
    )
    .expect("non-tracked secondary capture must dispatch");
    assert_eq!(
        target,
        ResolvedPortalPointerTarget {
            node_id: 20,
            global_logical: (2020.0, 100.0),
            stream_local: (100.0, 100.0),
        }
    );
    assert_eq!(sent, vec![(20, 100.0, 100.0)]);
    assert_ne!(
        target.node_id, 10,
        "secondary capture must never misroute to the left stream"
    );

    // Without a tracked node id the same capture binds by unique logical geometry.
    let mut untracked = right_only.clone();
    untracked.id = "portal-right-untracked".to_owned();
    untracked.portal_node_id = None;
    let mut sent = Vec::new();
    let target = dispatch_pointer_move_from_capture(
        &pointer_state,
        std::slice::from_ref(&untracked),
        &dual_streams,
        100,
        100,
        |node_id, local_x, local_y| {
            sent.push((node_id, local_x, local_y));
            Ok(())
        },
    )
    .expect("geometry-only secondary capture must dispatch");
    assert_eq!(
        target,
        ResolvedPortalPointerTarget {
            node_id: 20,
            global_logical: (2020.0, 100.0),
            stream_local: (100.0, 100.0),
        }
    );
    assert_eq!(sent, vec![(20, 100.0, 100.0)]);

    // Tracked mixed scales: 2.0x left screen at physical (0,0) 3840x2160 and
    // 1.5x right screen at physical (3840,0). Physical (3990,75) lands on the
    // right screen: offset (150,75) / 1.5 = logical offset (100,50), global
    // (2020,50), stream-local (150,75).
    let mixed_streams = vec![
        stream_spec(10, Some((0, 0)), Some((1920, 1080)), 2.0),
        stream_spec(20, Some((1920, 0)), Some((1280, 720)), 1.5),
    ];
    let tracked_surfaces = [
        capture_surface(
            "left-2x",
            Some(10),
            (0, 0),
            (3840, 2160),
            Some((0, 0)),
            Some((1920, 1080)),
        ),
        capture_surface(
            "right-150",
            Some(20),
            (3840, 0),
            (1920, 1080),
            Some((1920, 0)),
            Some((1280, 720)),
        ),
    ];
    let mut sent = Vec::new();
    let target = dispatch_pointer_move_from_capture(
        &pointer_state,
        &tracked_surfaces,
        &mixed_streams,
        3990,
        75,
        |node_id, local_x, local_y| {
            sent.push((node_id, local_x, local_y));
            Ok(())
        },
    )
    .expect("tracked mixed-scale right screen must dispatch");
    assert_eq!(
        target,
        ResolvedPortalPointerTarget {
            node_id: 20,
            global_logical: (2020.0, 50.0),
            stream_local: (150.0, 75.0),
        }
    );
    assert_eq!(sent, vec![(20, 150.0, 75.0)]);

    // The tracked 2.0x left screen stays on its own stream.
    let mut sent = Vec::new();
    let target = dispatch_pointer_move_from_capture(
        &pointer_state,
        &tracked_surfaces,
        &mixed_streams,
        200,
        100,
        |node_id, local_x, local_y| {
            sent.push((node_id, local_x, local_y));
            Ok(())
        },
    )
    .expect("tracked 2x left screen must dispatch");
    assert_eq!(
        target,
        ResolvedPortalPointerTarget {
            node_id: 10,
            global_logical: (100.0, 50.0),
            stream_local: (200.0, 100.0),
        }
    );
    assert_eq!(sent, vec![(10, 200.0, 100.0)]);

    // Negative-origin 1.5x secondary screen: physical origin (-2880,-450),
    // logical origin (-1920,-300). Physical (-2730,-150) is offset (150,300)
    // physical, i.e. logical offset (100,200) -> global (-1820,-100) and
    // stream-local (150,300).
    let negative_streams = vec![
        stream_spec(10, Some((0, 0)), Some((1920, 1080)), 1.0),
        stream_spec(30, Some((-1920, -300)), Some((1920, 1080)), 1.5),
    ];
    let negative_surfaces = [
        capture_surface(
            "primary",
            Some(10),
            (0, 0),
            (1920, 1080),
            Some((0, 0)),
            Some((1920, 1080)),
        ),
        capture_surface(
            "negative-150",
            Some(30),
            (-2880, -450),
            (2880, 1620),
            Some((-1920, -300)),
            Some((1920, 1080)),
        ),
    ];
    let mut sent = Vec::new();
    let target = dispatch_pointer_move_from_capture(
        &pointer_state,
        &negative_surfaces,
        &negative_streams,
        -2730,
        -150,
        |node_id, local_x, local_y| {
            sent.push((node_id, local_x, local_y));
            Ok(())
        },
    )
    .expect("negative-origin screen must dispatch");
    assert_eq!(
        target,
        ResolvedPortalPointerTarget {
            node_id: 30,
            global_logical: (-1820.0, -100.0),
            stream_local: (150.0, 300.0),
        }
    );
    assert_eq!(sent, vec![(30, 150.0, 300.0)]);
}

#[test]
fn w31_02_pointer_dispatch_fails_closed_without_calling_send_motion() {
    let state = Arc::new(Mutex::new(PortalInputSessionState::new(
        InputRouteDecision::PortalDbus,
        false,
        true,
    )));
    let streams = vec![
        stream_spec(10, Some((0, 0)), Some((1920, 1080)), 1.0),
        stream_spec(20, Some((1920, 0)), Some((1920, 1080)), 1.0),
    ];
    let right = capture_surface(
        "right",
        Some(20),
        (0, 0),
        (1920, 1080),
        Some((1920, 0)),
        Some((1920, 1080)),
    );
    let mut geometry_only = right.clone();
    geometry_only.portal_node_id = None;

    // Missing logical mapping.
    let mut missing_origin = right.clone();
    missing_origin.logical_origin = None;
    assert_dispatch_rejected(
        &state,
        std::slice::from_ref(&missing_origin),
        &streams,
        100,
        100,
        "no logical origin",
    );
    let mut missing_size = right.clone();
    missing_size.logical_size = None;
    assert_dispatch_rejected(
        &state,
        std::slice::from_ref(&missing_size),
        &streams,
        100,
        100,
        "no logical size",
    );

    // Physical point outside every capture surface.
    for (x, y) in [(-1, 10), (1920, 10), (10, -1), (10, 1080)] {
        assert_dispatch_rejected(
            &state,
            std::slice::from_ref(&right),
            &streams,
            x,
            y,
            "outside every capture surface",
        );
    }

    // Tracked portal_node_id whose stream geometry drifted from the surface.
    let drifted_streams = vec![
        stream_spec(10, Some((0, 0)), Some((1920, 1080)), 1.0),
        stream_spec(20, Some((0, 0)), Some((1920, 1080)), 1.0),
    ];
    assert_dispatch_rejected(
        &state,
        std::slice::from_ref(&right),
        &drifted_streams,
        100,
        100,
        "does not match",
    );

    // No stream matches the capture's logical geometry.
    let left_only_streams = vec![stream_spec(10, Some((0, 0)), Some((1920, 1080)), 1.0)];
    assert_dispatch_rejected(
        &state,
        std::slice::from_ref(&geometry_only),
        &left_only_streams,
        100,
        100,
        "no portal stream matches",
    );
    let no_streams: Vec<PortalStreamSpec> = Vec::new();
    assert_dispatch_rejected(
        &state,
        std::slice::from_ref(&geometry_only),
        &no_streams,
        100,
        100,
        "no portal stream matches",
    );

    // Overlapping capture surfaces are ambiguous.
    let overlap = capture_surface(
        "left-overlap",
        Some(10),
        (0, 0),
        (1920, 1080),
        Some((0, 0)),
        Some((1920, 1080)),
    );
    assert_dispatch_rejected(
        &state,
        &[right.clone(), overlap],
        &streams,
        100,
        100,
        "overlapping capture surfaces",
    );

    // Two streams claiming the same logical rectangle are ambiguous.
    let ambiguous_streams = vec![
        stream_spec(20, Some((1920, 0)), Some((1920, 1080)), 1.0),
        stream_spec(21, Some((1920, 0)), Some((1920, 1080)), 1.0),
    ];
    assert_dispatch_rejected(
        &state,
        std::slice::from_ref(&geometry_only),
        &ambiguous_streams,
        100,
        100,
        "multiple portal streams match",
    );

    // Session readiness gates also fail closed before mapping or sending.
    let no_pointer = Arc::new(Mutex::new(PortalInputSessionState::new(
        InputRouteDecision::PortalDbus,
        true,
        false,
    )));
    assert_dispatch_rejected(
        &no_pointer,
        std::slice::from_ref(&right),
        &streams,
        100,
        100,
        "not granted",
    );
    let revoked = Arc::new(Mutex::new(PortalInputSessionState::new(
        InputRouteDecision::PortalDbus,
        true,
        true,
    )));
    revoked.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).revoke();
    assert_dispatch_rejected(
        &revoked,
        std::slice::from_ref(&right),
        &streams,
        100,
        100,
        "no longer valid",
    );
}

// ---------------------------------------------------------------------------
// Session capability selection (src/session.rs)
// ---------------------------------------------------------------------------

struct TestProbe {
    vars: HashMap<&'static str, &'static str>,
    wayland_up: bool,
    x11_up: bool,
}

impl TestProbe {
    fn new(vars: &[(&'static str, &'static str)], wayland_up: bool, x11_up: bool) -> Self {
        Self {
            vars: vars.iter().copied().collect(),
            wayland_up,
            x11_up,
        }
    }
}

impl Probe for TestProbe {
    fn var(&self, name: &str) -> Option<String> {
        self.vars.get(name).map(|value| (*value).to_owned())
    }

    fn wayland_reachable(&self, _display: &str) -> bool {
        self.wayland_up
    }

    fn x11_reachable(&self, _display: &str) -> bool {
        self.x11_up
    }
}

#[test]
fn session_capability_matrix_selects_honest_platform_routes() {
    // Readiness classification never claims injection for CaptureOnly.
    assert!(!WaylandInputReadiness::CaptureOnly.can_inject_input());
    assert!(WaylandInputReadiness::PortalRemoteDesktopGranted.can_inject_input());
    assert!(WaylandInputReadiness::PortalEisGranted.can_inject_input());
    assert_eq!(Session::X11.id(), "x11");
    assert_eq!(Session::Wayland.id(), "wayland");

    let x11_probe = TestProbe::new(&[("DISPLAY", ":0"), ("XDG_SESSION_TYPE", "x11")], false, true);
    assert!(matches!(
        detect_with(&x11_probe),
        Detection::Found {
            session: Session::X11,
            ..
        }
    ));

    // X11 always maps to XTest shared-foreground input with injection.
    for built in [false, true] {
        for readiness in [
            WaylandInputReadiness::CaptureOnly,
            WaylandInputReadiness::PortalRemoteDesktopGranted,
            WaylandInputReadiness::PortalEisGranted,
        ] {
            let choice =
                choose_session_capabilities(&x11_probe, None, None, built, readiness).expect("X11 session is ready");
            assert_eq!(choice.session, Session::X11);
            assert_eq!(choice.control.backend, Session::X11);
            assert_eq!(choice.input_class, InputSharingClass::SharedForeground);
            assert!(choice.can_inject_input);
            assert!(!choice.requires_portal_consent);
            assert!(!choice.xwayland_fallback);
        }
    }

    // Pure Wayland with capture-only readiness stays on native Wayland and
    // never claims input injection.
    let pure_wayland = TestProbe::new(
        &[("WAYLAND_DISPLAY", "wayland-1"), ("XDG_SESSION_TYPE", "wayland")],
        true,
        false,
    );
    let choice = choose_session_capabilities(&pure_wayland, None, None, true, WaylandInputReadiness::CaptureOnly)
        .expect("native Wayland capture-only is ready");
    assert_eq!(choice.session, Session::Wayland);
    assert_eq!(choice.control.backend, Session::Wayland);
    assert_eq!(choice.input_class, InputSharingClass::Unavailable);
    assert!(
        !choice.can_inject_input,
        "capture-only Wayland must not claim input injection"
    );
    assert!(choice.requires_portal_consent);
    assert!(!choice.xwayland_fallback);
    assert_eq!(choice.control.note, None);

    // Without the wayland feature the capability selector refuses rather than
    // fabricating a choice.
    let refused = choose_session_capabilities(
        &pure_wayland,
        None,
        None,
        false,
        WaylandInputReadiness::PortalRemoteDesktopGranted,
    );
    assert!(matches!(
        refused,
        Err(Outcome::Unsupported {
            session: Session::Wayland,
            ref reason,
            ..
        }) if reason.contains("--features wayland")
    ));

    // Wayland desktop with XWayland: capture-only falls back honestly to X11.
    let xwayland = TestProbe::new(
        &[
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("DISPLAY", ":1"),
            ("XDG_SESSION_TYPE", "wayland"),
        ],
        true,
        true,
    );
    let choice = choose_session_capabilities(&xwayland, None, None, true, WaylandInputReadiness::CaptureOnly)
        .expect("XWayland fallback is ready");
    assert_eq!(choice.session, Session::Wayland);
    assert_eq!(choice.control.backend, Session::X11);
    assert_eq!(choice.input_class, InputSharingClass::SharedForeground);
    assert!(choice.can_inject_input);
    assert!(!choice.requires_portal_consent);
    assert!(choice.xwayland_fallback);
    assert!(
        choice
            .control
            .note
            .is_some_and(|note| note.contains("--session wayland")),
        "fallback note must explain how to choose native Wayland"
    );

    // Explicit Wayland choice never consults X11: capture-only stays honest.
    let explicit = choose_session_capabilities(
        &xwayland,
        Some(Session::Wayland),
        None,
        true,
        WaylandInputReadiness::CaptureOnly,
    )
    .expect("explicit wayland choice is ready");
    assert_eq!(explicit.session, Session::Wayland);
    assert_eq!(explicit.control.backend, Session::Wayland);
    assert_eq!(explicit.input_class, InputSharingClass::Unavailable);
    assert!(!explicit.can_inject_input);
    assert!(explicit.requires_portal_consent);
    assert!(!explicit.xwayland_fallback);

    // Granted portal/EIS input keeps native Wayland even beside XWayland, and
    // is honestly classified as shared foreground, never targeted background.
    for readiness in [
        WaylandInputReadiness::PortalRemoteDesktopGranted,
        WaylandInputReadiness::PortalEisGranted,
    ] {
        for probe in [&pure_wayland, &xwayland] {
            let choice = choose_session_capabilities(probe, None, None, true, readiness)
                .expect("granted Wayland input is ready");
            assert_eq!(choice.session, Session::Wayland);
            assert_eq!(choice.control.backend, Session::Wayland);
            assert_eq!(choice.input_class, InputSharingClass::SharedForeground);
            assert_ne!(choice.input_class, InputSharingClass::TargetedBackground);
            assert!(choice.can_inject_input);
            assert!(!choice.requires_portal_consent);
            assert!(!choice.xwayland_fallback);
            assert!(
                choice
                    .control
                    .note
                    .is_some_and(|note| note.contains("RemoteDesktop/EIS")),
                "granted note must name the shared-seat input route"
            );
        }
    }

    // Ambiguous signals need a choice; a remembered answer resolves them.
    let ambiguous_probe = TestProbe::new(
        &[
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("DISPLAY", ":0"),
            ("XDG_SESSION_TYPE", "x11"),
        ],
        true,
        true,
    );
    let unresolved =
        choose_session_capabilities(&ambiguous_probe, None, None, true, WaylandInputReadiness::CaptureOnly);
    assert!(matches!(
        unresolved,
        Err(Outcome::NeedsChoice {
            fallback: Some(Session::X11),
            ..
        })
    ));
    let remembered = choose_session_capabilities(
        &ambiguous_probe,
        None,
        Some(Session::X11),
        true,
        WaylandInputReadiness::CaptureOnly,
    )
    .expect("remembered choice resolves ambiguity");
    assert_eq!(remembered.session, Session::X11);
    assert_eq!(remembered.control.backend, Session::X11);
    assert!(remembered.can_inject_input);
    assert!(!remembered.xwayland_fallback);
}

// ---------------------------------------------------------------------------
// W0 overlay-decoupling static regression over workspace sources
// ---------------------------------------------------------------------------

#[test]
fn w0_overlay_decoupling_static_regression() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let wayland_path = manifest_dir.join("../../src/desktop/wayland.rs");
    let monitor_path = manifest_dir.join("../../src/desktop/macos/monitor.rs");
    let wayland_src =
        fs::read_to_string(&wayland_path).unwrap_or_else(|error| panic!("read {}: {error}", wayland_path.display()));
    let monitor_src =
        fs::read_to_string(&monitor_path).unwrap_or_else(|error| panic!("read {}: {error}", monitor_path.display()));

    // Anchors prove these are the real workspace sources, not empty or stale copies.
    assert!(
        wayland_src.contains("pub(crate) fn overlay_monitors"),
        "src/desktop/wayland.rs must still expose overlay_monitors"
    );
    assert!(wayland_src.len() > 32_768, "wayland.rs readback looks truncated");

    // The Wayland capture backend must never reference the overlay module.
    assert!(
        !wayland_src.contains("crate::overlay"),
        "src/desktop/wayland.rs must have zero crate::overlay references"
    );
    assert!(
        !wayland_src.contains("overlay::"),
        "src/desktop/wayland.rs must not reference any overlay path item"
    );
    assert!(!wayland_src.contains("deskdive::overlay"));

    // monitor.rs exposes the decoupling hook for Form B overlay wiring.
    assert!(
        monitor_src.contains("pub(crate) fn register_hover_wake_hook(hook: fn())"),
        "src/desktop/macos/monitor.rs must expose register_hover_wake_hook"
    );
    assert!(monitor_src.contains("HOVER_WAKE_HOOK.set(hook)"));
    assert!(monitor_src.contains("if let Some(hook) = HOVER_WAKE_HOOK.get()"));
    assert!(
        !monitor_src.contains("use crate::overlay"),
        "monitor.rs must not import crate::overlay"
    );
    assert!(!monitor_src.contains("use deskdive::overlay"));

    // The only crate::overlay:: code reference is the single wake_hover call,
    // directly gated by the Form B cfg.
    let overlay_refs: Vec<(usize, &str)> = monitor_src
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("crate::overlay::"))
        .collect();
    assert_eq!(
        overlay_refs.len(),
        1,
        "expected exactly one crate::overlay:: reference, got {:?}",
        overlay_refs
            .iter()
            .map(|(index, line)| (index + 1, line.trim()))
            .collect::<Vec<_>>()
    );
    let (line_index, call_line) = overlay_refs[0];
    assert_eq!(
        call_line.trim(),
        "crate::overlay::NativeOverlay::wake_hover();",
        "unexpected overlay call in monitor.rs"
    );
    assert_eq!(
        monitor_src
            .matches("crate::overlay::NativeOverlay::wake_hover()")
            .count(),
        1
    );
    let monitor_lines: Vec<&str> = monitor_src.lines().collect();
    let previous_non_empty = monitor_lines
        .iter()
        .take(line_index)
        .rev()
        .map(|line| line.trim())
        .find(|line| !line.is_empty())
        .unwrap_or("");
    assert_eq!(
        previous_non_empty, "#[cfg(all(feature = \"byok\", feature = \"i18n\"))]",
        "crate::overlay::NativeOverlay::wake_hover() must sit directly under the Form B cfg gate"
    );
}

#[test]
fn w31_01_wayland_production_desktop_stays_readonly_until_release_backend_inputs_wiring() {
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(|parent| parent.parent())
        .expect("tests/wu-3.1 sits two levels under repo root");
    let wayland_src = std::fs::read_to_string(repo_root.join("src/desktop/wayland.rs"))
        .expect("src/desktop/wayland.rs must be readable");

    assert!(
        wayland_src
            .contains("wayland Portal write requires DesktopDriver::release_backend_inputs wiring in W1 merge / W3"),
        "Wayland production write gate must state the explicit DesktopDriver::release_backend_inputs prerequisite"
    );
    for forbidden in [
        "configured_remote_input",
        "with_remote_input",
        "release_portal_inputs",
        "PortalRemoteDesktop::connect",
        "type_char_cancellable",
        "move_pointer_from_capture",
    ] {
        assert!(
            !wayland_src.contains(forbidden),
            "production wayland.rs must not expose a reachable Portal write or uncalled release path `{forbidden}` before DesktopCore::release calls DesktopDriver::release_backend_inputs"
        );
    }
    assert!(
        wayland_src.contains("fn portal_write_unavailable() -> DesktopError"),
        "Wayland input methods must route through portal_write_unavailable()"
    );
    assert_eq!(
        wayland_src.matches("Err(portal_write_unavailable())").count(),
        5,
        "move_to, button, wheel, key, and type_text must all fail closed through portal_write_unavailable()"
    );
    assert!(
        !wayland_src.contains("input_injection: true"),
        "capture-only WaylandDesktop must never advertise input_injection: true"
    );
}
