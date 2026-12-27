//! Unit and contract tests for the pure-logic port of
//! `donors/computer-use-linux/src/atspi_tree.rs:108-120,992-1178`.

use wu_3_1_tests::text_verify::{
    EDITABLE_TEXT_READ_CHUNK_UNITS, EditableTextReadbackError, EditableTextSetOutcome, MAX_REPORTED_READBACK_CHARS,
    OffsetEncoding, TextReadbackSource, detect_offset_encoding, scalar_offset_to_utf16, text_readback_matches,
    truncate_readback_preview, unicode_scalar_text_readback_matches, utf16_offset_to_scalar,
    utf16_text_readback_matches, verify_editable_text_sync,
};

/// In-memory editable-text peer modeled on the donor's `FakeText`
/// (`atspi_tree.rs:2649-2716`). It serves its stored contents in whichever
/// offset encoding the peer advertises and rejects offsets that do not land on
/// a scalar boundary.
struct FakeTextSource {
    contents: String,
    encoding: OffsetEncoding,
    character_count_reads: usize,
    get_text_reads: usize,
    get_text_calls: Vec<(i32, i32)>,
    count_error: Option<EditableTextReadbackError>,
    get_text_error: Option<EditableTextReadbackError>,
    negative_count: bool,
    /// Replaces `contents` once `character_count` has been read this many
    /// times; models an app that publishes the edit asynchronously.
    pending_contents: Option<(usize, String)>,
}

impl FakeTextSource {
    fn new(contents: &str, encoding: OffsetEncoding) -> Self {
        Self {
            contents: contents.to_string(),
            encoding,
            character_count_reads: 0,
            get_text_reads: 0,
            get_text_calls: Vec::new(),
            count_error: None,
            get_text_error: None,
            negative_count: false,
            pending_contents: None,
        }
    }
}

fn scalar_offset_to_byte_index(contents: &str, offset: usize) -> Option<usize> {
    contents
        .char_indices()
        .map(|(byte_index, _)| byte_index)
        .chain(std::iter::once(contents.len()))
        .nth(offset)
}

fn utf16_offset_to_byte_index(contents: &str, offset: usize) -> Option<usize> {
    let mut utf16_offset = 0usize;
    for (byte_index, character) in contents.char_indices() {
        if utf16_offset == offset {
            return Some(byte_index);
        }
        utf16_offset += character.len_utf16();
    }
    (utf16_offset == offset).then_some(contents.len())
}

impl TextReadbackSource for FakeTextSource {
    fn character_count(&mut self) -> Result<i32, EditableTextReadbackError> {
        self.character_count_reads += 1;
        if let Some(error) = self.count_error {
            return Err(error);
        }
        if self.negative_count {
            return Ok(-1);
        }
        if let Some((after_reads, contents)) = self.pending_contents.clone()
            && self.character_count_reads >= after_reads
        {
            self.contents = contents;
            self.pending_contents = None;
        }
        let count = match self.encoding {
            OffsetEncoding::UnicodeScalar => self.contents.chars().count(),
            OffsetEncoding::Utf16CodeUnit => self.contents.encode_utf16().count(),
        };
        Ok(i32::try_from(count).expect("test fixture text length fits in i32"))
    }

    fn get_text(&mut self, start: i32, end: i32) -> Result<String, EditableTextReadbackError> {
        self.get_text_reads += 1;
        self.get_text_calls.push((start, end));
        if let Some(error) = self.get_text_error {
            return Err(error);
        }
        if start < 0 || end < start {
            return Err(EditableTextReadbackError::Failed);
        }
        let offset_to_byte = |offset: i32| match self.encoding {
            OffsetEncoding::UnicodeScalar => scalar_offset_to_byte_index(&self.contents, offset as usize),
            OffsetEncoding::Utf16CodeUnit => utf16_offset_to_byte_index(&self.contents, offset as usize),
        };
        let start = offset_to_byte(start).ok_or(EditableTextReadbackError::Failed)?;
        let end = offset_to_byte(end).ok_or(EditableTextReadbackError::Failed)?;
        Ok(self.contents[start..end].to_string())
    }
}

