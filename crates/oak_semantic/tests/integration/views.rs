//! The source `oak_db` assigns to each kind of step of a value walk
//! ([`UseLookup::walk_values()`]), one test per kind.

use biome_rowan::TextSize;
use oak_db::Coverage;
use oak_db::File;
use oak_db::OakDatabase;
use oak_db::Segment;
use oak_db::StepSource;
use oak_db::UseLookup;
use oak_db::ValueStep;
use oak_db::ValueVisit;

use crate::support::install_package;
use crate::support::workspace_package;
use crate::support::workspace_scripts;

/// The value walk at the last occurrence of `needle` in `file`: each path's
/// start as `own` or `from <sourcing file>`, and each step as its source, then
/// `definite`, `possible` or, for a step that doesn't bind the name,
/// `unbound`.
fn views_at(db: &OakDatabase, file: File, needle: &str) -> Vec<String> {
    let offset = TextSize::from(file.source_text(db).rfind(needle).unwrap() as u32);
    let scope = file.scope_at(db, offset);
    let use_id = scope
        .use_sites(db)
        .iter()
        .find(|(_, site)| site.range().start() == offset)
        .map(|(use_id, _)| use_id)
        .unwrap();
    let mut views = Views {
        db,
        lines: Vec::new(),
    };
    let lookup: UseLookup = file.use_lookup(db, scope.scope_id(db), use_id);
    lookup.walk_values(&mut views);
    views.lines
}

struct Views<'a> {
    db: &'a OakDatabase,
    lines: Vec<String>,
}

impl<'db> ValueVisit<'db> for Views<'_> {
    fn step(&mut self, step: ValueStep<'db>) {
        let source = match &step.source {
            StepSource::Bindings { .. } => String::from("bindings"),
            StepSource::EndOfFile(file) => format!("end of file {}", file_name(self.db, *file)),
            StepSource::EagerFile(file) => format!("eager file {}", file_name(self.db, *file)),
            StepSource::AfterSource(file, _) => {
                format!("after source in {}", file_name(self.db, *file))
            },
            StepSource::SourceCall(view) => {
                format!("source call {}", file_name(self.db, view.file()))
            },
            StepSource::Package(_) => String::from("package"),
        };
        let coverage = match step.coverage {
            None => "unbound",
            Some(Coverage::Possible) => "possible",
            Some(Coverage::Definite) => "definite",
        };
        self.lines.push(format!("{source}: {coverage}"));
    }

    fn path(&mut self, sourcing_file: Option<File>) {
        let line = match sourcing_file {
            Some(file) => format!("from {}", file_name(self.db, file)),
            None => String::from("own"),
        };
        self.lines.push(line);
    }

    fn gap(&mut self, segment: Segment) {
        self.lines.push(String::from(segment.gap_label()));
    }
}

fn file_name(db: &OakDatabase, file: File) -> String {
    file.path(db).file_name().unwrap().to_string()
}

fn lines(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| line.to_string()).collect()
}

/// A function scope and the file's own top level are read from their
/// bindings at the use.
#[test]
fn test_lexical_scope_and_own_top_level_read_their_bindings() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[(
        "main.R",
        "x <- 2\nf <- function() {\n  if (cond) x <- 1\n  x\n}\n",
    )]);
    assert_eq!(
        views_at(&db, files[0], "x\n}"),
        lines(&["bindings: possible", "own", "bindings: definite"])
    );
}

/// A loader sibling, and a sourcing file read from a function body, are read
/// at the end of the file.
#[test]
fn test_loader_sibling_at_end_of_file_and_lazy_caller_at_source() {
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "mypkg", &[
        ("a.R", "f <- function() x\n"),
        ("b.R", "x <- 1\n"),
    ]);
    assert_eq!(
        views_at(&db, files[0], "x\n"),
        lines(&["bindings: unbound", "own", "end of file b.R: definite"])
    );

    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("main.R", "x <- 1\nsource(\"helper.R\")\n"),
        ("helper.R", "g <- function() x\n"),
    ]);
    assert_eq!(
        views_at(&db, files[1], "x\n"),
        lines(&[
            "bindings: unbound",
            "own",
            "package: unbound",
            "from main.R",
            "source call main.R: definite"
        ])
    );

    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("main.R", "source('helper.R')\nx <- 2\n"),
        ("helper.R", "x <- 1\ng <- function() x\n"),
    ]);
    assert_eq!(
        views_at(&db, files[1], "x\n"),
        lines(&[
            "bindings: unbound",
            "own",
            "bindings: definite",
            "from main.R",
            "after source in main.R: possible",
            "bindings: definite"
        ])
    );
}

/// A top-level read under a function-body `source()` call runs while the
/// call runs, so the sourcing file is an eager file read, possible because
/// the call might not run in front of the read. The known call `load()`
/// adds the view at that call, where `x` is definite.
#[test]
fn test_file_layer_of_an_eager_sourcing_path_is_an_eager_file_read() {
    let eager_file = [
        "from main.R",
        "bindings: unbound",
        "eager file main.R: possible",
        "package: unbound",
    ];
    let at_call = [
        "from main.R",
        "bindings: unbound",
        "source call main.R: definite",
    ];
    let own = ["own", "bindings: unbound", "package: unbound"];
    for (call, views) in [
        ("load()\n", [&own[..], &at_call, &eager_file].concat()),
        ("", [&own[..], &eager_file].concat()),
    ] {
        let mut db = OakDatabase::new();
        let main = format!("load <- function() source(\"helper.R\")\nx <- 1\n{call}");
        let files = workspace_scripts(&mut db, &[("main.R", main.as_str()), ("helper.R", "x\n")]);
        assert_eq!(
            (call, views_at(&db, files[1], "x\n")),
            (call, lines(&views))
        );
    }
}

/// A top-level read under a top-level `source()` call reads the sourcing file
/// at the call.
#[test]
fn test_sourcing_call_layer_reads_the_call() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("main.R", "x <- 1\nsource(\"helper.R\")\n"),
        ("helper.R", "x\n"),
    ]);
    assert_eq!(
        views_at(&db, files[1], "x\n"),
        lines(&[
            "own",
            "bindings: unbound",
            "package: unbound",
            "from main.R",
            "bindings: unbound",
            "source call main.R: definite"
        ])
    );
}

/// An explicit export ends the path even without a source definition.
#[test]
fn test_package_step_without_sources() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "dplyr", Some(&["filter"]), &[]);
    let files = workspace_scripts(&mut db, &[("main.R", "library(dplyr)\nfilter\n")]);
    assert_eq!(
        views_at(&db, files[0], "filter"),
        lines(&["own", "bindings: unbound", "package: definite"])
    );
}

#[test]
fn environment_gap_is_part_of_the_lexical_prefix() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[("main.R", "x <- 1; with(df, x)")]);
    assert_eq!(
        views_at(&db, files[0], "x)"),
        lines(&[
            "bindings: unbound",
            "environment gap",
            "own",
            "bindings: definite"
        ])
    );
}
