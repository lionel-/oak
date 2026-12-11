//! A lazy read in a sourced script, `defs.R`, whose callers write the same
//! names at their top level. Each test pins what every reader answers for
//! the read of `x` in a function body of `defs.R`: goto, the supplier
//! report's paths, the type, and the end-of-file reader [`File::resolve()`].
//! Help reads `f`, a function, in another function body, since help on a
//! non-function never has formals.
//!
//! R runs a sourced script in its caller's environment, so a later write in
//! the caller is what the lazy read sees at run time. When `defs.R`'s own
//! top level binds the name on every path, each file that sources it at its
//! top level gives a path that starts with that caller's end-of-file binding
//! and, unless that binding ends it, goes on to `defs.R`'s own top level.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::Definition;
use oak_db::File;
use oak_db::Name;
use oak_db::OakDatabase;
use oak_db::SupplierEvidence;
use oak_ide::callee_help;
use oak_ide::goto_definition;
use oak_types::SemanticModel;

use crate::support::install_library_package;
use crate::support::place_in_workspace_scripts;
use crate::support::upsert;

/// `defs.R`: top-level `x` and `f`, read lazily by `g()` and `h()`.
const DEFS: &str = "x <- 1L\nf <- function(own) NULL\ng <- function() x\nh <- function() f\n";

/// A caller's top-level writes of both names.
const AFTER: &str = "x <- \"after\"\nf <- function(after) NULL\n";

/// `main.R`'s later write is its end-of-file binding, which ends the path
/// from `main.R` before `defs.R`'s own top level.
#[test]
fn test_caller_rebinding_after_the_call() {
    let main = format!("source(\"defs.R\")\n{AFTER}");
    assert_eq!(
        readers(&[("defs.R", DEFS), ("main.R", &main)], 0),
        Readers {
            goto: strings(&["defs.R:1", "main.R:2"]),
            paths: strings(&[
                "own: defs.R:1 (definite)",
                "from main.R: main.R:2 (definite)"
            ]),
            help: (None, String::from("UserCode")),
            ty: Some(String::from("1L | \"after\"")),
            end_of_file: strings(&["defs.R:1", "main.R:2"]),
        }
    );
}

/// At `main.R`'s end of file `x` is the import from the call or the
/// conditional write, which together bind it on every path.
#[test]
fn test_caller_conditional_rebinding_after_the_call() {
    let main = "source(\"defs.R\")\nif (k) {\n  x <- \"after\"\n  f <- function(after) NULL\n}\n";
    assert_eq!(readers(&[("defs.R", DEFS), ("main.R", main)], 0), Readers {
        goto: strings(&["defs.R:1", "main.R:3"]),
        paths: strings(&[
            "own: defs.R:1 (definite)",
            "from main.R: defs.R:1 main.R:3 (definite)",
        ]),
        help: (None, String::from("UserCode")),
        ty: Some(String::from("1L | \"after\"")),
        end_of_file: strings(&["defs.R:1", "main.R:3"]),
    });
}

/// The call's import shadows `main.R`'s earlier write, so the path from
/// `main.R` resolves to `defs.R`'s own definition.
#[test]
fn test_caller_writing_only_before_the_call() {
    let main = "x <- \"before\"\nf <- function(before) NULL\nsource(\"defs.R\")\n";
    assert_eq!(readers(&[("defs.R", DEFS), ("main.R", main)], 0), Readers {
        paths: strings(&[
            "own: defs.R:1 (definite)",
            "from main.R: defs.R:1 (definite)"
        ]),
        ..own_definition()
    });
}

#[test]
fn test_caller_never_writing_the_name() {
    assert_eq!(
        readers(&[("defs.R", DEFS), ("main.R", "source(\"defs.R\")\n")], 0),
        Readers {
            paths: strings(&[
                "own: defs.R:1 (definite)",
                "from main.R: defs.R:1 (definite)"
            ]),
            ..own_definition()
        }
    );
}