#[test]
fn donor_constants_match_the_ported_contract() {
    assert_eq!(EDITABLE_TEXT_READ_CHUNK_UNITS, 4096);
    assert_eq!(MAX_REPORTED_READBACK_CHARS, 256);
}

#[test]
fn scalar_offsets_map_to_utf16_at_every_scalar_boundary() {
    let text = "a🦀é𐐷z";
    assert_eq!(scalar_offset_to_utf16(text, 0), Some(0));
    assert_eq!(scalar_offset_to_utf16(text, 1), Some(1));
    assert_eq!(scalar_offset_to_utf16(text, 2), Some(3));
    assert_eq!(scalar_offset_to_utf16(text, 3), Some(4));
    assert_eq!(scalar_offset_to_utf16(text, 4), Some(6));
    assert_eq!(scalar_offset_to_utf16(text, 5), Some(7));
    assert_eq!(scalar_offset_to_utf16(text, 6), None);
    assert_eq!(scalar_offset_to_utf16(text, usize::MAX), None);

    let scalar_count = text.chars().count();
    for scalar in 0..=scalar_count {
        let utf16 = scalar_offset_to_utf16(text, scalar).expect("boundary scalar offset");
        assert_eq!(utf16_offset_to_scalar(text, utf16), Some(scalar));
    }

    assert_eq!(scalar_offset_to_utf16("", 0), Some(0));
    assert_eq!(scalar_offset_to_utf16("", 1), None);
}

#[test]
fn utf16_offsets_reject_surrogate_interiors_and_out_of_bounds() {
    let text = "a🦀é𐐷z";
    assert_eq!(utf16_offset_to_scalar(text, 0), Some(0));
    assert_eq!(utf16_offset_to_scalar(text, 1), Some(1));
    // Unit 2 falls between the high and low surrogate of 🦀.
    assert_eq!(utf16_offset_to_scalar(text, 2), None);
    assert_eq!(utf16_offset_to_scalar(text, 3), Some(2));
    assert_eq!(utf16_offset_to_scalar(text, 4), Some(3));
    // Unit 5 falls between the high and low surrogate of 𐐷.
    assert_eq!(utf16_offset_to_scalar(text, 5), None);
    assert_eq!(utf16_offset_to_scalar(text, 6), Some(4));
    assert_eq!(utf16_offset_to_scalar(text, 7), Some(5));
    assert_eq!(utf16_offset_to_scalar(text, 8), None);
    assert_eq!(utf16_offset_to_scalar(text, usize::MAX), None);

    // A trailing surrogate pair has no following scalar to trigger the check,
    // so the final equality guard must reject its interior as well.
    assert_eq!(utf16_offset_to_scalar("🦀", 0), Some(0));
    assert_eq!(utf16_offset_to_scalar("🦀", 1), None);
    assert_eq!(utf16_offset_to_scalar("🦀", 2), Some(1));
    assert_eq!(utf16_offset_to_scalar("🦀", 3), None);

    assert_eq!(utf16_offset_to_scalar("", 0), Some(0));
    assert_eq!(utf16_offset_to_scalar("", 1), None);
}

