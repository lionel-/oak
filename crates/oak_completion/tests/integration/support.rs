//! Shared helpers for the `oak_completion` integration suite. Snippets mark
//! the cursor with `<|>`, which no R code in the tests contains.

use aether_path::FilePath;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_completion::ArgumentsStatus;
use oak_completion::CompletionAnswer;
use oak_completion::CompletionContext;
use oak_completion::ContextKind;
use oak_completion::CursorFacts;
use oak_completion::GeneralContext;
use oak_completion::NameUsage;
use oak_completion::PipeSite;
use oak_completion::Reference;
use oak_completion::SubsetSite;
use oak_completion::TypedText;
use oak_completion::recognize;
use oak_db::OakDatabase;
use oak_ide::CallArgument;
use oak_ide::CallSite;
use oak_scan::DbScan;
use url::Url;

const CURSOR: &str = "<|>";

pub fn context_at(code: &str) -> Option<CompletionContext> {
    recognize_at(code, None)
}

pub fn context_triggered_at(code: &str, trigger: char) -> Option<CompletionContext> {
    recognize_at(code, Some(trigger))
}

pub fn labels(answer: &CompletionAnswer) -> Vec<&str> {
    answer
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect()
}

fn recognize_at(code: &str, trigger: Option<char>) -> Option<CompletionContext> {
    let (text, offset) = split_cursor(code);
    let mut db = OakDatabase::new();
    let file = db.upsert_editor(FilePath::from_url(&file_url()), text);
    recognize(&db, file, offset, trigger)
}

fn split_cursor(code: &str) -> (String, TextSize) {
    let Some(offset) = code.find(CURSOR) else {
        panic!("no cursor in {code:?}");
    };
    let text = code.replacen(CURSOR, "", 1);
    (text, TextSize::from(offset as u32))
}

fn file_url() -> Url {
    // `Url::to_file_path()` on Windows requires a drive letter
    if cfg!(windows) {
        Url::parse("file:///C:/project/R/test.R").unwrap()
    } else {
        Url::parse("file:///project/R/test.R").unwrap()
    }
}

/// The expected recognition of a cursor at `at`.
pub fn context(
    kind: ContextKind,
    at: u32,
    typed: Option<TypedText>,
    name: NameUsage,
) -> Option<CompletionContext> {
    Some(CompletionContext {
        kind,
        cursor: CursorFacts {
            offset: offset(at),
            typed,
            name,
        },
    })
}

pub fn range(start: u32, end: u32) -> TextRange {
    TextRange::new(TextSize::from(start), TextSize::from(end))
}

pub fn offset(offset: u32) -> TextSize {
    TextSize::from(offset)
}

/// Typed text `text` starting at `start`.
pub fn typed(start: u32, text: &str) -> Option<TypedText> {
    quoted_typed(start, text, text)
}

/// Typed text `text` of a backquoted name, which spells `name`.
pub fn quoted_typed(start: u32, text: &str, name: &str) -> Option<TypedText> {
    Some(TypedText {
        range: range(start, start + text.len() as u32),
        text: text.to_string(),
        name: name.to_string(),
    })
}

/// The usage at an empty position, where no name is written yet.
pub fn no_name(at: u32, reference: Reference) -> NameUsage {
    NameUsage {
        text: String::new(),
        range: range(at, at),
        reference,
        arguments: ArgumentsStatus::Absent,
        cursor_at_end: true,
    }
}

/// The usage of the existing name `text` starting at `start`.
pub fn name(
    text: &str,
    start: u32,
    reference: Reference,
    arguments: ArgumentsStatus,
    cursor_at_end: bool,
) -> NameUsage {
    NameUsage {
        text: text.to_string(),
        range: range(start, start + text.len() as u32),
        reference,
        arguments,
        cursor_at_end,
    }
}

/// The usage of the existing backquoted name `text`, written over
/// `start..end` with its backquotes.
pub fn quoted_name(
    text: &str,
    start: u32,
    end: u32,
    reference: Reference,
    cursor_at_end: bool,
) -> NameUsage {
    NameUsage {
        text: text.to_string(),
        range: range(start, end),
        reference,
        arguments: ArgumentsStatus::Absent,
        cursor_at_end,
    }
}

pub fn general(
    call: Option<CallSite>,
    subset: Option<SubsetSite>,
    pipe: Option<PipeSite>,
    names: bool,
) -> ContextKind {
    ContextKind::General(GeneralContext {
        call,
        subset,
        pipe,
        names,
    })
}

pub fn pipe(root: &str, call_receives_root: bool) -> Option<PipeSite> {
    Some(PipeSite {
        root: root.to_string(),
        call_receives_root,
    })
}

pub fn argument(name: Option<&str>, value: Option<&str>, start: u32, end: u32) -> CallArgument {
    CallArgument {
        name: name.map(str::to_string),
        value: value.map(str::to_string),
        range: range(start, end),
    }
}
