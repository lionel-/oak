//! Checks the diagnostic reference in `docs/diagnostics/` against
//! `DiagnosticKind`: one page per code, titled by its code, and marked examples
//! that produce the reports they claim.
//!
//! A page marks an example with classes on an R code block, which Quarto
//! renders as plain source:
//!
//! - ```` ```{.r .oak-flagged at="..."} ````: Oak reports exactly one
//!   diagnostic, with the page's code, over the only occurrence of `at` in the
//!   block by default. If `at` occurs more than once, use `within="..."`
//!   to restrict the search to text that occurs once and contains `at` once.
//! - ```` ```{.r .oak-quiet} ````: Oak reports nothing.
//!
//! Each example is analysed on its own, as `example.R`, with only
//! `INSTALLED_PACKAGES` installed. Examples that need other files or package
//! fixtures belong in `file_diagnostics.rs`.

use std::collections::BTreeSet;
use std::fs;
use std::mem;
use std::path::Path;
use std::path::PathBuf;

use anyhow::anyhow;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::testing::file_path;
use oak_db::testing::install_packages;
use oak_db::testing::TestDb;
use oak_db::File;
use oak_db::FileRevision;
use oak_diagnostics::check_file;
use oak_diagnostics::CheckSettings;
use oak_diagnostics::DiagnosticKind;
use yaml_rust2::YamlLoader;

/// The packages installed for every example. Pages that rely on them say so.
const INSTALLED_PACKAGES: [&str; 1] = ["ggplot2"];

/// The pages with marked examples. Each needs at least one flagged example and
/// one quiet control.
const PAGES_WITH_EXAMPLES: [&str; 2] = ["partial-argument-match", "uninstalled-package"];

#[test]
fn test_diagnostic_catalogue_lists_every_declared_kind() -> anyhow::Result<()> {
    // `DiagnosticKind::ALL` is written out by hand, so compare it with the
    // variants the enum declares.
    let source = syn::parse_file(include_str!("../../src/kind.rs"))?;
    let Some(declared) = source.items.iter().find_map(|item| match item {
        syn::Item::Enum(item) if item.ident == "DiagnosticKind" => Some(
            item.variants
                .iter()
                .map(|variant| variant.ident.to_string())
                .collect::<Vec<_>>(),
        ),
        _ => None,
    }) else {
        return Err(anyhow!("`DiagnosticKind` is not declared in `kind.rs`"));
    };

    let listed: Vec<String> = DiagnosticKind::ALL
        .iter()
        .map(|kind| format!("{kind:?}"))
        .collect();
    assert_eq!(listed, declared);
    Ok(())
}

#[test]
fn test_diagnostic_catalogue_codes_are_unique_kebab_case() {
    let mut codes: Vec<&str> = DiagnosticKind::ALL
        .iter()
        .map(|kind| kind.as_str())
        .collect();

    let malformed: Vec<&str> = codes
        .iter()
        .copied()
        .filter(|code| !is_kebab_case(code))
        .collect();
    assert_eq!(malformed, Vec::<&str>::new());

    codes.sort_unstable();
    let duplicated: Vec<&str> = codes
        .windows(2)
        .filter(|pair| pair[0] == pair[1])
        .map(|pair| pair[0])
        .collect();
    assert_eq!(duplicated, Vec::<&str>::new());
}

#[test]
fn test_diagnostic_catalogue_stable_kinds() {
    // Update `docs/diagnostics/index.qmd` when this list changes.
    let stable: Vec<&str> = DiagnosticKind::ALL
        .iter()
        .filter(|kind| !kind.is_experimental())
        .map(|kind| kind.as_str())
        .collect();
    assert_eq!(stable, ["analysis-limit", "partial-argument-match"]);
}

#[test]
fn test_diagnostic_catalogue_has_one_page_per_code() -> anyhow::Result<()> {
    let mut pages = BTreeSet::new();
    for entry in fs::read_dir(docs_dir())? {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "qmd") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            return Err(anyhow!("Unreadable page name: {}", path.display()));
        };
        // The listing of all pages.
        if stem == "index" {
            continue;
        }
        pages.insert(stem.to_string());
    }

    let codes: BTreeSet<String> = DiagnosticKind::ALL
        .iter()
        .map(|kind| kind.as_str().to_string())
        .collect();
    assert_eq!(pages, codes);
    Ok(())
}