#[test]
fn offset_encoding_detection_prefers_scalars_and_rejects_negative_counts() {
    let non_bmp = "a🦀";
    assert_eq!(non_bmp.chars().count(), 2);
    assert_eq!(non_bmp.encode_utf16().count(), 3);
    assert_eq!(detect_offset_encoding(2, non_bmp), Some(OffsetEncoding::UnicodeScalar));
    assert_eq!(detect_offset_encoding(3, non_bmp), Some(OffsetEncoding::Utf16CodeUnit));
    assert_eq!(detect_offset_encoding(1, non_bmp), None);
    assert_eq!(detect_offset_encoding(4, non_bmp), None);
    assert_eq!(detect_offset_encoding(-1, non_bmp), None);
    assert_eq!(detect_offset_encoding(i32::MIN, non_bmp), None);

    // ASCII counts are identical in both encodings, so the scalar match wins.
    assert_eq!(detect_offset_encoding(5, "hello"), Some(OffsetEncoding::UnicodeScalar));
    assert_eq!(detect_offset_encoding(4, "hello"), None);

    assert_eq!(detect_offset_encoding(0, ""), Some(OffsetEncoding::UnicodeScalar));
    assert_eq!(detect_offset_encoding(-1, ""), None);
    assert_eq!(detect_offset_encoding(1, ""), None);

    assert_eq!(detect_offset_encoding(1, "🦀"), Some(OffsetEncoding::UnicodeScalar));
    assert_eq!(detect_offset_encoding(2, "🦀"), Some(OffsetEncoding::Utf16CodeUnit));
    assert_eq!(detect_offset_encoding(0, "🦀"), None);
    assert_eq!(detect_offset_encoding(3, "🦀"), None);
}

#[test]
fn unicode_scalar_readback_matches_in_chunks_after_a_base_offset() {
    let contents = "prefix🦀é内容abc";
    let base = "prefix".chars().count();
    let requested = "🦀é内容abc";
    assert_eq!(requested.chars().count(), 7);

    let mut source = FakeTextSource::new(contents, OffsetEncoding::UnicodeScalar);
    assert_eq!(
        unicode_scalar_text_readback_matches(&mut source, base, requested, 3),
        Ok(true)
    );
    assert_eq!(
        source.get_text_calls,
        vec![
            (base as i32, base as i32 + 3),
            (base as i32 + 3, base as i32 + 6),
            (base as i32 + 6, base as i32 + 7),
        ]
    );

    // Zero chunk size is clamped to one unit without panicking.
    let mut source = FakeTextSource::new(contents, OffsetEncoding::UnicodeScalar);
    assert_eq!(
        unicode_scalar_text_readback_matches(&mut source, base, requested, 0),
        Ok(true)
    );
    assert_eq!(source.get_text_calls.len(), 7);
    assert_eq!(
        source.get_text_calls.first().copied(),
        Some((base as i32, base as i32 + 1))
    );
    assert_eq!(
        source.get_text_calls.last().copied(),
        Some((base as i32 + 6, base as i32 + 7))
    );

    // An oversized chunk reads the field in one call.
    let mut source = FakeTextSource::new(contents, OffsetEncoding::UnicodeScalar);
    assert_eq!(
        unicode_scalar_text_readback_matches(&mut source, base, requested, EDITABLE_TEXT_READ_CHUNK_UNITS,),
        Ok(true)
    );
    assert_eq!(source.get_text_calls, vec![(base as i32, base as i32 + 7)]);

    // Empty requested text needs no read at all.
    let mut source = FakeTextSource::new(contents, OffsetEncoding::UnicodeScalar);
    assert_eq!(unicode_scalar_text_readback_matches(&mut source, base, "", 3), Ok(true));
    assert!(source.get_text_calls.is_empty());
}

#[test]
fn unicode_scalar_readback_reports_mismatch_and_propagates_errors() {
    let base = 0;
    let mut source = FakeTextSource::new("abcdeX", OffsetEncoding::UnicodeScalar);
    assert_eq!(
        unicode_scalar_text_readback_matches(&mut source, base, "abcdef", 2),
        Ok(false)
    );
    assert_eq!(
        source.get_text_calls,
        vec![(0, 2), (2, 4), (4, 6)],
        "readback stops at the mismatching chunk"
    );

    for error in [EditableTextReadbackError::Failed, EditableTextReadbackError::TimedOut] {
        let mut source = FakeTextSource::new("abcdef", OffsetEncoding::UnicodeScalar);
        source.get_text_error = Some(error);
        assert_eq!(
            unicode_scalar_text_readback_matches(&mut source, base, "abcdef", 2),
            Err(error)
        );
        assert_eq!(source.get_text_calls.len(), 1);
    }
}

