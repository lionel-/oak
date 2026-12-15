//! The steps [`LookupWalk`] visits on each path, read from the walk itself
//! rather than projected by a reader.

use crate::file_imports::SourcingPath;
use crate::lookup_walk::Coverage;
use crate::lookup_walk::CursorLookup;
use crate::lookup_walk::LookupWalk;
use crate::lookup_walk::Segment;
use crate::lookup_walk::Step;
use crate::lookup_walk::Visit;
use crate::tests::lookup_readers::workspace_scripts;
use crate::tests::test_db::TestDb;
use crate::CalleeWrites;
use crate::Db;
use crate::Definition;
use crate::File;

/// `defs.R`: top-level `x`, read lazily by `g()`.
const DEFS: &str = "x <- 1L\ng <- function() x\n";

/// A workspace of scripts, the index of the one that reads `x`, and the
/// paths [`walk_paths()`] gives.
type Row<'a> = (&'a [(&'a str, &'a str)], usize, &'a [&'a str]);

/// From the lazy read of `x` in `g()`, each path that the sourced file's
/// caller begins ends at a definite step, and only its last step is definite,
/// whichever of the caller's end-of-file binding and the sourced file's own
/// top level comes last.
#[test]
fn test_only_the_last_step_of_each_path_is_definite() {
    let after = "source(\"defs.R\")\nx <- \"after\"\n";
    let rows: &[Row] = &[
        // The caller's later write ends its path.
        (&[("defs.R", DEFS), ("main.R", after)], 0, &[
            "own: defs.R:1",
            "main.R: main.R:2",
        ]),
        // The caller's end-of-file binding is the import of `defs.R`.
        (
            &[("defs.R", DEFS), ("main.R", "source(\"defs.R\")\n")],
            0,
            &["own: defs.R:1", "main.R: defs.R:1"],
        ),
        // A conditional call leaves the caller's binding possible, so its path
        // goes on to the own top level.
        (
            &[("defs.R", DEFS), ("main.R", "if (c) source(\"defs.R\")\n")],
            0,
            &["own: defs.R:1", "main.R: defs.R:1?, defs.R:1"],
        ),
        (
            &[
                ("defs.R", DEFS),
                (
                    "main.R",
                    "if (c) source(\"defs.R\")\nif (d) x <- \"after\"\n",
                ),
            ],
            0,
            &["own: defs.R:1", "main.R: defs.R:1 main.R:2?, defs.R:1"],
        ),
        // The import and the conditional write bind `x` on every path at
        // `main.R`'s end of file, so `top.R`, which sources `main.R`, is not
        // reached.
        (
            &[
                ("defs.R", DEFS),
                ("main.R", "source(\"defs.R\")\nif (k) x <- \"caller\"\n"),
                ("top.R", "source(\"main.R\")\nx <- \"top\"\n"),
            ],
            0,
            &["own: defs.R:1", "main.R: defs.R:1 main.R:2"],
        ),
        // The later loader sibling `R/b.R` ends the own path.
        (
            &[
                ("app.R", "shinyApp(ui, server)\n"),
                ("R/a.R", DEFS),
                ("R/b.R", "x <- \"sibling\"\n"),
                ("main.R", "source(\"R/a.R\")\nx <- \"after\"\n"),
            ],
            1,
            &["own: b.R:1", "main.R: main.R:2"],
        ),
    ];
    for &(scripts, reader, expected) in rows {
        let mut db = TestDb::new();
        let files = workspace_scripts(&mut db, scripts);
        let file = files[reader];
        assert_eq!(walk_paths(&db, lazy_read_walk(&db, file)), expected);
    }
}

/// The walk from the last read of `x` in `file`.
fn lazy_read_walk(db: &TestDb, file: File) -> LookupWalk<'_> {
    let offset = file.source_text(db).rfind("x\n").unwrap();
    let Some(CursorLookup::Use(lookup)) = file.cursor_lookup(db, (offset as u32).into()) else {
        panic!("No use of `x` in {}", file_name(db, file));
    };
    LookupWalk::at_use(lookup)
}

