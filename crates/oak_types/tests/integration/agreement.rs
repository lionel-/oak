//! Checks that inferred types contain values known by the scan.
//!
//! Single-file fixtures are extracted from string literals in
//! `oak_semantic`'s `test_value_*` flow-value tests, so new literal fixtures
//! are included without being copied here. Format strings are skipped.
//! Fixtures spanning several files are written here.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::File;
use oak_db::Name;
use oak_db::OakDatabase;
use oak_semantic::value::Value;
use oak_types::Resolver;
use oak_types::SemanticModel;
use oak_types::Type;
use syn::punctuated::Punctuated;
use syn::visit;
use syn::visit::Visit;
use syn::Expr;
use syn::ItemFn;
use syn::LitStr;
use syn::Macro;
use syn::Token;

use crate::support::install_package;
use crate::support::upsert;
use crate::support::workspace_package;
use crate::support::workspace_scripts;

const FLOW_VALUE_TESTS: &str =
    include_str!("../../../oak_semantic/tests/integration/contrib/base.rs");

const FLOW_VALUE_TEST_PREFIX: &str = "test_value_";

#[test]
fn test_scan_values_are_members_of_types() {
    let fixtures = flow_value_fixtures(FLOW_VALUE_TESTS);
    // Renamed or reformatted tests must not silently empty the fixture set.
    assert!(fixtures.len() >= 150, "{} fixtures", fixtures.len());

    let mut agreement = Agreement::default();
    for fixture in &fixtures {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &fixture.source);
        agreement.check_file(&db, file, &fixture.name);
    }

    eprintln!(
        "{} fixtures, {} recorded reads, {} checked against a type without `Unknown`, {} typed as a union with an `Unknown` member",
        fixtures.len(),
        agreement.reads,
        agreement.checked,
        agreement.gradual
    );
    assert!(
        agreement.failures.is_empty(),
        "{}",
        render_failures(&agreement.failures)
    );
    // `Unknown` contains every value, so it cannot establish useful agreement.
    assert!(
        agreement.checked >= 50,
        "{} reads checked",
        agreement.checked
    );
}

/// Files are indexed in order, and the reads checked are those of the last
/// file, whose values the scan takes from the exports of the files it
/// sources.
#[test]
fn test_scan_values_from_sourced_files_are_members_of_types() {
    let cases: [&[(&str, &str)]; 3] = [
        &[
            ("defs.R", "p <- \"a.R\"\n"),
            ("main.R", "source(\"defs.R\")\nsource(p)\n"),
        ],
        &[
            ("defs.R", "p <- \"a.R\"\n"),
            ("main.R", "source(\"defs.R\")\nq <- c(p)\nsource(q)\n"),
        ],
        &[
            ("defs.R", "p <- \"a.R\"\n"),
            ("middle.R", "source(\"defs.R\")\nq <- p\n"),
            ("main.R", "source(\"middle.R\")\nsource(q)\n"),
        ],
    ];

    let mut agreement = Agreement::default();
    for (index, files) in cases.iter().enumerate() {
        let mut db = OakDatabase::new();
        let mut last = None;
        for (name, contents) in files.iter() {
            last = Some(upsert(&mut db, name, contents));
        }
        let Some(file) = last else {
            panic!("a case has at least one file");
        };
        agreement.check_file(&db, file, &format!("sourced#{}", index + 1));
    }

    assert!(
        agreement.failures.is_empty(),
        "{}",
        render_failures(&agreement.failures)
    );
    // Every read here has a known type, so none may agree only as `Unknown`.
    assert_eq!((agreement.reads, agreement.checked), (4, 4));
}

/// Typed lookup must identify the same function literal the scan enters
/// at each `g()`, even when the scan visits one call site repeatedly.
#[test]
fn test_repeated_inner_calls_infer_the_entered_literal() {
    let programs = [
        "g <- function() source('a.R')\nf <- function() { g(); g() }\nf()\n",
        "g <- function() 'a.R'\nh <- function(x, y) x\nsource(h(g(), g()))\n",
        "g <- function() source('a.R')\nk <- function() g()\nf <- function() { k(); k() }\nf()\n",
        "g <- function() 'a.R'\nf <- function() { source(g()); source(g()) }\nf()\nf()\n",
    ];
    for program in programs {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", program);
        let model = SemanticModel::new(&db, file);
        let Some(literal) = program.find("function") else {
            panic!("Missing literal in {program}");
        };
        let Some(Type::Function(function)) = model.type_at(TextSize::from(literal as u32)) else {
            panic!("Missing function type in {program}");
        };
        let heads: Vec<_> = program.match_indices("g()").map(|(at, _)| at).collect();
        assert!(!heads.is_empty());
        for head in heads {
            assert_eq!(
                model.type_at(TextSize::from(head as u32)),
                Some(Type::Function(function)),
                "{program}"
            );
        }
    }
}

