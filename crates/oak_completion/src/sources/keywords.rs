//! Keywords and keyword snippets.

use stdext::result::ResultExt;

use crate::answer::Candidates;
use crate::answer::Exactness;
use crate::answer::Fit;
use crate::answer::NameShape;
use crate::answer::Origin;
use crate::answer::Reach;
use crate::answer::Relevance;
use crate::answer::Source;
use crate::item::ItemBuilder;

const BARE_KEYWORDS: &[&str] = &[
    "TRUE",
    "FALSE",
    "NULL",
    "Inf",
    "NaN",
    "NA",
    "NA_integer_",
    "NA_real_",
    "NA_complex_",
    "NA_character_",
    "if",
    "else",
    "repeat",
    "while",
    "function",
    "for",
    "in",
    "next",
    "break",
];

struct KeywordSnippet {
    label: &'static str,
    snippet: &'static str,
    description: &'static str,
}

const KEYWORD_SNIPPETS: &[KeywordSnippet] = &[
    KeywordSnippet {
        label: "if",
        snippet: "if (${1:condition}) {\n\t${0}\n}",
        description: "Insert `if` statement",
    },
    KeywordSnippet {
        label: "else",
        snippet: "else {\n\t${0}\n}",
        description: "Insert `else` statement",
    },
    KeywordSnippet {
        label: "repeat",
        snippet: "repeat {\n\t${0}\n}",
        description: "Insert `repeat` loop",
    },
    KeywordSnippet {
        label: "while",
        snippet: "while (${1:condition}) {\n\t${0}\n}",
        description: "Insert `while` loop",
    },
    KeywordSnippet {
        label: "fun",
        snippet: "${1:name} <- function(${2:variables}) {\n\t${0}\n}",
        description: "Define a function",
    },
    KeywordSnippet {
        label: "for",
        snippet: "for (${1:variable} in ${2:vector}) {\n\t${0}\n}",
        description: "Insert `for` loop",
    },
];

pub(crate) fn add_keywords(items: &ItemBuilder, out: &mut Candidates) {
    for keyword in BARE_KEYWORDS {
        let Some(item) = items.keyword(keyword).log_err() else {
            continue;
        };
        out.push(Source::Keywords, relevance(keyword, items), item);
    }

    for snippet in KEYWORD_SNIPPETS {
        let item = items.keyword_snippet(snippet.label, snippet.snippet, snippet.description);
        let Some(item) = item.log_err() else {
            continue;
        };
        out.push(Source::Keywords, relevance(snippet.label, items), item);
    }
}

fn relevance(label: &str, items: &ItemBuilder) -> Relevance {
    Relevance {
        fit: Fit::General,
        exact: Exactness::of(label, items.cursor),
        reach: Reach::Visible,
        shape: NameShape::of(label),
        origin: Origin::Keyword,
    }
}