#[test]
fn test_two_top_level_callers_one_rebinding() {
    let main = format!("source(\"defs.R\")\n{AFTER}");
    assert_eq!(
        readers(
            &[
                ("defs.R", DEFS),
                ("main.R", &main),
                ("other.R", "source(\"defs.R\")\n"),
            ],
            0
        ),
        Readers {
            goto: strings(&["defs.R:1", "main.R:2"]),
            paths: strings(&[
                "own: defs.R:1 (definite)",
                "from main.R: main.R:2 (definite)",
                "from other.R: defs.R:1 (definite)",
            ]),
            help: (None, String::from("UserCode")),
            ty: Some(String::from("1L | \"after\"")),
            end_of_file: strings(&["defs.R:1", "main.R:2"]),
        }
    );
}

/// The own top level binds the names on some paths only, so the walk goes on
/// to the caller, whose later writes end the path.
#[test]
fn test_own_binding_on_some_paths_reaches_the_caller() {
    let defs =
        "if (k) {\n  x <- 1L\n  f <- function(own) NULL\n}\ng <- function() x\nh <- function() f\n";
    let main = format!("source(\"defs.R\")\n{AFTER}");
    assert_eq!(
        readers(&[("defs.R", defs), ("main.R", &main)], 0),
        Readers {
            goto: strings(&["defs.R:2", "main.R:2"]),
            paths: strings(&[
                "own: defs.R:2 (possible)",
                "from main.R: defs.R:2 (possible), main.R:2 (definite)",
            ]),
            help: (None, String::from("UserCode")),
            ty: Some(String::from("1L | \"after\"")),
            end_of_file: strings(&["defs.R:2", "main.R:2"]),
        }
    );
}

/// Known limit: with the default `local = FALSE`, `source()` evaluates
/// `defs.R` in the global environment wherever the call sits, so at run time
/// the read sees `main.R`'s later write. Only calls at a file's top level
/// make it a top-level caller, so the answer stays `defs.R`'s own
/// definition.
#[test]
fn test_function_body_source_call_is_not_a_caller() {
    let main = format!("load <- function() source(\"defs.R\")\nload()\n{AFTER}");
    assert_eq!(
        readers(&[("defs.R", DEFS), ("main.R", &main)], 0),
        own_definition()
    );
}

/// With `local = TRUE`, the call writes `load()`'s frame, so `main.R`'s
/// top-level `x` is another variable. A call in a function body is not a
/// top-level caller, so the answer stays `defs.R`'s own definition, which
/// keeps that variable out.
#[test]
fn test_function_body_local_source_call_is_not_a_caller() {
    let main = format!("load <- function() source(\"defs.R\", local = TRUE)\nload()\n{AFTER}");
    assert_eq!(
        readers(&[("defs.R", DEFS), ("main.R", &main)], 0),
        own_definition()
    );
}

/// Known limit: a `source()` call in a top-level `local()` block evaluates
/// `defs.R` in the global environment at load time, so at run time the read
/// sees `main.R`'s later write. The block gives the call its own scope, so
/// `main.R` is not a top-level caller and the answer stays `defs.R`'s own
/// definition.
#[test]
fn test_top_level_local_block_source_call_is_not_a_caller() {
    let main = format!("local({{\n  source(\"defs.R\")\n}})\n{AFTER}");
    assert_eq!(
        readers(&[("defs.R", DEFS), ("main.R", &main)], 0),
        own_definition()
    );
}

/// Known limit: the write in the other branch is a candidate, though no run
/// that sources `defs.R` executes it.
#[test]
fn test_branch_around_the_call_writing_the_name() {
    let main =
        "if (flag) source(\"defs.R\") else {\n  x <- \"other\"\n  f <- function(other) NULL\n}\n";
    assert_eq!(readers(&[("defs.R", DEFS), ("main.R", main)], 0), Readers {
        goto: strings(&["defs.R:1", "main.R:2"]),
        paths: strings(&[
            "own: defs.R:1 (definite)",
            "from main.R: defs.R:1 main.R:2 (definite)",
        ]),
        help: (None, String::from("UserCode")),
        ty: Some(String::from("1L | \"other\"")),
        end_of_file: strings(&["defs.R:1", "main.R:2"]),
    });
}