/// The scan knows that `value()` and the argument in `h(1)` both give
/// `p` the value `1`. The recorded skip lets typed lookup reach the outer
/// `p()` even when another call to `h()` passes a function.
#[test]
fn test_a_head_that_skips_a_scalar_includes_the_entered_literal() {
    let programs = [
        "p <- function() source('a.R')\nvalue <- function() 1\nlocal({\n    p <- value()\n    p()\n})\n",
        "p <- function() source('a.R')\nh <- function(p) p()\nh(1)\n",
        "p <- function() source('a.R')\nh <- function(p) p()\nh(1)\nh(function() 0)\n",
        "p <- function() source('a.R')\nh <- function(p) p()\nh(function() 0)\nh(1)\n",
    ];
    for program in programs {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", program);
        let model = SemanticModel::new(&db, file);
        let Some(literal) = program.find("function") else {
            panic!("Missing literal in {program}");
        };
        let Some(Type::Function(function)) = model.type_at(TextSize::from(literal as u32)) else {
            panic!("Missing function type in {program}");
        };
        let Some(head) = program.rfind("p()") else {
            panic!("Missing call in {program}");
        };
        let members = match model.type_at(TextSize::from(head as u32)) {
            Some(Type::Union(union)) => union.elements(&db).to_vec(),
            Some(ty) => vec![ty],
            None => vec![],
        };
        assert_eq!(
            (program, members.contains(&Type::Function(function))),
            (program, true)
        );
    }
}

struct SkipRow {
    program: &'static str,
    /// The last occurrence of this needle starts the head.
    head: &'static str,
    /// All definitions that go-to-definition finds, in source order.
    /// Each needle first occurs at the definition's one-character name.
    reached: &'static [&'static str],
    /// The first occurrence of each needle starts a function literal whose
    /// type is a member of the head's type.
    included: &'static [&'static str],
    /// As `included`, for literals whose type isn't a member.
    excluded: &'static [&'static str],
}