#[test]
fn scalar_readback_rejects_unrepresentable_i32_offsets() {
    let mut source = FakeTextSource::new("abc", OffsetEncoding::UnicodeScalar);
    assert_eq!(
        unicode_scalar_text_readback_matches(&mut source, usize::MAX, "a", 4096),
        Err(EditableTextReadbackError::Failed)
    );
    assert!(source.get_text_calls.is_empty());

    let mut source = FakeTextSource::new("abc", OffsetEncoding::UnicodeScalar);
    assert_eq!(
        unicode_scalar_text_readback_matches(&mut source, i32::MAX as usize, "ab", 4096),
        Err(EditableTextReadbackError::Failed)
    );
    assert!(source.get_text_calls.is_empty());

    let mut source = FakeTextSource::new("abc", OffsetEncoding::UnicodeScalar);
    assert_eq!(
        unicode_scalar_text_readback_matches(&mut source, i32::MAX as usize + 1, "a", 4096),
        Err(EditableTextReadbackError::Failed)
    );
    assert!(source.get_text_calls.is_empty());
}

#[test]
fn utf16_readback_chunks_without_splitting_non_bmp_pairs() {
    // Donor regression `editable_text_readback_chunks_utf16_without_splitting_non_bmp`
    // (`atspi_tree.rs:3076-3102`): the crab's surrogate pair straddles the
    // first 4096-unit read boundary.
    let mut expected = "a".repeat(EDITABLE_TEXT_READ_CHUNK_UNITS - 1);
    expected.push_str("🦀é");
    expected.push_str(&"内容\n".repeat(1_200));
    let units = expected.encode_utf16().collect::<Vec<_>>();
    assert!(units.len() > EDITABLE_TEXT_READ_CHUNK_UNITS);

    // Negative control: the strict peer rejects an offset inside the pair, so
    // only the high-surrogate guard can produce a verified readback.
    let mut strict = FakeTextSource::new(&expected, OffsetEncoding::Utf16CodeUnit);
    assert_eq!(strict.get_text(0, 4096), Err(EditableTextReadbackError::Failed));

    let mut source = FakeTextSource::new(&expected, OffsetEncoding::Utf16CodeUnit);
    assert_eq!(
        utf16_text_readback_matches(&mut source, 0, &units, EDITABLE_TEXT_READ_CHUNK_UNITS),
        Ok(true)
    );
    assert!(source.get_text_reads >= 2);
    assert_eq!(source.get_text_calls[0], (0, 4095));
    assert_eq!(source.get_text_calls[1].0, 4095);
}

#[test]
fn utf16_readback_small_chunks_respect_pair_boundaries() {
    // "a🦀b" is encoded as [0x61, 0xD83E, 0xDD80, 0x62].
    let text = "a🦀b";
    let units = text.encode_utf16().collect::<Vec<_>>();
    assert_eq!(units.len(), 4);

    let mut source = FakeTextSource::new(text, OffsetEncoding::Utf16CodeUnit);
    assert_eq!(utf16_text_readback_matches(&mut source, 0, &units, 2), Ok(true));
    assert_eq!(
        source.get_text_calls,
        vec![(0, 1), (1, 3), (3, 4)],
        "a two-unit chunk ending on a high surrogate backs off by one unit"
    );

    // Chunk size one would back off to zero on the high surrogate; it must
    // advance over the whole pair instead of stalling.
    let mut source = FakeTextSource::new(text, OffsetEncoding::Utf16CodeUnit);
    assert_eq!(utf16_text_readback_matches(&mut source, 0, &units, 1), Ok(true));
    assert_eq!(source.get_text_calls, vec![(0, 1), (1, 3), (3, 4)]);

    let mut source = FakeTextSource::new(text, OffsetEncoding::Utf16CodeUnit);
    assert_eq!(utf16_text_readback_matches(&mut source, 0, &units, 0), Ok(true));
    assert_eq!(
        source.get_text_calls,
        vec![(0, 1), (1, 3), (3, 4)],
        "zero chunk size is clamped to one unit with the same pair guard"
    );

    // A leading astral scalar with a one-unit chunk reads the pair together.
    let text = "🦀a";
    let units = text.encode_utf16().collect::<Vec<_>>();
    assert_eq!(units.len(), 3);
    let mut source = FakeTextSource::new(text, OffsetEncoding::Utf16CodeUnit);
    assert_eq!(utf16_text_readback_matches(&mut source, 0, &units, 1), Ok(true));
    assert_eq!(source.get_text_calls, vec![(0, 2), (2, 3)]);

    // A lone astral scalar with a one-unit chunk also terminates.
    let units = "🦀".encode_utf16().collect::<Vec<_>>();
    let mut source = FakeTextSource::new("🦀", OffsetEncoding::Utf16CodeUnit);
    assert_eq!(utf16_text_readback_matches(&mut source, 0, &units, 1), Ok(true));
    assert_eq!(source.get_text_calls, vec![(0, 2)]);
}