/// Each path the walk visits as `<sourcing file or own>: <steps>`, each step
/// its candidates written `<file>:<line>`, with a trailing `?` when the step
/// covers the name only possibly. The lexical scopes in front of the paths
/// must leave the name possibly unbound. Show them when they have candidates
/// or a gap.
fn walk_paths<'db>(db: &'db TestDb, walk: LookupWalk<'db>) -> Vec<String> {
    let mut paths = Paths {
        db,
        paths: Vec::new(),
    };
    walk.run(&mut paths);
    paths
        .paths
        .into_iter()
        .map(|(start, steps)| format!("{start}: {}", steps.join(", ")))
        .collect()
}

struct Paths<'db> {
    db: &'db dyn Db,
    paths: Vec<(String, Vec<String>)>,
}

impl<'db> Visit<'db> for Paths<'db> {
    type State = ();

    fn path(&mut self, sourcing: Option<SourcingPath>) {
        let start = match sourcing.map(|path| path.file) {
            Some(file) => file_name(self.db, file),
            None => String::from("own"),
        };
        self.paths.push((start, Vec::new()));
    }

    fn step(&mut self, step: Step<'db>) {
        let coverage = step.coverage;
        let segment = step.segment;
        let candidates: Vec<String> = step
            .candidates(self.db)
            .into_iter()
            .map(|definition| location(self.db, definition))
            .collect();
        if segment == Segment::Lexical {
            if candidates.is_empty() {
                assert_eq!(coverage, None);
                return;
            }
            assert_eq!(coverage, Some(Coverage::Possible));
            self.lexical().push(format!("{}?", candidates.join(" ")));
            return;
        }
        let suffix = match coverage {
            Some(Coverage::Definite) => "",
            None | Some(Coverage::Possible) => "?",
        };
        let Some((_, steps)) = self.paths.last_mut() else {
            panic!("A step outside the lexical scopes before any path");
        };
        steps.push(format!("{}{suffix}", candidates.join(" ")));
    }

    fn gap(&mut self, segment: Segment) {
        if segment == Segment::Lexical {
            self.lexical().push(String::from("environment gap"));
            return;
        }
        let Some((_, steps)) = self.paths.last_mut() else {
            panic!("A gap before any path");
        };
        steps.push(String::from("gap?"));
    }
}

impl Paths<'_> {
    fn lexical(&mut self) -> &mut Vec<String> {
        if self.paths.is_empty() {
            self.paths.push((String::from("lexical"), Vec::new()));
        }
        &mut self.paths[0].1
    }
}

fn location(db: &dyn Db, definition: Definition) -> String {
    let file = definition.file(db);
    let offset = usize::from(definition.name_range(db).unwrap().start());
    let line = file.source_text(db)[..offset].matches('\n').count() + 1;
    format!("{}:{line}", file_name(db, file))
}

fn file_name(db: &dyn Db, file: File) -> String {
    file.path(db).file_name().unwrap().to_string()
}

#[test]
fn environment_gap_precedes_the_enclosing_binding() {
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[(
        "main.R",
        "x <- 1\nwith(df, {\n if (flag) x <- 2\n x\n})",
    )]);
    assert_eq!(walk_paths(&db, lazy_read_walk(&db, files[0])), [
        "lexical: main.R:3?, environment gap",
        "own: main.R:1"
    ]);
}

/// Model a mixed step whose callable member has no definition site.
#[test]
fn a_classifier_can_keep_an_unknown_member_without_a_site() {
    let mut db = TestDb::new();
    let file = workspace_scripts(&mut db, &[("main.R", "f <- 1; f(2)")])[0];
    let Some(CursorLookup::Use(lookup)) = file.cursor_lookup(&db, 8u32.into()) else {
        panic!("No use of f");
    };
    let scalar = file.definition_at(&db, 0u32.into()).unwrap();
    let resolved = lookup.resolve_with(|step| {
        let skipped = step.definitions.pop();
        CalleeWrites {
            callable: true,
            falls_through: true,
            skipped,
        }
    });
    assert_eq!(resolved.definitions, []);
    assert_eq!(resolved.masking_write, Some(scalar));
}