/// An observed skip lets typed lookup continue past the recorded scope
/// and all intervening scopes. Normal lookup rules apply farther out.
///
/// - With scalars in both nested blocks, `p()` reaches the file's `p`.
/// - A function in an enclosing block ends the lookup there.
/// - A later assignment in that block can't supply the earlier call.
/// - Skipping a scalar doesn't reveal the function it overwrote.
/// - `(p)()` reads a value and skips nothing.
/// - The skip at the first `p()` doesn't apply to the second, where
///   `p <- other()` has type `Unknown` and ends lookup.
/// - The inner block may share the frame where `p <- value()` runs.
/// - `h(0)` skips the parameters of `g()` and `h()`, but the later
///   `h(function() 2)` skips only that of `g()`. The farther skip counts.
/// - In `local(function(p) p())`, the block and function share a range.
///   The scan doesn't enter the function at `f(1)`, so it records no skip.
#[test]
fn test_a_head_passes_only_the_frames_the_scan_skipped() {
    let rows = [
        SkipRow {
            program: "p <- function() source('a.R')\none <- function() 1\ntwo <- function() 2\nlocal({\n  p <- one()\n  local({\n    p <- two()\n    p()\n  })\n})\n",
            head: "p()",
            reached: &["p <- function", "p <- one", "p <- two"],
            included: &["function() source"],
            excluded: &[],
        },
        SkipRow {
            program: "p <- function() source('a.R')\nvalue <- function() 1\nlocal({\n  p <- function() 'b.R'\n  local({\n    p <- value()\n    p()\n  })\n})\n",
            head: "p()",
            reached: &["p <- function() 'b.R'", "p <- value"],
            included: &["function() 'b.R'"],
            excluded: &["function() source"],
        },
        SkipRow {
            program: "p <- function() source('a.R')\nvalue <- function() 1\nlocal({\n  local({\n    p <- value()\n    p()\n  })\n  p <- function() 'b.R'\n})\n",
            head: "p()",
            reached: &["p <- function() source", "p <- value"],
            included: &["function() source"],
            excluded: &["function() 'b.R'"],
        },
        SkipRow {
            program: "p <- function() source('a.R')\nvalue <- function() 1\nlocal({\n  p <- function() 'b.R'\n  p <- value()\n  p()\n})\n",
            head: "p()",
            reached: &["p <- function() source", "p <- value"],
            included: &["function() source"],
            excluded: &["function() 'b.R'"],
        },
        SkipRow {
            program: "p <- function() source('a.R')\nvalue <- function() 1\nlocal({\n  p <- value()\n  (p)()\n})\n",
            head: "p)",
            reached: &["p <- value"],
            included: &[],
            excluded: &["function() source"],
        },
        SkipRow {
            program: "p <- function() source('a.R')\nvalue <- function() 1\nlocal({\n  p <- value()\n  p()\n})\nlocal({\n  p <- other()\n  p()\n})\n",
            head: "p()",
            reached: &["p <- other"],
            included: &[],
            excluded: &["function() source"],
        },
        SkipRow {
            program: "p <- function() source('a.R')\nvalue <- function() 1\nlocal({\n  p <- value()\n  if (k) local <- identity\n  local({\n    p()\n  })\n})\n",
            head: "p()",
            reached: &["p <- function", "p <- value"],
            included: &["function() source"],
            excluded: &[],
        },
        SkipRow {
            program: "p <- function() source('a.R')\nh <- function(p) {\n  g <- function(p) p()\n  g(0)\n}\nh(0)\nh(function() 2)\n",
            head: "p()",
            reached: &["p <- function", "p) {", "p) p()"],
            included: &["function() source"],
            excluded: &[],
        },
        SkipRow {
            program: "p <- function() source('a.R')\nf <- local(function(p) p())\nf(1)\n",
            head: "p()",
            reached: &["p) p()"],
            included: &[],
            excluded: &["function() source"],
        },
    ];
    for row in rows {
        let SkipRow {
            program,
            head,
            reached,
            included,
            excluded,
        } = row;
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", program);
        let Some(head) = program.rfind(head) else {
            panic!("Missing head in {program}");
        };
        let head = TextSize::from(head as u32);
        let expected: Vec<_> = reached
            .iter()
            .map(|needle| name_at(program, needle))
            .collect();
        assert_eq!((program, goto_sites(&db, file, head)), (program, expected));

        let model = SemanticModel::new(&db, file);
        let members = members_at(&db, &model, head);
        for (needles, contained) in [(included, true), (excluded, false)] {
            for needle in needles {
                let literal = literal_type(&model, program, needle);
                assert_eq!(
                    (program, *needle, members.contains(&literal)),
                    (program, *needle, contained)
                );
            }
        }
    }
}

/// Both calls reach `base::c()`. Its declaration supplies a type but no
/// definition site, so go-to-definition at `c(2)` finds only `c <- value()`.
#[test]
fn test_a_file_scope_skip_reaches_a_base_function() {
    let program = "c(1)\nvalue <- function() 1\nc <- value()\nc(2)\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", program);
    let model = SemanticModel::new(&db, file);
    let Some(base) = model.type_at(TextSize::from(0)) else {
        panic!("Missing type of `c(1)`");
    };
    assert!(matches!(base, Type::Function(_)));
    let Some(head) = program.rfind("c(2)") else {
        panic!("Missing head");
    };
    let head = TextSize::from(head as u32);
    assert!(members_at(&db, &model, head).contains(&base));
    assert_eq!(goto_sites(&db, file, head), vec![name_at(
        program,
        "c <- value"
    )]);
}

/// Untyped readers count `c <- value()` as a binding even when lookup
/// continues to `base::c()`, so they can't attribute `c` to base alone.
#[test]
fn test_untyped_readers_stay_on_the_skipped_write() {
    let program = "value <- function() 1\nc <- value()\nc(2)\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", program);
    let Some(head) = program.rfind("c(2)") else {
        panic!("Missing head");
    };
    let head = TextSize::from(head as u32);
    assert_eq!(file.untyped_supplying_package_at(&db, head), None);
    assert!(file.name_may_be_in_scope(&db, head));
}

/// The files of a package share one frame. The skipped write in `b.R`
/// replaced the function of `a.R`, so passing the frame doesn't reach it.
#[test]
fn test_a_file_scope_skip_hides_the_same_name_in_a_sibling_file() {
    let program = "value <- function() 1\np <- value()\np()\n";
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "pkg", &[
        ("a.R", "p <- function() 'a.R'\n"),
        ("b.R", program),
    ]);
    let Some(head) = program.rfind("p()") else {
        panic!("Missing head");
    };
    let definitions = Resolver::new(&db)
        .resolve_at(files[1], TextSize::from(head as u32))
        .into_definitions();
    let sites: Vec<_> = definitions
        .iter()
        .map(|definition| (definition.file(&db), definition.name_range(&db)))
        .collect();
    assert_eq!(sites, vec![(
        files[1],
        Some(name_at(program, "p <- value"))
    )]);
}