#[test]
fn utf16_readback_reports_mismatch_and_propagates_errors() {
    let units = "a🦀b".encode_utf16().collect::<Vec<_>>();
    let mut source = FakeTextSource::new("a🦀c", OffsetEncoding::Utf16CodeUnit);
    assert_eq!(utf16_text_readback_matches(&mut source, 0, &units, 2), Ok(false));
    assert_eq!(source.get_text_calls, vec![(0, 1), (1, 3), (3, 4)]);

    for error in [EditableTextReadbackError::Failed, EditableTextReadbackError::TimedOut] {
        let mut source = FakeTextSource::new("a🦀b", OffsetEncoding::Utf16CodeUnit);
        source.get_text_error = Some(error);
        assert_eq!(utf16_text_readback_matches(&mut source, 0, &units, 2), Err(error));
        assert_eq!(source.get_text_calls.len(), 1);
    }

    let mut source = FakeTextSource::new("ab", OffsetEncoding::Utf16CodeUnit);
    assert_eq!(
        utf16_text_readback_matches(&mut source, usize::MAX, &[0x61], 1),
        Err(EditableTextReadbackError::Failed)
    );
    assert!(source.get_text_calls.is_empty());

    let mut source = FakeTextSource::new("ab", OffsetEncoding::Utf16CodeUnit);
    assert_eq!(
        utf16_text_readback_matches(&mut source, i32::MAX as usize, &[0x61, 0x62], 1),
        Err(EditableTextReadbackError::Failed)
    );
    assert!(source.get_text_calls.is_empty());
}

#[test]
fn text_readback_matches_supports_scalar_and_utf16_peers() {
    // Donor test `editable_text_non_bmp_readback_supports_scalar_and_utf16_peers`
    // (`atspi_tree.rs:2997-3027`).
    let requested = "🦀 GTK verified ";
    assert_eq!(requested.chars().count(), 15);
    assert_eq!(requested.encode_utf16().count(), 16);

    for encoding in [OffsetEncoding::UnicodeScalar, OffsetEncoding::Utf16CodeUnit] {
        let mut source = FakeTextSource::new(requested, encoding);
        assert_eq!(
            detect_offset_encoding(source.character_count().expect("count"), requested),
            Some(encoding)
        );
        let mut source = FakeTextSource::new(requested, encoding);
        assert_eq!(
            text_readback_matches(&mut source, requested, EDITABLE_TEXT_READ_CHUNK_UNITS),
            Ok(true),
            "{encoding:?}"
        );
        assert_eq!(source.character_count_reads, 1);
    }

    // The UTF-16 path with a one-unit chunk still advances over the leading
    // surrogate pair and verifies the field.
    let mut source = FakeTextSource::new(requested, OffsetEncoding::Utf16CodeUnit);
    assert_eq!(text_readback_matches(&mut source, requested, 1), Ok(true));
    assert_eq!(source.get_text_calls[0], (0, 2));
}

