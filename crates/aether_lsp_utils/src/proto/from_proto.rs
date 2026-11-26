use std::ops::Range;

use anyhow::anyhow;
use anyhow::Context;
use biome_line_index::LineCol;
use biome_line_index::LineIndex;
use biome_line_index::WideLineCol;
use tower_lsp_server::ls_types as lsp_types;

use crate::proto::to_proto;
use crate::proto::PositionEncoding;

/// The function is used to convert a LSP position to LineCol.
pub fn line_col_from_position(
    position: lsp_types::Position,
    line_index: &LineIndex,
    position_encoding: PositionEncoding,
) -> LineCol {
    match position_encoding {
        PositionEncoding::Utf8 => LineCol {
            line: position.line,
            col: position.character,
        },
        PositionEncoding::Wide(enc) => {
            let line_col = WideLineCol {
                line: position.line,
                col: position.character,
            };
            line_index.to_utf8(enc, line_col)
        },
    }
}

/// Converts an LSP position in `text` to an offset.
///
/// Rejects missing lines, columns past their line's end, and positions inside
/// a character. Requests can carry these positions when they race an edit.
/// Without validation, a stale column can land on a later line or inside a
/// UTF-8 character, where slicing `text` panics.
///
/// [`LineIndex`] does not store the last line's length, so validation also
/// needs `text`.
//
// The column is compared with the line's end in the request's encoding before
// conversion, because the conversion adds the column to the line's start
// offset and a large stale column overflows that sum.
pub fn offset_from_position(
    position: lsp_types::Position,
    text: &str,
    line_index: &LineIndex,
    position_encoding: PositionEncoding,
) -> anyhow::Result<biome_text_size::TextSize> {
    let Some(line) = line_text(text, line_index, position.line) else {
        return Err(anyhow!(
            "Position {position:?} is past the end of the document"
        ));
    };

    // The line index records each line's wide characters, so converting the
    // line's end costs one step per wide character rather than a scan of the
    // line's text.
    let line_end = LineCol {
        line: position.line,
        col: u32::from(biome_text_size::TextSize::of(line)),
    };
    let line_end = to_proto::position_from_line_col(line_end, line_index, position_encoding)?;
    if position.character > line_end.character {
        return Err(anyhow!("Position {position:?} is past the end of its line"));
    }

    let offset = unchecked_offset_from_position(position, line_index, position_encoding)?;
    if !text.is_char_boundary(usize::from(offset)) {
        return Err(anyhow!("Position {position:?} is inside a character"));
    }

    Ok(offset)
}

/// The text of line `line` without its `\n` or `\r\n` terminator. `None` if
/// the line doesn't exist.
//
// Excluding the `\r` keeps a column between `\r` and `\n` out of range, as a
// column past the end of an LF line is.
fn line_text<'a>(text: &'a str, line_index: &LineIndex, line: u32) -> Option<&'a str> {
    let line = usize::try_from(line).ok()?;
    let start = usize::from(*line_index.newlines.get(line)?);
    let Some(next_start) = line
        .checked_add(1)
        .and_then(|next| line_index.newlines.get(next))
    else {
        return text.get(start..);
    };
    let end = usize::from(*next_start).checked_sub(1)?;
    let line_text = text.get(start..end)?;
    Some(line_text.strip_suffix('\r').unwrap_or(line_text))
}

/// Converts an LSP position to an offset, checking only that the line exists.
/// From `biome_lsp_converters::from_proto::offset()`.
fn unchecked_offset_from_position(
    position: lsp_types::Position,
    line_index: &LineIndex,
    position_encoding: PositionEncoding,
) -> anyhow::Result<biome_text_size::TextSize> {
    let line_col = line_col_from_position(position, line_index, position_encoding);

    line_index
        .offset(line_col)
        .with_context(|| format!("Position {position:?} is out of range"))
}

