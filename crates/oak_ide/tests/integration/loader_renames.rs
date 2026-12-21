//! Cross-file renames in scripts, Shiny apps, packages and testthat tests.
//!
//! Each `<|name|>` marks a definition or use that must be renamed with all
//! the others, even when a call can reach more than one definition. Starting
//! at any marker must leave unmarked occurrences of the same name alone.

use aether_path::FilePath;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::OakDatabase;
use oak_ide::prepare_rename;
use oak_ide::rename;
use salsa::Setter;

use crate::support::install_library_package;
use crate::support::install_workspace_package_files;
use crate::support::place_in_workspace_scripts;
use crate::support::upsert;
use crate::support::workspace_url;

const OPEN: &str = "<|";
const CLOSE: &str = "|>";
const NEW_NAME: &str = "renamed";

/// A file's path and its contents with markers.
type Source = (&'static str, &'static str);

type Site = (File, TextRange);

const CLEAN: Source = ("clean.R", "<|clean_data|> <- function(x) x + 1L\n");
const PIPELINE: Source = ("pipeline.R", "pipeline <- function(x) <|clean_data|>(x)\n");
const R_CLEAN: Source = ("R/clean.R", "<|clean_data|> <- function(x) x + 1L\n");
const R_PIPELINE: Source = (
    "R/pipeline.R",
    "pipeline <- function(x) <|clean_data|>(x)\n",
);

/// A script with its own function of the same name.
const INDEPENDENT: Source = (
    "independent.R",
    "clean_data <- function(x) x * 2L\nclean_data(3L)\n",
);

/// `contents` without its markers, and the range of each marked name.
fn unmarked(contents: &str) -> (String, Vec<TextRange>) {
    let mut text = String::new();
    let mut ranges = Vec::new();
    let mut rest = contents;
    while let Some((before, marked)) = rest.split_once(OPEN) {
        let Some((name, after)) = marked.split_once(CLOSE) else {
            panic!("Unclosed marker in {contents:?}");
        };
        text.push_str(before);
        let start = TextSize::from(text.len() as u32);
        text.push_str(name);
        ranges.push(TextRange::new(start, TextSize::from(text.len() as u32)));
        rest = after;
    }
    text.push_str(rest);
    (text, ranges)
}

fn unmarked_sources(sources: &[Source]) -> (Vec<(&'static str, String)>, Vec<Vec<TextRange>>) {
    sources
        .iter()
        .map(|(path, contents)| {
            let (text, ranges) = unmarked(contents);
            ((*path, text), ranges)
        })
        .unzip()
}

fn check_scripts(name: &str, sources: &[Source]) {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "shiny", &["renderText"], "render.R", "");
    let (texts, ranges) = unmarked_sources(sources);
    let files: Vec<File> = texts
        .iter()
        .map(|(path, text)| upsert(&mut db, path, text))
        .collect();
    place_in_workspace_scripts(&mut db, files.clone());
    check_renames(&db, name, &sites(&files, ranges));
}

/// Check a package with `sources` in `R/`, in collation order, and `tests` in
/// `tests/testthat/`.
fn check_package(name: &str, sources: &[Source], tests: &[Source]) {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "testthat", &["test_that"], "test-that.R", "");
    let (texts, mut ranges) = unmarked_sources(sources);
    let texts: Vec<(&str, &str)> = texts
        .iter()
        .map(|(path, text)| (*path, text.as_str()))
        .collect();
    let mut files = install_workspace_package_files(&mut db, "pkg", &[], &texts);
    let package = files[0].package(&db).unwrap();

    let (texts, test_ranges) = unmarked_sources(tests);
    let scripts: Vec<File> = texts
        .into_iter()
        .map(|(path, text)| {
            File::new(
                &db,
                FilePath::from_url(&workspace_url(&format!("pkg/tests/testthat/{path}"))),
                FileRevision::zero(),
                Some(text),
                Some(package),
            )
        })
        .collect();
    package.set_scripts(&mut db).to(scripts.clone());

    files.extend(scripts);
    ranges.extend(test_ranges);
    check_renames(&db, name, &sites(&files, ranges));
}