/// `leaf.R` runs with the packages `main.R` attached. The skip at the file
/// scope of `leaf.R` must keep that search path reachable.
#[test]
fn test_a_file_scope_skip_reaches_a_package_attached_by_the_sourcing_file() {
    let leaf = "value <- function() 1\np <- value()\np()\n";
    let mut db = OakDatabase::new();
    let library = install_package(&mut db, "pkg", Some(&["p"]), &[(
        "p.R",
        "p <- function() 'pkg'\n",
    )])[0];
    let files = workspace_scripts(&mut db, &[
        ("leaf.R", leaf),
        ("main.R", "library(pkg)\nsource('leaf.R')\n"),
    ]);
    let Some(head) = leaf.rfind("p()") else {
        panic!("Missing head");
    };
    let definitions = Resolver::new(&db)
        .resolve_at(files[0], TextSize::from(head as u32))
        .into_definitions();
    let sites: Vec<_> = definitions
        .iter()
        .map(|definition| (definition.file(&db), definition.name_range(&db)))
        .collect();
    assert_eq!(sites, vec![
        (files[0], Some(name_at(leaf, "p <- value"))),
        (library, Some(name_at("p <- function() 'pkg'\n", "p"))),
    ]);
}

/// Both calls to `p()` see the same writes, but `h(1)` returns before
/// the second call. Only the first has a recorded skip, so bulk lookup
/// can't reuse either call's result for the other.
#[test]
fn test_heads_with_the_same_writes_and_different_skips_keep_their_answers() {
    let program =
        "p <- function() source('a.R')\nh <- function(p) {\n  p()\n  return(0)\n  p()\n}\nh(1)\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", program);
    let heads: Vec<TextSize> = program
        .match_indices("p()")
        .map(|(at, _)| TextSize::from(at as u32))
        .collect();
    assert_eq!(heads.len(), 2);
    for &head in &heads {
        let scope = file.scope_at(&db, head);
        let Some(use_id) = scope
            .use_sites(&db)
            .iter()
            .find(|(_, site)| site.range().start() == head)
            .map(|(use_id, _)| use_id)
        else {
            panic!("Missing use at {head:?}");
        };
        oak_types::assert_lookup_paths(&db, scope, use_id);
    }
    assert_eq!(goto_sites(&db, file, heads[0]), vec![
        name_at(program, "p <- function"),
        name_at(program, "p) {"),
    ]);
    assert_eq!(goto_sites(&db, file, heads[1]), vec![name_at(
        program, "p) {"
    )]);

    let resolver = Resolver::new(&db);
    let name = Name::new(&db, "p");
    let fresh: Vec<_> = heads
        .iter()
        .map(|&head| resolver.resolve_at(file, head).linked().definitions.clone())
        .collect();
    for &cursor in &heads {
        let cursor = resolver.resolve_at(file, cursor);
        let uses = resolver.resolve_uses_of(file, name, Some(&cursor));
        for (head, fresh) in heads.iter().zip(&fresh) {
            let Some(bulk) = uses.iter().find(|resolved| resolved.range.start() == *head) else {
                panic!("Missing bulk answer at {head:?}");
            };
            assert_eq!(&bulk.resolution.definitions, fresh);
        }
    }

    // The heads differ in their observed skips, so inference must use
    // distinct keys for `callee_type()`.
    let model = SemanticModel::new(&db, file);
    let outer = literal_type(&model, program, "function() source");
    assert!(members_at(&db, &model, heads[0]).contains(&outer));
    assert!(!members_at(&db, &model, heads[1]).contains(&outer));
}

/// Definition name ranges in source order.
fn goto_sites(db: &OakDatabase, file: File, offset: TextSize) -> Vec<TextRange> {
    let mut sites: Vec<_> = Resolver::new(db)
        .resolve_at(file, offset)
        .into_definitions()
        .iter()
        .filter_map(|definition| definition.name_range(db))
        .collect();
    sites.sort_by_key(|range| range.start());
    sites
}

/// The one-character name starting at the first occurrence of `needle`.
fn name_at(program: &str, needle: &str) -> TextRange {
    let Some(start) = program.find(needle) else {
        panic!("Missing {needle} in {program}");
    };
    let start = TextSize::from(start as u32);
    TextRange::at(start, TextSize::from(1))
}

