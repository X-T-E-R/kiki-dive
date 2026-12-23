// Ported from upstream agent-sh/computer-use-linux (src/atspi_tree.rs:108-120,992-1178)

//! Unicode scalar and UTF-16 write-then-readback verification for editable
//! text controls.
//!
//! The donor drives these checks through an AT-SPI `TextProxy`; this port puts
//! the pure logic behind [`TextReadbackSource`] so it compiles on every host
//! and can be exercised deterministically without a desktop session:
//!
//! - `EditableTextSetOutcome` and the readback constants: lines 108-120.
//! - `EditableTextReadbackError`, `text_readback_matches`,
//!   `unicode_scalar_text_readback_matches`, `utf16_text_readback_matches`,
//!   `verify_editable_text_contents` and `MAX_REPORTED_READBACK_CHARS`:
//!   lines 992-1178.
//!
//! Offsets are checked with `i32::try_from` instead of the donor's `as i32`
//! truncation, and a `chunk_units == 1` read cannot stall on a surrogate pair.

/// Readback chunk size in offset units, matching the donor's
/// `EDITABLE_TEXT_READ_CHUNK_UNITS` (atspi_tree.rs:118).
pub const EDITABLE_TEXT_READ_CHUNK_UNITS: usize = 4096;

/// Characters of a mismatched readback that a failure report quotes, matching
/// the donor's `MAX_REPORTED_READBACK_CHARS` (atspi_tree.rs:1141).
pub const MAX_REPORTED_READBACK_CHARS: usize = 256;

/// Outcome of writing editable text and reading it back (atspi_tree.rs:108-115).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditableTextSetOutcome {
    Verified,
    MismatchAfterDeadline,
    ReadbackFailed,
    ReadbackTimedOut,
    PasswordUnverifiable,
}

/// Error class of a single readback call (atspi_tree.rs:992-996).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditableTextReadbackError {
    Failed,
    TimedOut,
}

/// Unit an accessibility peer counts `character_count` and `get_text` offsets
/// in. GTK-style peers count Unicode scalar values; Qt-style peers count UTF-16
/// code units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffsetEncoding {
    UnicodeScalar,
    Utf16CodeUnit,
}

/// Readback surface of one editable text control.
pub trait TextReadbackSource {
    /// Total length of the field in the peer's offset units.
    fn character_count(&mut self) -> Result<i32, EditableTextReadbackError>;

    /// Text between `start` and `end`, in the peer's offset units.
    fn get_text(&mut self, start: i32, end: i32) -> Result<String, EditableTextReadbackError>;
}

/// Converts a scalar offset in `text` to its UTF-16 code-unit offset.
///
/// Returns `None` when `scalar_offset` is past the end of `text`.
pub fn scalar_offset_to_utf16(text: &str, scalar_offset: usize) -> Option<usize> {
    let mut scalars = 0usize;
    let mut utf16 = 0usize;
    for character in text.chars() {
        if scalars == scalar_offset {
            return Some(utf16);
        }
        scalars += 1;
        utf16 += character.len_utf16();
    }
    (scalars == scalar_offset).then_some(utf16)
}

/// Converts a UTF-16 code-unit offset in `text` to its scalar offset.
///
/// Returns `None` when `utf16_offset` is past the end of `text` or falls
/// between the high and low surrogate of a supplementary scalar value.
pub fn utf16_offset_to_scalar(text: &str, utf16_offset: usize) -> Option<usize> {
    let mut scalars = 0usize;
    let mut utf16 = 0usize;
    for character in text.chars() {
        if utf16 == utf16_offset {
            return Some(scalars);
        }
        if utf16 > utf16_offset {
            return None;
        }
        scalars += 1;
        utf16 += character.len_utf16();
    }
    (utf16 == utf16_offset).then_some(scalars)
}

/// Picks the offset encoding that explains `character_count` for `requested`.
///
/// Scalar counting wins ties, matching the order in [`text_readback_matches`]
/// (atspi_tree.rs:1017-1025). A negative count or a count matching neither unit
/// returns `None`.
pub fn detect_offset_encoding(character_count: i32, requested: &str) -> Option<OffsetEncoding> {
    let count = usize::try_from(character_count).ok()?;
    if count == requested.chars().count() {
        Some(OffsetEncoding::UnicodeScalar)
    } else if count == requested.encode_utf16().count() {
        Some(OffsetEncoding::Utf16CodeUnit)
    } else {
        None
    }
}