#[test]
fn text_readback_matches_rejects_matching_lengths_with_different_content() {
    // Donor test `editable_text_non_bmp_matching_count_does_not_accept_different_content`
    // (`atspi_tree.rs:3030-3073`).
    let requested = "🦀 GTK verified ";
    let published = "🦀 GTK verified!";
    assert_eq!(requested.chars().count(), published.chars().count());
    assert_eq!(requested.encode_utf16().count(), published.encode_utf16().count());

    for encoding in [OffsetEncoding::UnicodeScalar, OffsetEncoding::Utf16CodeUnit] {
        let mut source = FakeTextSource::new(published, encoding);
        assert_eq!(
            text_readback_matches(&mut source, requested, EDITABLE_TEXT_READ_CHUNK_UNITS),
            Ok(false),
            "{encoding:?}"
        );
        assert!(source.get_text_reads > 0, "{encoding:?}");
    }

    // Case and normalisation changes are mismatches too.
    let mut source = FakeTextSource::new("Hello", OffsetEncoding::UnicodeScalar);
    assert_eq!(text_readback_matches(&mut source, "hello", 4096), Ok(false));
    let mut source = FakeTextSource::new("first\r\nsecond\n", OffsetEncoding::UnicodeScalar);
    assert_eq!(text_readback_matches(&mut source, "first\nsecond\n", 4096), Ok(false));

    // A different length is a mismatch without any text read.
    let mut source = FakeTextSource::new("short", OffsetEncoding::UnicodeScalar);
    assert_eq!(text_readback_matches(&mut source, "longer", 4096), Ok(false));
    assert_eq!(source.get_text_reads, 0);
}

#[test]
fn text_readback_matches_maps_negative_counts_and_count_errors() {
    let mut source = FakeTextSource::new("abc", OffsetEncoding::UnicodeScalar);
    source.negative_count = true;
    assert_eq!(
        text_readback_matches(&mut source, "abc", 4096),
        Err(EditableTextReadbackError::Failed)
    );
    assert_eq!(source.get_text_reads, 0);

    for error in [EditableTextReadbackError::Failed, EditableTextReadbackError::TimedOut] {
        let mut source = FakeTextSource::new("abc", OffsetEncoding::UnicodeScalar);
        source.count_error = Some(error);
        assert_eq!(text_readback_matches(&mut source, "abc", 4096), Err(error));
        assert_eq!(source.get_text_reads, 0);
    }
}

#[test]
fn text_readback_matches_propagates_get_text_errors() {
    for error in [EditableTextReadbackError::Failed, EditableTextReadbackError::TimedOut] {
        for encoding in [OffsetEncoding::UnicodeScalar, OffsetEncoding::Utf16CodeUnit] {
            let mut source = FakeTextSource::new("before", encoding);
            source.get_text_error = Some(error);
            assert_eq!(
                text_readback_matches(&mut source, "after!", 4096),
                Err(error),
                "{encoding:?}"
            );
            assert_eq!(source.get_text_reads, 1);
        }
    }
}

#[test]
fn text_readback_matches_handles_empty_fields() {
    let mut source = FakeTextSource::new("", OffsetEncoding::UnicodeScalar);
    assert_eq!(text_readback_matches(&mut source, "", 4096), Ok(true));
    assert_eq!(source.get_text_reads, 0);

    let mut source = FakeTextSource::new("x", OffsetEncoding::UnicodeScalar);
    assert_eq!(text_readback_matches(&mut source, "", 4096), Ok(false));
    assert_eq!(source.get_text_reads, 0);
}

