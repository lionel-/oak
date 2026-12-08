//! Checks that inferred types contain values known by the scan.
//!
//! Single-file fixtures are extracted from string literals in
//! `oak_semantic`'s `test_value_*` flow-value tests, so new literal fixtures
//! are included without being copied here. Format strings are skipped.
//! Fixtures spanning several files are written here.

use biome_rowan::TextRange;
use oak_db::File;
use oak_db::OakDatabase;
use oak_semantic::value::Value;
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

use crate::support::upsert;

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