/// `main.R` sources `defs.R` under a condition and never writes the names,
/// so at its end of file `x` is bound only on the runs that sourced
/// `defs.R`. The path from `main.R` goes on to `defs.R`'s own top level,
/// which ends it.
#[test]
fn test_conditional_caller_never_writing_the_name() {
    let main = "if (c) source(\"defs.R\")\n";
    assert_eq!(readers(&[("defs.R", DEFS), ("main.R", main)], 0), Readers {
        paths: strings(&[
            "own: defs.R:1 (definite)",
            "from main.R: defs.R:1 (possible), defs.R:1 (definite)",
        ]),
        ..own_definition()
    });
}

/// `main.R` sources `defs.R` under a condition, then rebinds the names
/// under another. Help answers from `defs.R`'s own definition: it takes each
/// path's last definite binding and drops the possible one in front of it.
#[test]
fn test_conditional_caller_with_a_conditional_rebinding() {
    let main =
        "if (c) source(\"defs.R\")\nif (d) {\n  x <- \"after\"\n  f <- function(after) NULL\n}\n";
    assert_eq!(readers(&[("defs.R", DEFS), ("main.R", main)], 0), Readers {
        goto: strings(&["defs.R:1", "main.R:3"]),
        paths: strings(&[
            "own: defs.R:1 (definite)",
            "from main.R: defs.R:1 main.R:3 (possible), defs.R:1 (definite)",
        ]),
        help: (Some(strings(&["own"])), String::from("UserCode")),
        ty: Some(String::from("1L | \"after\"")),
        end_of_file: strings(&["defs.R:1", "main.R:3"]),
    });
}

/// Known limit: only direct callers are read, so `top.R`'s writes after it
/// sources `main.R` stay out of reach.
#[test]
fn test_rebinding_two_levels_up() {
    let top = format!("source(\"main.R\")\n{}", AFTER.replace("after", "top"));
    assert_eq!(
        readers(
            &[
                ("defs.R", DEFS),
                ("main.R", "source(\"defs.R\")\n"),
                ("top.R", &top),
            ],
            0
        ),
        Readers {
            paths: strings(&[
                "own: defs.R:1 (definite)",
                "from main.R: defs.R:1 (definite)"
            ]),
            ..own_definition()
        }
    );
}

/// A top-level read runs while the caller's `source()` call runs, before
/// the caller's later writes. [`File::resolve()`] reads the end of
/// `defs.R`, after which the caller's later write runs.
#[test]
fn test_eager_read_at_the_top_level_of_the_sourced_file() {
    let defs = "x <- 1L\nf <- function(own) NULL\nx\nf\n";
    let main = format!("source(\"defs.R\")\n{AFTER}");
    assert_eq!(
        readers(&[("defs.R", defs), ("main.R", &main)], 0),
        Readers {
            end_of_file: strings(&["defs.R:1", "main.R:2"]),
            ..own_definition()
        }
    );
}