#[test]
fn test_diagnostic_catalogue_pages_are_titled_by_code() -> anyhow::Result<()> {
    let mut titles = Vec::new();
    let mut expected = Vec::new();
    for kind in DiagnosticKind::ALL {
        let code = kind.as_str();
        let (title, description) = front_matter(&read_page(code)?)?;
        titles.push((title, description.is_some_and(|text| !text.is_empty())));
        expected.push((format!("`{code}`"), true));
    }
    assert_eq!(titles, expected);
    Ok(())
}

#[test]
fn test_diagnostic_catalogue_examples() -> anyhow::Result<()> {
    let mut pages_with_examples = BTreeSet::new();
    let mut actual = Vec::new();
    let mut expected = Vec::new();

    for kind in DiagnosticKind::ALL {
        let code = kind.as_str();
        let examples = parse_examples(&read_page(code)?)
            .map_err(|err| anyhow!("Malformed example in `{code}.qmd`: {err}"))?;
        if examples.is_empty() {
            continue;
        }
        if !examples.iter().any(|example| example.flagged_at.is_some()) ||
            !examples.iter().any(|example| example.flagged_at.is_none())
        {
            return Err(anyhow!(
                "`{code}.qmd` needs both a flagged example and a quiet control"
            ));
        }
        pages_with_examples.insert(code);

        for example in examples {
            let label = format!("{code}.qmd:{}", example.line);
            let reports = match example.flagged_at {
                Some(range) => vec![(code, range)],
                None => Vec::new(),
            };
            expected.push((label.clone(), reports));
            actual.push((label, reports_for(&example.source)));
        }
    }

    assert_eq!(pages_with_examples, BTreeSet::from(PAGES_WITH_EXAMPLES));
    assert_eq!(actual, expected);
    Ok(())
}

fn is_kebab_case(code: &str) -> bool {
    code.split('-')
        .all(|word| !word.is_empty() && word.chars().all(|char| char.is_ascii_lowercase()))
}

fn docs_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/diagnostics")
}

fn read_page(code: &str) -> anyhow::Result<String> {
    let path = docs_dir().join(format!("{code}.qmd"));
    fs::read_to_string(&path).map_err(|err| anyhow!("Can't read {}: {err}", path.display()))
}

/// The page's `title` and `description`.
fn front_matter(page: &str) -> anyhow::Result<(String, Option<String>)> {
    let Some(rest) = page.strip_prefix("---\n") else {
        return Err(anyhow!("Page doesn't start with front matter"));
    };
    let Some((yaml, _)) = rest.split_once("\n---\n") else {
        return Err(anyhow!("Unterminated front matter"));
    };
    let documents = YamlLoader::load_from_str(yaml)?;
    let Some(document) = documents.first() else {
        return Err(anyhow!("Empty front matter"));
    };
    let Some(title) = document["title"].as_str() else {
        return Err(anyhow!("Front matter has no `title`"));
    };
    let description = document["description"].as_str().map(str::to_string);
    Ok((title.to_string(), description))
}

struct Example {
    /// The line of the opening fence, counted from 1.
    line: usize,
    source: String,
    /// `None` for a quiet control.
    flagged_at: Option<TextRange>,
}

/// The marked examples on `page`, in order. Fails on a marker it can't read
/// rather than skipping the block, so a typo can't silently drop an example.
fn parse_examples(page: &str) -> anyhow::Result<Vec<Example>> {
    let mut examples = Vec::new();
    let mut lines = page.lines().enumerate();

    while let Some((index, line)) = lines.next() {
        let Some(info) = line.strip_prefix("```") else {
            continue;
        };

        let mut body = Vec::new();
        let mut closed = false;
        for (_, line) in lines.by_ref() {
            if line.trim_end() == "```" {
                closed = true;
                break;
            }
            body.push(line);
        }
        if !closed {
            return Err(anyhow!("line {}: unclosed code block", index + 1));
        }

        if !info.contains("oak-") {
            continue;
        }
        let source = body
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        let flagged_at = parse_marker(info.trim(), &source)
            .map_err(|err| anyhow!("line {}: {err}", index + 1))?;
        examples.push(Example {
            line: index + 1,
            source,
            flagged_at,
        });
    }

    Ok(examples)
}