fn sites(files: &[File], ranges: Vec<Vec<TextRange>>) -> Vec<Site> {
    files
        .iter()
        .zip(ranges)
        .flat_map(|(file, ranges)| ranges.into_iter().map(|range| (*file, range)))
        .collect()
}

/// At each marked site, [`prepare_rename()`] must return the marked range
/// and name. [`rename()`] must edit exactly the marked sites in any order.
fn check_renames(db: &OakDatabase, name: &str, sites: &[Site]) {
    assert!(sites.len() > 1);
    let mut expected: Vec<_> = sites
        .iter()
        .map(|site| shown(db, *site, NEW_NAME))
        .collect();
    expected.sort();
    for &(file, range) in sites {
        let cursor = shown(db, (file, range), name);
        let prepared = prepare_rename(db, file, range.start()).map_err(|err| err.to_string());
        assert_eq!(
            (&cursor, prepared),
            (&cursor, Ok(Some((range, name.to_string()))))
        );
        let edits = rename(db, file, range.start(), NEW_NAME)
            .map(|edits| {
                let mut edits: Vec<_> = edits
                    .iter()
                    .map(|edit| shown(db, (edit.file, edit.range), &edit.new_text))
                    .collect();
                edits.sort();
                edits
            })
            .map_err(|err| err.to_string());
        assert_eq!((&cursor, edits), (&cursor, Ok(expected.clone())));
    }
}

/// Use the file's URL so assertion failures identify the file.
fn shown(db: &OakDatabase, (file, range): Site, text: &str) -> (String, u32, u32, String) {
    (
        file.path(db).to_url().to_string(),
        range.start().into(),
        range.end().into(),
        text.to_string(),
    )
}

#[test]
fn test_rename_across_sourced_scripts() {
    let rows: &[&[Source]] = &[
        &[
            (
                "main.R",
                "source(\"clean.R\")\nsource(\"pipeline.R\")\nanswer <- <|clean_data|>(1L) + pipeline(2L)\n",
            ),
            CLEAN,
            PIPELINE,
            INDEPENDENT,
        ],
        &[
            (
                "main.R",
                "sourceDir(\"R\")\nanswer <- <|clean_data|>(1L) + pipeline(2L)\n",
            ),
            R_CLEAN,
            R_PIPELINE,
        ],
    ];
    for sources in rows {
        check_scripts("clean_data", sources);
    }
}

/// After `init()` returns, the script can call `clean_data()` just as if it
/// had sourced the files directly.
#[test]
fn test_rename_across_scripts_sourced_by_a_helper() {
    let rows: &[&[Source]] = &[
        &[
            (
                "main.R",
                "init <- function() {\n  source(\"clean.R\")\n  source(\"pipeline.R\")\n}\ninit()\nanswer <- <|clean_data|>(1L) + pipeline(2L)\n",
            ),
            CLEAN,
            PIPELINE,
            INDEPENDENT,
        ],
        &[
            (
                "main.R",
                "init <- function() sourceDir(\"R\")\ninit()\nanswer <- <|clean_data|>(1L) + pipeline(2L)\n",
            ),
            R_CLEAN,
            R_PIPELINE,
        ],
        // The call after `init()` may read either file's definition, so the
        // two rename together.
        &[
            (
                "main.R",
                "flag <- interactive()\ninit <- function() {\n  if (flag) source(\"fast.R\") else source(\"slow.R\")\n}\ninit()\nanswer <- <|clean_data|>(1L)\n",
            ),
            ("fast.R", "<|clean_data|> <- function(x) x + 1L\n"),
            ("slow.R", "<|clean_data|> <- function(x) x + 2L\n"),
        ],
    ];
    for sources in rows {
        check_scripts("clean_data", sources);
    }
}