/// The function is used to convert a LSP range to TextRange.
/// From `biome_lsp_converters::from_proto::text_range()`.
///
/// Unlike [`offset_from_position()`], this does not reject columns past their
/// line's end or inside a character. Edit application relies on it with ranges
/// that address the exact text they change. `legacy_ide` also converts
/// code-action request ranges through it, which can be stale; `oak_lsp`
/// validates both endpoints with [`offset_from_position()`] first. Do not use it
/// to validate request positions.
pub fn text_range(
    range: lsp_types::Range,
    line_index: &LineIndex,
    position_encoding: PositionEncoding,
) -> anyhow::Result<biome_text_size::TextRange> {
    let start = unchecked_offset_from_position(range.start, line_index, position_encoding)?;
    let end = unchecked_offset_from_position(range.end, line_index, position_encoding)?;
    Ok(biome_text_size::TextRange::new(start, end))
}

/// Apply text changes to document contents.
///
/// The protocol mandates that all `TextDocumentContentChangeEvent` be applied
/// exactly in order. Each change depends on the preceding change.
///
/// If at least one of the changes is a full document change, uses the last of them
/// as the starting point and ignores all previous changes. We then know that all
/// changes after this (if any!) are incremental changes.
///
/// Handles all incremental changes after a full document change. We don't
/// typically get >1 incremental change as the user types, but we do get them in a
/// batch after a find-and-replace, or after a format-on-save request.
///
/// Some editors like VS Code send the edits in reverse order (from the bottom of
/// file -> top of file). We can take advantage of this, because applying an edit
/// on, say, line 10, doesn't invalidate the `line_index` if we then need to apply
/// an additional edit on line 5. That said, we may still have edits that cross
/// lines, so rebuilding the `line_index` is not always unavoidable.
///
/// We also normalize line endings. Changing the line length of inserted or
/// replaced text can't invalidate the text change events since the location of the
/// change itself is specified with [line, col] coordinates, separate from the
/// actual contents of the change.
pub fn apply_text_changes(
    contents: &mut String,
    mut changes: Vec<lsp_types::TextDocumentContentChangeEvent>,
    line_index: &mut LineIndex,
    position_encoding: PositionEncoding,
) {
    // If we do have a full document change, that implies the `last_start_line`
    // corresponding to that change is line 0, which will correctly force a rebuild
    // of the line index before applying any incremental changes. We don't go ahead
    // and rebuild the line index here, because it is guaranteed to be rebuilt for
    // us on the way out.
    let (changes, mut last_start_line) =
        match changes.iter().rposition(|change| change.range.is_none()) {
            Some(idx) => {
                let incremental = changes.split_off(idx + 1);
                // Unwrap: `rposition()` confirmed this index contains a full document change
                let change = changes.pop().unwrap();
                *contents = crate::line_ending::normalize(change.text);
                (incremental, 0)
            },
            None => (changes, u32::MAX),
        };

    for change in changes {
        let range = change
            .range
            .expect("`None` case already handled by finding the last full document change.");

        // If the end of this change is at or past the start of the last change, then
        // the `line_index` needed to apply this change is now invalid, so we have to
        // rebuild it.
        if range.end.line >= last_start_line {
            *line_index = biome_line_index::LineIndex::new(contents);
        }
        last_start_line = range.start.line;

        // This is a panic if we can't convert. It means we can't keep the document up
        // to date and something is very wrong.
        let range: Range<usize> = text_range(range, line_index, position_encoding)
            .expect("Can convert `range` from `Position` to `TextRange`.")
            .into();

        contents.replace_range(range, &crate::line_ending::normalize(change.text));
    }
}