/// Returns the expected diagnostic range for `.oak-flagged` and `None`
/// for `.oak-quiet`.
fn parse_marker(info: &str, source: &str) -> anyhow::Result<Option<TextRange>> {
    let Some(inner) = info
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return Err(anyhow!(
            "expected `{{.r .oak-flagged at=\"...\"}}` or `{{.r .oak-quiet}}`, got `{info}`"
        ));
    };

    let mut classes = Vec::new();
    let mut at = None;
    let mut within = None;
    for token in attribute_tokens(inner)? {
        if let Some(class) = token.strip_prefix('.') {
            classes.push(class.to_string());
            continue;
        }
        let (attribute, value) = match token.split_once('=') {
            Some(("at", value)) => (&mut at, value),
            Some(("within", value)) => (&mut within, value),
            _ => return Err(anyhow!("unknown attribute `{token}`")),
        };
        let Some(value) = value
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
        else {
            return Err(anyhow!("the value must be quoted: `{token}`"));
        };
        *attribute = Some(value.to_string());
    }

    let classes: Vec<&str> = classes.iter().map(String::as_str).collect();
    match (classes.as_slice(), at, within) {
        (["r", "oak-quiet"], None, None) => Ok(None),
        (["r", "oak-flagged"], Some(at), None) => {
            let start = only_occurrence(source, &at)?;
            Ok(Some(range_at(start, &at)?))
        },
        (["r", "oak-flagged"], Some(at), Some(within)) => {
            let start = only_occurrence(source, &within)? + only_occurrence(&within, &at)?;
            Ok(Some(range_at(start, &at)?))
        },
        (classes, at, within) => Err(anyhow!(
            "expected `.r .oak-flagged` with `at` or `.r .oak-quiet` without it, got classes \
             {classes:?}, `at` {at:?} and `within` {within:?}"
        )),
    }
}

fn only_occurrence(text: &str, part: &str) -> anyhow::Result<usize> {
    let starts: Vec<usize> = text.match_indices(part).map(|(start, _)| start).collect();
    let [start] = starts.as_slice() else {
        return Err(anyhow!(
            "`{part}` occurs {} times in `{text}`, not once",
            starts.len()
        ));
    };
    Ok(*start)
}

fn range_at(start: usize, text: &str) -> anyhow::Result<TextRange> {
    let start = TextSize::try_from(start)?;
    let len = TextSize::try_from(text.len())?;
    Ok(TextRange::at(start, len))
}

/// Splits Pandoc attributes on whitespace outside double quotes.
fn attribute_tokens(attributes: &str) -> anyhow::Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut quoted = false;
    for char in attributes.chars() {
        match char {
            '"' => {
                quoted = !quoted;
                token.push(char);
            },
            char if char.is_whitespace() && !quoted => {
                if !token.is_empty() {
                    tokens.push(mem::take(&mut token));
                }
            },
            char => token.push(char),
        }
    }
    if quoted {
        return Err(anyhow!("unclosed quote in `{attributes}`"));
    }
    if !token.is_empty() {
        tokens.push(token);
    }
    Ok(tokens)
}

/// The code and range of each diagnostic Oak reports for `source`.
fn reports_for(source: &str) -> Vec<(&'static str, TextRange)> {
    let mut db = TestDb::new();
    install_packages(&mut db, &INSTALLED_PACKAGES);
    let file = File::new(
        &db,
        file_path("example.R"),
        FileRevision::zero(),
        Some(source.to_string()),
        None,
    );
    check_file(&db, file, &CheckSettings {
        experimental: true,
        console_input: false,
    })
    .iter()
    .map(|diagnostic| (diagnostic.kind().as_str(), diagnostic.range()))
    .collect()
}