/// In a Shiny app, the later loader sibling `R/b.R` ends the own path. The
/// path from `main.R` starts with `main.R`'s later writes, which end it
/// before `R/a.R`'s own top level. `R/b.R`'s `f` has `R/a.R`'s formals, and
/// `main.R`'s `f` makes help withhold them.
#[test]
fn test_shiny_sourcing_path_after_a_loader_sibling_hit() {
    let main = format!("source(\"R/a.R\")\n{AFTER}");
    let sibling = "x <- \"sibling\"\nf <- function(own) NULL\n";
    assert_eq!(
        readers(
            &[
                ("app.R", "shinyApp(ui, server)\n"),
                ("R/a.R", DEFS),
                ("R/b.R", sibling),
                ("main.R", &main),
            ],
            1
        ),
        Readers {
            goto: strings(&["b.R:1", "main.R:2"]),
            paths: strings(&["own: b.R:1 (definite)", "from main.R: main.R:2 (definite)"]),
            help: (None, String::from("UserCode")),
            ty: Some(String::from("\"sibling\" | \"after\"")),
            end_of_file: strings(&["b.R:1", "main.R:2"]),
        }
    );
}

/// `main.R` binds the names conditionally after it sources `defs.R`.
const CONDITIONAL_CALLER: &str =
    "source(\"defs.R\")\nif (k2) {\n  x <- \"caller\"\n  f <- function(caller) NULL\n}\n";

/// `top.R` binds the names after it sources `main.R`.
const GRANDPARENT: &str = "source(\"main.R\")\nx <- \"top\"\nf <- function(top) NULL\n";

/// Neither `defs.R` nor `main.R` binds the names on every path, so the path
/// from `main.R` goes on through `main.R`'s chain to `top.R`, whose
/// writes end it.
#[test]
fn test_conditional_own_and_caller_bindings_reach_the_grandparent() {
    let defs =
        "if (k) {\n  x <- 1L\n  f <- function(own) NULL\n}\ng <- function() x\nh <- function() f\n";
    assert_eq!(
        readers(
            &[
                ("defs.R", defs),
                ("main.R", CONDITIONAL_CALLER),
                ("top.R", GRANDPARENT),
            ],
            0
        ),
        Readers {
            goto: strings(&["defs.R:2", "main.R:3", "top.R:2"]),
            paths: strings(&[
                "own: defs.R:2 (possible)",
                "from main.R: defs.R:2 (possible), defs.R:2 main.R:3 (possible), top.R:2 (definite)",
            ]),
            help: (None, String::from("UserCode")),
            ty: Some(String::from("1L | \"caller\" | \"top\"")),
            end_of_file: strings(&["defs.R:2", "main.R:3", "top.R:2"]),
        }
    );
}

/// `defs.R` binds the names on every path and `main.R` rebinds them
/// conditionally after its call. At `main.R`'s end of file the import and
/// the conditional write bind `x` on every path, so the path from `main.R`
/// ends there, before `top.R`.
#[test]
fn test_definite_own_binding_with_a_conditional_caller() {
    assert_eq!(
        readers(
            &[
                ("defs.R", DEFS),
                ("main.R", CONDITIONAL_CALLER),
                ("top.R", GRANDPARENT),
            ],
            0
        ),
        Readers {
            goto: strings(&["defs.R:1", "main.R:3"]),
            paths: strings(&[
                "own: defs.R:1 (definite)",
                "from main.R: defs.R:1 main.R:3 (definite)",
            ]),
            help: (None, String::from("UserCode")),
            ty: Some(String::from("1L | \"caller\"")),
            end_of_file: strings(&["defs.R:1", "main.R:3"]),
        }
    );
}

/// `main.R` attaches `pkg`, which exports both names, before it sources
/// `defs.R`, whose own top level binds them. The path from `main.R` ends at
/// its end-of-file binding, the import, so `pkg` is not offered.
#[test]
fn test_package_on_the_caller_search_path() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "pkg",
        &["x", "f"],
        "pkg.R",
        "x <- \"pkg\"\nf <- function(pkg) NULL\n",
    );
    let main = "library(pkg)\nsource(\"defs.R\")\n";
    assert_eq!(
        readers_in(&mut db, &[("defs.R", DEFS), ("main.R", main)], 0),
        Readers {
            paths: strings(&[
                "own: defs.R:1 (definite)",
                "from main.R: defs.R:1 (definite)"
            ]),
            ..own_definition()
        }
    );
}