/// Simple wrapper around `apply_text_changes()` that converts `TextEdit` to
/// `TextDocumentContentChangeEvent`. Prefer `apply_text_changes()` but be aware
/// of different sorting requirements mandated by the LSP protocol.
///
/// The protocol does not mandate a precise order for `TextEdit[]`. The only
/// requirements are that edits must not overlap, and for multiple inserts at
/// the same position, the array order determines the insertion order.
pub fn apply_text_edits(
    contents: &mut String,
    mut edits: Vec<lsp_types::TextEdit>,
    line_index: &mut LineIndex,
    position_encoding: PositionEncoding,
) {
    // Sort edits in reverse order by start position to ensure that edits
    // applied later in the document don’t shift the ranges of edits earlier in
    // the document. This way, edits in the bottom don't invalidate the
    // positions of edits at the top. Use stable sort to preserve the original
    // order for edits at the same position (which defines insertion order per
    // LSP spec).
    edits.sort_by(|a, b| {
        let a_start = a.range.start;
        let b_start = b.range.start;
        b_start
            .line
            .cmp(&a_start.line)
            .then_with(|| b_start.character.cmp(&a_start.character))
    });

    let changes: Vec<lsp_types::TextDocumentContentChangeEvent> = edits
        .into_iter()
        .map(|edit| lsp_types::TextDocumentContentChangeEvent {
            range: Some(edit.range),
            range_length: None,
            text: edit.new_text,
        })
        .collect();

    apply_text_changes(contents, changes, line_index, position_encoding);
}

#[cfg(test)]
mod tests {
    use biome_line_index::WideEncoding;
    use biome_text_size::TextSize;
    use tower_lsp_server::ls_types::Position;

    use super::*;

    const UTF16: PositionEncoding = PositionEncoding::Wide(WideEncoding::Utf16);

    fn offset(text: &str, line: u32, character: u32, encoding: PositionEncoding) -> Option<u32> {
        let line_index = LineIndex::new(text);
        offset_from_position(Position::new(line, character), text, &line_index, encoding)
            .ok()
            .map(u32::from)
    }

    #[test]
    fn test_offset_at_line_ends() {
        let text = "ab\ncd";
        assert_eq!(offset(text, 0, 2, UTF16), Some(2));
        assert_eq!(offset(text, 1, 2, UTF16), Some(5));
    }

    #[test]
    fn test_offset_past_end_of_line() {
        // Without the line bound, column 3 of line 0 lands at the start of line 1.
        let text = "ab\ncd";
        assert_eq!(offset(text, 0, 3, UTF16), None);
        assert_eq!(offset(text, 1, 3, UTF16), None);
        assert_eq!(offset(text, 0, 3, PositionEncoding::Utf8), None);
    }

    #[test]
    fn test_offset_excludes_crlf_terminator() {
        let text = "ab\r\ncd";
        assert_eq!(offset(text, 0, 2, UTF16), Some(2));
        assert_eq!(offset(text, 0, 3, UTF16), None);
    }

    #[test]
    fn test_offset_with_huge_column() {
        assert_eq!(offset("ab\ncd", 1, u32::MAX, UTF16), None);
        assert_eq!(offset("ab\ncd", 1, u32::MAX, PositionEncoding::Utf8), None);
    }

    #[test]
    fn test_offset_past_last_line() {
        assert_eq!(offset("ab\n", 1, 0, UTF16), Some(3));
        assert_eq!(offset("ab\n", 2, 0, UTF16), None);
    }

    #[test]
    fn test_offset_inside_a_character() {
        // U+1D465 (mathematical italic x) occupies four UTF-8 bytes and two
        // UTF-16 code units.
        let text = "𝑥 <- 1";
        assert_eq!(offset(text, 0, 1, UTF16), None);
        assert_eq!(offset(text, 0, 2, UTF16), Some(4));

        // U+00E9 (e with acute) occupies two UTF-8 bytes.
        let text = "é <- 1";
        assert_eq!(offset(text, 0, 1, PositionEncoding::Utf8), None);
        assert_eq!(offset(text, 0, 2, PositionEncoding::Utf8), Some(2));
    }

    #[test]
    fn test_text_range_is_unchecked() {
        let text = "ab\ncd";
        let line_index = LineIndex::new(text);
        let range = lsp_types::Range::new(Position::new(0, 3), Position::new(0, 3));
        let range = text_range(range, &line_index, UTF16).unwrap();
        assert_eq!(range.start(), TextSize::from(3));
    }
}