/// Whether the text from offset `base` on starts with `requested`, with
/// offsets counted in Unicode scalars (atspi_tree.rs:1030-1057).
pub fn unicode_scalar_text_readback_matches<S: TextReadbackSource>(
    source: &mut S,
    base: usize,
    requested: &str,
    chunk_units: usize,
) -> Result<bool, EditableTextReadbackError> {
    let requested_chars = requested.chars().collect::<Vec<_>>();
    let chunk_units = chunk_units.max(1);
    let mut offset = 0usize;
    while offset < requested_chars.len() {
        let end = offset.saturating_add(chunk_units).min(requested_chars.len());
        let chunk = source.get_text(readback_offset(base, offset)?, readback_offset(base, end)?)?;
        if !chunk.chars().eq(requested_chars[offset..end].iter().copied()) {
            return Ok(false);
        }
        offset = end;
    }
    Ok(true)
}

/// The same check with offsets counted in UTF-16 code units
/// (atspi_tree.rs:1060-1089).
///
/// A chunk never ends on a high surrogate unless the pair fits inside the
/// chunk; when a one-unit chunk would be shrunk to nothing by that guard, the
/// pair is read together so the cursor still advances.
pub fn utf16_text_readback_matches<S: TextReadbackSource>(
    source: &mut S,
    base: usize,
    requested: &[u16],
    chunk_units: usize,
) -> Result<bool, EditableTextReadbackError> {
    let chunk_units = chunk_units.max(1);
    let mut offset = 0usize;
    while offset < requested.len() {
        let mut end = offset.saturating_add(chunk_units).min(requested.len());
        if end < requested.len() && (0xD800..=0xDBFF).contains(&requested[end - 1]) {
            end -= 1;
            if end == offset {
                end = offset.saturating_add(2).min(requested.len());
            }
        }
        let chunk = source.get_text(readback_offset(base, offset)?, readback_offset(base, end)?)?;
        if !chunk.encode_utf16().eq(requested[offset..end].iter().copied()) {
            return Ok(false);
        }
        offset = end;
    }
    Ok(true)
}

/// Reads the field from offset zero and checks it against `requested`
/// (atspi_tree.rs:1008-1026).
///
/// The peer's `character_count` selects the offset unit: a count equal to the
/// scalar length is read back in scalars, otherwise a count equal to the UTF-16
/// length is read back in UTF-16 code units, and any other length is a
/// mismatch. A negative count is a failed readback.
pub fn text_readback_matches<S: TextReadbackSource>(
    source: &mut S,
    requested: &str,
    chunk_units: usize,
) -> Result<bool, EditableTextReadbackError> {
    let character_count = source.character_count()?;
    if character_count < 0 {
        return Err(EditableTextReadbackError::Failed);
    }
    let character_count = usize::try_from(character_count).map_err(|_| EditableTextReadbackError::Failed)?;
    if character_count == requested.chars().count() {
        return unicode_scalar_text_readback_matches(source, 0, requested, chunk_units);
    }

    let requested_utf16 = requested.encode_utf16().collect::<Vec<_>>();
    if character_count != requested_utf16.len() {
        return Ok(false);
    }
    utf16_text_readback_matches(source, 0, &requested_utf16, chunk_units)
}

/// Polls readback up to `max_attempts.max(1)` times and maps the result to the
/// structured outcome of the write (atspi_tree.rs:1091-1138).
///
/// Password fields are unverifiable and are never read back.
pub fn verify_editable_text_sync<S: TextReadbackSource>(
    is_password: bool,
    source: &mut S,
    requested: &str,
    max_attempts: usize,
) -> EditableTextSetOutcome {
    if is_password {
        return EditableTextSetOutcome::PasswordUnverifiable;
    }
    for _ in 0..max_attempts.max(1) {
        match text_readback_matches(source, requested, EDITABLE_TEXT_READ_CHUNK_UNITS) {
            Ok(true) => return EditableTextSetOutcome::Verified,
            Ok(false) => {}
            Err(EditableTextReadbackError::Failed) => {
                return EditableTextSetOutcome::ReadbackFailed;
            }
            Err(EditableTextReadbackError::TimedOut) => {
                return EditableTextSetOutcome::ReadbackTimedOut;
            }
        }
    }
    EditableTextSetOutcome::MismatchAfterDeadline
}

/// Truncates a mismatched readback quote to [`MAX_REPORTED_READBACK_CHARS`]
/// scalar values (atspi_tree.rs:1931-1943), returning the preview and whether
/// characters were dropped.
pub fn truncate_readback_preview(text: &str) -> (String, bool) {
    let mut chars = text.chars();
    let preview = chars.by_ref().take(MAX_REPORTED_READBACK_CHARS).collect();
    let truncated = chars.next().is_some();
    (preview, truncated)
}

fn readback_offset(base: usize, delta: usize) -> Result<i32, EditableTextReadbackError> {
    base.checked_add(delta)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or(EditableTextReadbackError::Failed)
}