#[test]
fn verify_editable_text_skips_password_fields_without_reading() {
    // Donor test `password_text_is_unverifiable_even_when_requested_text_is_bullets`
    // (`atspi_tree.rs:3162-3184`): no readback occurs even when the requested
    // text looks like the masked bullets.
    let bullets = "•".repeat(8);
    for requested in [bullets.as_str(), "hunter2", ""] {
        let mut source = FakeTextSource::new(&bullets, OffsetEncoding::UnicodeScalar);
        assert_eq!(
            verify_editable_text_sync(true, &mut source, requested, 3),
            EditableTextSetOutcome::PasswordUnverifiable
        );
        assert_eq!(source.character_count_reads, 0);
        assert_eq!(source.get_text_reads, 0);
    }

    // Even a failing peer is never contacted for a password field.
    let mut source = FakeTextSource::new("", OffsetEncoding::UnicodeScalar);
    source.count_error = Some(EditableTextReadbackError::TimedOut);
    assert_eq!(
        verify_editable_text_sync(true, &mut source, "secret", 1),
        EditableTextSetOutcome::PasswordUnverifiable
    );
    assert_eq!(source.character_count_reads, 0);
}

#[test]
fn verify_editable_text_retries_until_async_publication() {
    // Donor test `editable_text_readback_waits_for_async_publication`
    // (`atspi_tree.rs:3105-3126`).
    let requested = "published asynchronously";
    let mut source = FakeTextSource::new("pending", OffsetEncoding::UnicodeScalar);
    source.pending_contents = Some((2, requested.to_string()));
    assert_eq!(
        verify_editable_text_sync(false, &mut source, requested, 3),
        EditableTextSetOutcome::Verified
    );
    assert_eq!(source.character_count_reads, 2);
    assert_eq!(source.get_text_reads, 1);

    // Exhausting the attempts before publication reports a mismatch.
    let mut source = FakeTextSource::new("pending", OffsetEncoding::UnicodeScalar);
    source.pending_contents = Some((3, requested.to_string()));
    assert_eq!(
        verify_editable_text_sync(false, &mut source, requested, 2),
        EditableTextSetOutcome::MismatchAfterDeadline
    );
    assert_eq!(source.character_count_reads, 2);
    assert_eq!(source.get_text_reads, 0);
}

#[test]
fn verify_editable_text_attempts_at_least_once() {
    let mut source = FakeTextSource::new("x", OffsetEncoding::UnicodeScalar);
    assert_eq!(
        verify_editable_text_sync(false, &mut source, "x", 0),
        EditableTextSetOutcome::Verified
    );
    assert_eq!(source.character_count_reads, 1);

    let mut source = FakeTextSource::new("x", OffsetEncoding::UnicodeScalar);
    assert_eq!(
        verify_editable_text_sync(false, &mut source, "y", 0),
        EditableTextSetOutcome::MismatchAfterDeadline
    );
    assert_eq!(source.character_count_reads, 1);
    assert_eq!(source.get_text_reads, 1);
}

#[test]
fn verify_editable_text_maps_readback_failures_and_timeouts() {
    // Donor tests `editable_text_missing_text_and_read_errors_are_structured_outcomes`
    // and `editable_text_negative_counts_and_stalled_readback_are_structured_outcomes`
    // (`atspi_tree.rs:3187-3247`).
    let failed = [
        (
            Some(EditableTextReadbackError::Failed),
            EditableTextSetOutcome::ReadbackFailed,
        ),
        (
            Some(EditableTextReadbackError::TimedOut),
            EditableTextSetOutcome::ReadbackTimedOut,
        ),
    ];
    for (error, expected) in failed {
        let mut source = FakeTextSource::new("before", OffsetEncoding::UnicodeScalar);
        source.count_error = error;
        assert_eq!(verify_editable_text_sync(false, &mut source, "after!", 4), expected);
        assert_eq!(source.character_count_reads, 1, "read errors are not retried");
        assert_eq!(source.get_text_reads, 0);

        let mut source = FakeTextSource::new("before", OffsetEncoding::UnicodeScalar);
        source.get_text_error = error;
        assert_eq!(verify_editable_text_sync(false, &mut source, "after!", 4), expected);
        assert_eq!(source.character_count_reads, 1);
        assert_eq!(source.get_text_reads, 1);
    }

    let mut source = FakeTextSource::new("before", OffsetEncoding::UnicodeScalar);
    source.negative_count = true;
    assert_eq!(
        verify_editable_text_sync(false, &mut source, "after!", 4),
        EditableTextSetOutcome::ReadbackFailed
    );
    assert_eq!(source.character_count_reads, 1);
    assert_eq!(source.get_text_reads, 0);
}