/// `a.R` and `b.R` source each other at their top level, then both bind the
/// names that their function bodies read.
const MUTUAL_A: &str =
    "source(\"b.R\")\nx <- 1L\nf <- function(a) NULL\ng <- function() x\nh <- function() f\n";
const MUTUAL_B: &str =
    "source(\"a.R\")\nx <- \"b\"\nf <- function(b) NULL\ng <- function() x\nh <- function() f\n";

/// The readers in `a.R` and in `b.R`, in a fresh database whose first query
/// is in the file at `entry`.
fn mutual_readers(entry: usize) -> Vec<Readers> {
    let mut db = OakDatabase::new();
    let files: Vec<File> = [("a.R", MUTUAL_A), ("b.R", MUTUAL_B)]
        .iter()
        .map(|(name, contents)| upsert(&mut db, name, contents))
        .collect();
    place_in_workspace_scripts(&mut db, files.clone());
    let first = readers_at(&db, files[entry]);
    let second = readers_at(&db, files[1 - entry]);
    if entry == 0 {
        vec![first, second]
    } else {
        vec![second, first]
    }
}

/// Index recovery erases both `source()` edges of the cycle (see
/// `test_mutual_sourcing_devolves_to_standalone_scripts` in `oak_db`), so
/// each file reads only its own top level. [`File::resolve()`] finds nothing:
/// the cycle's `exports()` fallback is empty, yet the file's own exports bind
/// `x` on every path, which ends the walk.
fn mutual_expected() -> Vec<Readers> {
    vec![
        Readers {
            goto: strings(&["a.R:2"]),
            paths: strings(&["own: a.R:2 (definite)"]),
            help: (Some(strings(&["a"])), String::from("UserCode")),
            ty: Some(String::from("1L")),
            end_of_file: Vec::new(),
        },
        Readers {
            goto: strings(&["b.R:2"]),
            paths: strings(&["own: b.R:2 (definite)"]),
            help: (Some(strings(&["b"])), String::from("UserCode")),
            ty: Some(String::from("\"b\"")),
            end_of_file: Vec::new(),
        },
    ]
}

#[test]
fn test_mutual_sourcing_lazy_reads_entered_from_a() {
    assert_eq!(mutual_readers(0), mutual_expected());
}

#[test]
fn test_mutual_sourcing_lazy_reads_entered_from_b() {
    assert_eq!(mutual_readers(1), mutual_expected());
}

/// `defs.R`'s lazy read of `x` goes through `main.R`'s end-of-file binding,
/// `x <- y`, whose `y` is `defs.R`'s import: `y <- 2L` or `f()`'s `<<-`, whose
/// value is that same read.
const RHS_DEFS: &str = "x <- 1L\ny <- 2L\nf <- function() y <<- x\nh <- function() f\n";
const RHS_MAIN: &str = "source(\"defs.R\")\nx <- y\n";

/// The readers in `defs.R` of `scripts`, in a fresh database whose first
/// query is the `entry` reader.
fn entered_readers(scripts: &[(&str, &str)], entry: Entry) -> Readers {
    let mut db = OakDatabase::new();
    let files: Vec<File> = scripts
        .iter()
        .map(|(name, contents)| upsert(&mut db, name, contents))
        .collect();
    place_in_workspace_scripts(&mut db, files.clone());
    if let Entry::CallerRhs = entry {
        let main = files[1];
        SemanticModel::new(&db, main).type_at(last_offset(&db, main, "y\n"));
    }
    readers_entered_by(&db, files[0], entry)
}

const ENTRIES: [Entry; 4] = [Entry::Goto, Entry::Type, Entry::EndOfFile, Entry::CallerRhs];