/// The members of the type at `offset`, or none if there is no type.
fn members_at<'db>(
    db: &'db OakDatabase,
    model: &SemanticModel<'db>,
    offset: TextSize,
) -> Vec<Type<'db>> {
    match model.type_at(offset) {
        Some(Type::Union(union)) => union.elements(db).to_vec(),
        Some(ty) => vec![ty],
        None => vec![],
    }
}

/// The type of the function literal at the first occurrence of `needle`.
fn literal_type<'db>(model: &SemanticModel<'db>, program: &str, needle: &str) -> Type<'db> {
    let Some(start) = program.find(needle) else {
        panic!("Missing {needle} in {program}");
    };
    match model.type_at(TextSize::from(start as u32)) {
        Some(ty @ Type::Function(_)) => ty,
        _ => panic!("No function type at {needle} in {program}"),
    }
}

/// Running counts and failures over the reads the scan recorded.
#[derive(Default)]
struct Agreement {
    reads: usize,
    checked: usize,
    gradual: usize,
    failures: Vec<Failure>,
}

impl Agreement {
    /// Checks every read the scan recorded in `file` against the type there.
    /// Reads typed as `Unknown` or a union with an `Unknown` member agree
    /// automatically and do not increment `checked`. The latter increment
    /// `gradual`. Their known members need not contain the scanned value,
    /// which may come from the unknown alternative.
    fn check_file(&mut self, db: &OakDatabase, file: File, fixture: &str) {
        let model = SemanticModel::new(db, file);
        for (range, value) in file.static_reads(db) {
            self.reads += 1;
            let ty = model.type_at(range.start());
            match ty {
                Some(Type::Unknown) => {},
                Some(Type::Union(union)) if union.elements(db).contains(&Type::Unknown) => {
                    self.gradual += 1;
                },
                Some(ty) if ty.contains_value(db, &value) => self.checked += 1,
                _ => self.failures.push(Failure {
                    fixture: fixture.to_string(),
                    source: file.source_text(db).to_string(),
                    range,
                    value,
                    ty: ty.map(|ty| ty.display(db).to_string()),
                }),
            }
        }
    }
}

struct Failure {
    fixture: String,
    source: String,
    range: TextRange,
    value: Value,
    ty: Option<String>,
}

fn render_failures(failures: &[Failure]) -> String {
    failures
        .iter()
        .map(|failure| {
            let text = &failure.source[failure.range];
            format!(
                "{}: `{text}` at {:?} holds {:?} in the scan, but its type is {}\n{}",
                failure.fixture,
                failure.range,
                failure.value,
                failure.ty.as_deref().unwrap_or("absent"),
                failure.source,
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct Fixture {
    /// The test function and the source's position in it, as
    /// `test_value_identifier_copies_value#1`.
    name: String,
    source: String,
}

/// Treats newline-containing string literals in flow-value tests as R
/// fixtures.
fn flow_value_fixtures(tests: &str) -> Vec<Fixture> {
    let file = match syn::parse_file(tests) {
        Ok(file) => file,
        Err(err) => panic!("Can't parse the flow-value tests: {err}"),
    };
    let mut collector = FixtureCollector::default();
    collector.visit_file(&file);
    collector.fixtures
}

#[derive(Default)]
struct FixtureCollector {
    fixtures: Vec<Fixture>,
    /// The enclosing `test_value_*` function and its fixture count so far.
    test: Option<(String, usize)>,
}

impl<'ast> Visit<'ast> for FixtureCollector {
    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        let name = item.sig.ident.to_string();
        if !name.starts_with(FLOW_VALUE_TEST_PREFIX) {
            return;
        }
        self.test = Some((name, 0));
        visit::visit_item_fn(self, item);
        self.test = None;
    }

    fn visit_lit_str(&mut self, literal: &'ast LitStr) {
        let Some((name, count)) = &mut self.test else {
            return;
        };
        let source = literal.value();
        if !source.contains('\n') {
            return;
        }
        *count += 1;
        self.fixtures.push(Fixture {
            name: format!("{name}#{count}"),
            source,
        });
    }

    /// `syn` keeps macro arguments as tokens, so they are parsed here as
    /// comma-separated expressions to reach literals inside `assert_eq!()`
    /// and the like. A macro whose arguments aren't expressions contributes
    /// no fixtures.
    ///
    /// The format string of `format!()` is skipped because extraction does
    /// not execute the loops that supply its arguments.
    fn visit_macro(&mut self, mac: &'ast Macro) {
        let Ok(arguments) = mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
        else {
            return;
        };
        let skipped = usize::from(mac.path.is_ident("format"));
        for argument in arguments.iter().skip(skipped) {
            self.visit_expr(argument);
        }
    }
}