#[test]
fn verify_editable_text_reports_persistent_mismatch_after_all_attempts() {
    let mut source = FakeTextSource::new("before", OffsetEncoding::UnicodeScalar);
    assert_eq!(
        verify_editable_text_sync(false, &mut source, "after!", 4),
        EditableTextSetOutcome::MismatchAfterDeadline
    );
    assert_eq!(source.character_count_reads, 4);
    assert_eq!(source.get_text_reads, 4);
}

#[test]
fn verify_editable_text_handles_page_sized_non_bmp_fields() {
    let mut expected = "a".repeat(EDITABLE_TEXT_READ_CHUNK_UNITS - 1);
    expected.push_str("🦀é");
    expected.push_str(&"内容\n".repeat(1_200));

    // UTF-16 peer crosses the chunk boundary on a surrogate pair.
    let mut source = FakeTextSource::new(&expected, OffsetEncoding::Utf16CodeUnit);
    assert_eq!(
        verify_editable_text_sync(false, &mut source, &expected, 1),
        EditableTextSetOutcome::Verified
    );
    assert!(source.get_text_reads >= 2);
    assert_eq!(source.get_text_calls[0], (0, 4095));

    // Scalar peer chunks by scalar value without any pair straddle.
    let mut source = FakeTextSource::new(&expected, OffsetEncoding::UnicodeScalar);
    assert_eq!(
        verify_editable_text_sync(false, &mut source, &expected, 1),
        EditableTextSetOutcome::Verified
    );
    assert!(source.get_text_reads >= 2);
    assert_eq!(source.get_text_calls[0], (0, 4096));
}

#[test]
fn truncate_readback_preview_caps_scalars_without_splitting() {
    assert_eq!(truncate_readback_preview(""), (String::new(), false));

    let exact = "a".repeat(MAX_REPORTED_READBACK_CHARS);
    assert_eq!(
        truncate_readback_preview(&exact),
        (exact.clone(), false),
        "exactly the limit is not truncated"
    );
    let over = format!("{exact}b");
    assert_eq!(truncate_readback_preview(&over), (exact, true));

    // The limit counts scalar values, not bytes or UTF-16 code units.
    let astral = "🦀".repeat(MAX_REPORTED_READBACK_CHARS + 44);
    let (preview, truncated) = truncate_readback_preview(&astral);
    assert!(truncated);
    assert_eq!(preview.chars().count(), MAX_REPORTED_READBACK_CHARS);
    assert_eq!(preview.encode_utf16().count(), MAX_REPORTED_READBACK_CHARS * 2);
    assert_eq!(preview, "🦀".repeat(MAX_REPORTED_READBACK_CHARS));

    // The last kept scalar may itself be supplementary.
    let mixed = format!("{}🦀z", "a".repeat(MAX_REPORTED_READBACK_CHARS - 1));
    let (preview, truncated) = truncate_readback_preview(&mixed);
    assert!(truncated);
    assert_eq!(preview.chars().count(), MAX_REPORTED_READBACK_CHARS);
    assert!(preview.ends_with('🦀'));
    assert!(!preview.contains('z'));

    // Multi-line CJK readback keeps whole scalar values.
    let control = "内容\n".repeat(10_000);
    let (preview, truncated) = truncate_readback_preview(&control);
    assert!(truncated);
    assert_eq!(preview.chars().count(), MAX_REPORTED_READBACK_CHARS);
    assert!(control.starts_with(&preview));
}