/// The type is the cycle's fixed point: `x` is `1L` or `main.R`'s `y`, which
/// is `2L` or `x`. Every reader gives the same answers whichever meets the
/// cold database.
#[test]
fn test_caller_binding_whose_right_hand_side_reads_back_into_the_sourced_file() {
    let scripts = [("defs.R", RHS_DEFS), ("main.R", RHS_MAIN)];
    for entry in ENTRIES {
        assert_eq!(entered_readers(&scripts, entry), Readers {
            goto: strings(&["defs.R:1", "main.R:2"]),
            paths: strings(&[
                "own: defs.R:1 (definite)",
                "from main.R: main.R:2 (definite)"
            ]),
            help: (Some(Vec::new()), String::from("UserCode")),
            ty: Some(String::from("1L | 2L")),
            end_of_file: strings(&["defs.R:1", "main.R:2"]),
        });
    }
}

/// With `defs.R` also sourcing `main.R`, index recovery erases both edges of
/// the cycle, as in [`mutual_expected()`], so `defs.R` reads only its own
/// top level.
#[test]
fn test_mutual_sourcing_with_a_right_hand_side_that_reads_back() {
    let defs = format!("source(\"main.R\")\n{RHS_DEFS}");
    let scripts = [("defs.R", defs.as_str()), ("main.R", RHS_MAIN)];
    for entry in ENTRIES {
        assert_eq!(entered_readers(&scripts, entry), Readers {
            goto: strings(&["defs.R:2"]),
            paths: strings(&["own: defs.R:2 (definite)"]),
            help: (Some(Vec::new()), String::from("UserCode")),
            ty: Some(String::from("1L")),
            end_of_file: Vec::new(),
        });
    }
}

/// `top.R` sources `main.R`, which sources `defs.R` and then rebinds the
/// names. Unlike a cycle, both edges survive index recovery, and `main.R`'s
/// later write ends the path from `main.R`.
#[test]
fn test_forwarding_caller_rebinding_after_the_call() {
    let main = format!("source(\"defs.R\")\n{AFTER}");
    assert_eq!(
        readers(
            &[
                ("defs.R", DEFS),
                ("main.R", &main),
                ("top.R", "source(\"main.R\")\n"),
            ],
            0
        ),
        Readers {
            goto: strings(&["defs.R:1", "main.R:2"]),
            paths: strings(&[
                "own: defs.R:1 (definite)",
                "from main.R: main.R:2 (definite)"
            ]),
            help: (None, String::from("UserCode")),
            ty: Some(String::from("1L | \"after\"")),
            end_of_file: strings(&["defs.R:1", "main.R:2"]),
        }
    );
}

/// What each reader answers, with definitions written `<file>:<line>`.
#[derive(Debug, PartialEq, Eq)]
struct Readers {
    /// Goto at the last read of `x`.
    goto: Vec<String>,
    /// The supplier report's paths at that read, each as its start and its
    /// evidence in order.
    paths: Vec<String>,
    /// Help at the last read of `f`: the agreed formals and the binding
    /// owner.
    help: (Option<Vec<String>>, String),
    /// The type at the last read of `x`.
    ty: Option<String>,
    /// [`File::resolve()`] for `x` at the end of the file.
    end_of_file: Vec<String>,
}