/// `load()` takes a file or directory path from its caller. In the last
/// row, `init()` passes its arguments to `load()`, so renaming `clean_data()`
/// must also update the call inside `init()`.
#[test]
fn test_rename_across_scripts_sourced_by_a_helper_with_an_argument() {
    let rows: &[&[Source]] = &[
        &[
            (
                "main.R",
                "load <- function(path) source(path)\nload(\"clean.R\")\nload(\"pipeline.R\")\nanswer <- <|clean_data|>(1L) + pipeline(2L)\n",
            ),
            CLEAN,
            PIPELINE,
            INDEPENDENT,
        ],
        &[
            (
                "main.R",
                "load <- function(dir) sourceDir(dir)\nload(\"R\")\nanswer <- <|clean_data|>(1L) + pipeline(2L)\n",
            ),
            R_CLEAN,
            R_PIPELINE,
            INDEPENDENT,
        ],
        &[
            (
                "main.R",
                "load <- function(path) source(path)\ninit <- function() {\n  load(\"clean.R\")\n  load(\"pipeline.R\")\n}\ninit()\nanswer <- <|clean_data|>(1L) + pipeline(2L)\n",
            ),
            CLEAN,
            PIPELINE,
            INDEPENDENT,
        ],
        &[
            (
                "main.R",
                "load <- function(path) source(path)\ninit <- function(first, second) {\n  load(first)\n  load(second)\n  <|clean_data|>(0L)\n}\ninit(\"clean.R\", \"pipeline.R\")\nanswer <- <|clean_data|>(1L) + pipeline(2L)\n",
            ),
            CLEAN,
            PIPELINE,
            INDEPENDENT,
        ],
    ];
    for sources in rows {
        check_scripts("clean_data", sources);
    }
}

#[test]
fn test_rename_in_a_shiny_app_leaves_another_app_alone() {
    check_scripts("clean_data", &[
        (
            "one/app.R",
            "server <- function(input, output) {\n  output$total <- renderText(<|clean_data|>(input$n))\n}\nshinyApp(fluidPage(), server)\n",
        ),
        ("one/R/clean.R", "<|clean_data|> <- function(x) x + 1L\n"),
        (
            "one/R/pipeline.R",
            "pipeline <- function(x) <|clean_data|>(x)\n",
        ),
        (
            "two/app.R",
            "server <- function(input, output) {\n  output$total <- renderText(clean_data(input$n))\n}\nshinyApp(fluidPage(), server)\n",
        ),
        ("two/R/clean.R", "clean_data <- function(x) x * 2L\n"),
    ]);
}

/// `a.R` loads before `b.R`, but `pipeline()` looks up `clean_data()` only
/// when called. The top-level call in `c.R` runs after `b.R` loads.
#[test]
fn test_rename_across_a_package_collation() {
    check_package(
        "clean_data",
        &[
            ("a.R", "pipeline <- function(x) <|clean_data|>(x)\n"),
            ("b.R", "<|clean_data|> <- function(x) x + 1L\n"),
            ("c.R", "answer <- <|clean_data|>(1L)\n"),
        ],
        &[],
    );
}

#[test]
fn test_rename_a_testthat_helper_leaves_a_test_file_with_its_own_alone() {
    check_package(
        "make_case",
        &[("a.R", "add_one <- function(x) x + 1L\n")],
        &[
            ("helper-a.R", "<|make_case|> <- function() 1L\n"),
            (
                "helper-b.R",
                "make_pair <- function() c(<|make_case|>(), 2L)\n",
            ),
            ("setup.R", "case <- <|make_case|>()\n"),
            (
                "test-a.R",
                "test_that(\"it adds one\", {\n  expect_equal(add_one(<|make_case|>()), 2L)\n})\ntest_that(\"it adds one twice\", {\n  expect_equal(add_one(add_one(<|make_case|>())), 3L)\n})\n",
            ),
            (
                "test-other.R",
                "make_case <- function() 5L\ntest_that(\"it adds one to its own\", {\n  expect_equal(add_one(make_case()), 6L)\n})\n",
            ),
        ],
    );
}