/// The answer when every reader stops at `defs.R`'s own definitions.
fn own_definition() -> Readers {
    Readers {
        goto: strings(&["defs.R:1"]),
        paths: strings(&["own: defs.R:1 (definite)"]),
        help: (Some(strings(&["own"])), String::from("UserCode")),
        ty: Some(String::from("1L")),
        end_of_file: strings(&["defs.R:1"]),
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

/// The readers in the script at index `reader` of a workspace of `scripts`.
fn readers(scripts: &[(&str, &str)], reader: usize) -> Readers {
    readers_in(&mut OakDatabase::new(), scripts, reader)
}

/// [`readers()`] on `db`, which may already hold library packages.
fn readers_in(db: &mut OakDatabase, scripts: &[(&str, &str)], reader: usize) -> Readers {
    let files: Vec<File> = scripts
        .iter()
        .map(|(name, contents)| upsert(db, name, contents))
        .collect();
    place_in_workspace_scripts(db, files.clone());
    readers_at(db, files[reader])
}

/// The reader that runs first in [`readers_entered_by()`].
#[derive(Clone, Copy)]
enum Entry {
    Goto,
    Type,
    EndOfFile,
    /// The type of the last read of `y` in the second script, `main.R`'s
    /// right-hand side, so that inference starts in the caller
    /// ([`entered_readers()`] only).
    CallerRhs,
}

fn readers_at(db: &OakDatabase, file: File) -> Readers {
    readers_entered_by(db, file, Entry::Goto)
}

/// [`readers_at()`] after running the `entry` reader first, so that it is
/// the one that meets a cold database.
fn readers_entered_by(db: &OakDatabase, file: File, entry: Entry) -> Readers {
    match entry {
        Entry::Goto | Entry::CallerRhs => {},
        Entry::Type => {
            type_at(db, file);
        },
        Entry::EndOfFile => {
            end_of_file(db, file);
        },
    }
    let x = last_offset(db, file, "x\n");
    let goto = goto_definition(db, file, x)
        .iter()
        .map(|target| location(db, target.file, target.focus_range.start()))
        .collect();
    let report = file.suppliers_at(db, x).unwrap();
    let paths = report
        .paths
        .iter()
        .map(|path| {
            let start = match path.sourcing_file {
                Some(sourcing) => format!("from {}", file_name(db, sourcing)),
                None => String::from("own"),
            };
            let suppliers: Vec<String> = path
                .suppliers
                .iter()
                .map(|supplier| {
                    let evidence = match &supplier.evidence {
                        SupplierEvidence::Definitions { definitions, .. } => definitions
                            .iter()
                            .map(|definition| definition_location(db, *definition))
                            .collect::<Vec<_>>()
                            .join(" "),
                        other => format!("{other:?}"),
                    };
                    let coverage = if supplier.definite {
                        "definite"
                    } else {
                        "possible"
                    };
                    format!("{evidence} ({coverage})")
                })
                .collect();
            format!("{start}: {}", suppliers.join(", "))
        })
        .collect();
    let f = last_offset(db, file, "f\n");
    let help = callee_help(db, file, TextRange::at(f, TextSize::from(1)));
    let formals = help.callee.description.map(|description| {
        description
            .formals
            .into_iter()
            .map(|formal| formal.name)
            .collect()
    });
    let owner = format!("{:?}", help.documentation.owner());
    Readers {
        goto,
        paths,
        help: (formals, owner),
        ty: type_at(db, file),
        end_of_file: end_of_file(db, file),
    }
}

/// The type at the last read of `x`.
fn type_at(db: &OakDatabase, file: File) -> Option<String> {
    SemanticModel::new(db, file)
        .type_at(last_offset(db, file, "x\n"))
        .map(|ty| ty.display(db).to_string())
}

/// [`File::resolve()`] for `x`.
fn end_of_file(db: &OakDatabase, file: File) -> Vec<String> {
    file.resolve(db, Name::new(db, "x"))
        .iter()
        .map(|definition| definition_location(db, *definition))
        .collect()
}

fn last_offset(db: &OakDatabase, file: File, needle: &str) -> TextSize {
    TextSize::from(file.source_text(db).rfind(needle).unwrap() as u32)
}

fn definition_location(db: &OakDatabase, definition: Definition) -> String {
    let start = definition.name_range(db).unwrap().start();
    location(db, definition.file(db), start)
}

fn location(db: &OakDatabase, file: File, offset: TextSize) -> String {
    let line = file.source_text(db)[..usize::from(offset)]
        .matches('\n')
        .count() +
        1;
    format!("{}:{line}", file_name(db, file))
}

fn file_name(db: &OakDatabase, file: File) -> String {
    file.path(db).file_name().unwrap().to_string()
}
