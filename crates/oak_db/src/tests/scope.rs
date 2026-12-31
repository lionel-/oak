use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_index::DefinitionId;
use oak_index::ScopeId;
use oak_index::UseId;
use oak_index_vec::Idx;

use crate::test_path::file_path;
use crate::tests::test_db::TestDb;
use crate::File;
use crate::FileRevision;
use crate::Scope;
use crate::SupplierEvidence;

fn new_file(db: &TestDb, contents: &str) -> File {
    File::new(
        db,
        file_path("a.R"),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    )
}

fn offset_of(source: &str, needle: &str) -> TextSize {
    TextSize::from(source.find(needle).unwrap() as u32)
}

#[test]
fn test_scopes_follow_index_order() {
    let db = TestDb::new();
    let source = "f <- function() x\ng <- function() y\n";
    let file = new_file(&db, source);

    let scope_ids: Vec<ScopeId> = file
        .scopes(&db)
        .iter()
        .map(|scope| scope.scope_id(&db))
        .collect();
    assert_eq!(scope_ids, vec![
        ScopeId::from(0),
        ScopeId::from(1),
        ScopeId::from(2)
    ]);

    let g = file.scope_at(&db, offset_of(source, "y"));
    assert_eq!(g.scope_id(&db), ScopeId::from(2));
    assert_eq!(file.scope(&db, ScopeId::from(2)), Some(g));
    assert_eq!(file.scope(&db, ScopeId::from(3)), None);
}

#[test]
fn test_lazy_use_reaches_enclosing_bindings() {
    let db = TestDb::new();
    let source = "x <- \"a\"\nf <- function() x\nx <- \"b\"\n";
    let file = new_file(&db, source);
    let f = file.scope_at(&db, offset_of(source, "x\nx"));

    let uses = f.use_sites(&db);
    assert_eq!(uses.len(), 1);
    let use_site = &uses[UseId::from(0)];
    assert_eq!(f.symbol_table(&db).symbol(use_site.symbol()).name(), "x");

    let local = f.use_def_map(&db).bindings_at_use(UseId::from(0));
    assert!(local.definitions().is_empty());
    assert!(local.may_be_unbound());

    let lookup = file.use_lookup(&db, f.scope_id(&db), UseId::from(0));
    assert_eq!(lookup.lexical().count(), 1);
    let bindings = lookup.top_level().unwrap();
    assert!(!bindings.may_be_unbound());
    let file_scope = file.scope(&db, ScopeId::from(0)).unwrap();

    let names: Vec<_> = bindings
        .definitions()
        .iter()
        .map(|def_id| definition_name_and_scope(&db, file_scope, *def_id))
        .collect();
    assert_eq!(names, vec![
        ("x".to_string(), ScopeId::from(0)),
        ("x".to_string(), ScopeId::from(0))
    ]);
}

#[test]
fn test_definitely_bound_use_reaches_no_enclosing_bindings() {
    let db = TestDb::new();
    let source = "x <- 1\nf <- function() {\n  x <- 2\n  x\n}\n";
    let file = new_file(&db, source);
    let f = file.scope_at(&db, offset_of(source, "x <- 2"));

    let local = f.use_def_map(&db).bindings_at_use(UseId::from(0));
    assert_eq!(local.definitions().len(), 1);
    assert!(!local.may_be_unbound());
    let lookup = file.use_lookup(&db, f.scope_id(&db), UseId::from(0));
    assert!(lookup.top_level().is_none());
}

fn definition_name_and_scope(
    db: &TestDb,
    scope: Scope<'_>,
    def_id: DefinitionId,
) -> (String, ScopeId) {
    let definition = scope
        .file(db)
        .definition(db, scope.scope_id(db), def_id)
        .unwrap();
    (
        definition.name(db).text(db).to_string(),
        definition.scope(db),
    )
}

#[test]
fn analysis_follows_nested_scopes_and_holes() {
    let db = TestDb::new();
    let source = "bquote(f(.(  # note\n  local(function(x) x)  ), quote(local(1))))";
    let file = new_file(&db, source);
    let analysis = |needle| {
        file.analysis_scope_at(&db, offset_of(source, needle))
            .map(|(scope, range)| (scope.scope_id(&db), range))
    };
    let range =
        |text: &str| TextRange::at(offset_of(source, text), TextSize::from(text.len() as u32));
    assert_eq!(file.scopes(&db).len(), 3);
    assert_eq!(
        analysis("x) "),
        Some((ScopeId::from(2), range("function(x) x")))
    );
    assert_eq!(
        analysis("local(function"),
        Some((ScopeId::from(0), range("local(function(x) x)")))
    );
    assert_eq!(analysis("# note"), None);
    assert_eq!(analysis("local(1)"), None);
}

#[test]
fn unidentified_scope_can_supply_a_name_without_a_definition() {
    let db = TestDb::new();
    let source = "x <- 1; with(df, { function() { x; stop(); missing_name } })";
    let file = new_file(&db, source);
    let offset = offset_of(source, "missing_name");
    let Some(report) = file.suppliers_at(&db, offset) else {
        panic!("missing use")
    };
    assert!(report.has_evidence());
    assert_eq!(
        report.paths[0].suppliers[0].evidence,
        SupplierEvidence::UnidentifiedEnvironment
    );
    assert!(!report.paths[0].suppliers[0].ends_path());
    let Some(stop) = file.suppliers_at(&db, offset_of(source, "stop")) else {
        panic!("missing stop")
    };
    assert_eq!(stop.supplying_package(&db), Some("base"));
    assert!(!report.uncertain_attach);
    assert!(file.name_may_be_in_scope(&db, offset));
    let definitions = file.resolve_at(&db, offset_of(source, "x;"));
    assert_eq!(definitions.len(), 1);
    assert_eq!(
        definitions[0].name_range(&db).map(|range| range.start()),
        Some(TextSize::from(0))
    );
}

#[test]
fn lexical_iterator_stops_before_a_shadowed_environment_gap() {
    let db = TestDb::new();
    let source = "with(df, local({ x <- 1; x }))";
    let file = new_file(&db, source);
    let scope = file.scope_at(&db, offset_of(source, "x }"));
    let lookup = file.use_lookup(&db, scope.scope_id(&db), UseId::from(0));
    assert_eq!(lookup.lexical().count(), 1);
}

#[test]
fn mismatched_capture_tree_has_no_holes() {
    let db = TestDb::new();
    let file = new_file(&db, "bquote(f(.(a), .(x)))");
    let other = new_file(&db, "bquote(f(.(a), y +1))");
    let scope = file.scope_at(&db, TextSize::from(0));
    let Some(argument) = other
        .syntax_tree(&db)
        .descendants()
        .filter_map(AnyRExpression::cast)
        .find(|expression| expression.syntax().text_trimmed() == "f(.(a), y +1)")
    else {
        panic!("missing argument")
    };
    assert_eq!(
        scope.captured_holes(&db, &argument).map(Iterator::count),
        Some(0)
    );
}

/// A call in captured code isn't analyzed, even when it contains a hole.
#[test]
fn analyzed_calls_are_in_source_order_without_captured_code() {
    let db = TestDb::new();
    let source = "f(g(1)); quote(h()); bquote(i(.(j()))); local(k()); function(a = l()) m()";
    let file = new_file(&db, source);
    let calls = |keep: fn(&RCall) -> bool| -> Vec<(String, usize)> {
        file.analyzed_calls(&db, keep)
            .map(|(scope, call)| {
                let head = call.function().unwrap().syntax().text_trimmed().to_string();
                (head, scope.scope_id(&db).index())
            })
            .collect()
    };
    let expected = [
        ("f", 0),
        ("g", 0),
        ("quote", 0),
        ("bquote", 0),
        ("j", 0),
        ("local", 0),
        ("k", 1),
        ("l", 2),
        ("m", 2),
    ];
    assert_eq!(
        calls(|_| true),
        expected.map(|(head, scope)| (head.to_string(), scope))
    );
    assert_eq!(calls(|call| call.syntax().text_trimmed() == "g(1)"), [(
        "g".to_string(),
        0
    )]);
}

/// Each row is the literal of a function, with the calls that splice its `...`:
/// the head, whether the splice is bound to the parameter of the function, and
/// whether the call is the whole function.
#[test]
fn dots_sites_by_binding() {
    type Site<'a> = (&'a str, bool, bool);

    let db = TestDb::new();
    let cases: &[(&str, &[Site])] = &[
        ("function(...) h(...)", &[("h", true, true)]),
        ("function(x) h(...)", &[]),
        ("function(...) { h(1); h(`...`, a = 1) }", &[(
            "h", true, false,
        )]),
        // Known gap: the index binds the parameters in order. In R, the `...`
        // in `g(...)` reads the later parameter, so `is_bound` should be true.
        ("function(x = g(...), ...) h(...)", &[
            ("g", false, false),
            ("h", true, false),
        ]),
        ("function(x = function() g(...), ...) x()", &[(
            "g", false, false,
        )]),
        // Known gap, for the same reason. In R, `g(...)` reads the `...` of the
        // inner function, so it shouldn't be a site of the outer one.
        ("function(...) function(x = g(...), ...) x", &[(
            "g", true, false,
        )]),
        ("function(..., x = g(...)) h(...)", &[
            ("g", true, false),
            ("h", true, false),
        ]),
        ("function(...) function(i) h(i, ...)", &[("h", true, false)]),
        ("function(...) function(i, ...) h(i, ...)", &[]),
        ("function(...) local(h(...))", &[("h", true, false)]),
        ("function(...) quote(h(...))", &[]),
        ("function(...) bquote(h(.(g(...))))", &[("g", true, false)]),
        // A pipe supplies the `...` or another argument.
        ("function(...) ... |> h()", &[("h", true, true)]),
        ("function(...) { ... |> h(3, a = _) }", &[("h", true, true)]),
        ("function(...) 0 |> h(...)", &[("h", true, true)]),
        ("function(x, ...) x |> h(3, a = _, ...)", &[(
            "h", true, true,
        )]),
        ("function(...) ... |> h(...)", &[("h", true, false)]),
        ("function(...) ... |> h() |> g()", &[("h", true, false)]),
        ("function(...) list(1) |> h(...)", &[("h", true, false)]),
        ("function(...) (0 |> h(...))", &[("h", true, false)]),
        ("function(...) 0 |> (h)(...)", &[("(h)", true, false)]),
        ("function(...) ... |> `[`(_, 1)", &[("`[`", true, false)]),
        ("function(...) 0 %>% h(...)", &[("h", true, false)]),
        ("function(...) ... %>% h()", &[]),
        ("function(...) function(i) ... |> h(i)", &[(
            "h", true, false,
        )]),
        ("function(...) function(...) ... |> h(x = _)", &[]),
        ("function(..., x = ... |> g()) h(...)", &[
            ("g", true, false),
            ("h", true, false),
        ]),
        // The same known gap as for `g(...)` in a default before the `...`.
        ("function(x = ... |> g(), ...) h(...)", &[
            ("g", false, false),
            ("h", true, false),
        ]),
        ("function(...) quote(... |> h())", &[]),
        ("function(...) bquote(h(.(... |> g())))", &[(
            "g", true, false,
        )]),
        ("function(...) { if (k) `...` <- 1; ... |> h() }", &[(
            "h", false, false,
        )]),
        (r"function(...) `\x2e..` |> h()", &[("h", false, true)]),
        (r"function(...) h(`\x2e..`)", &[("h", false, true)]),
        ("function(...) { if (k) `...` <- 1; h(...) }", &[(
            "h", false, false,
        )]),
        ("function(...) { for (... in x) h(...) }", &[]),
    ];
    for (function, expected) in cases {
        let source = format!("before <- function(...) f(...); {function}");
        let file = new_file(&db, &source);
        let start = offset_of(&source, function);
        let (scope, _) = file.scopes(&db)[0]
            .child_scopes(&db)
            .into_iter()
            .map(|scope| (scope, scope.range(&db)))
            .find(|(_, range)| range.start() == start)
            .unwrap();
        let owner = file.function(&db, scope.scope_id(&db)).unwrap();
        let sites: Vec<(String, bool, bool)> = owner
            .dots_sites(&db)
            .into_iter()
            .map(|site| {
                let head = site.call.function().unwrap();
                let head = head.syntax().text_trimmed().to_string();
                (head, site.is_bound, site.is_whole_function)
            })
            .collect();
        let expected: Vec<(String, bool, bool)> = expected
            .iter()
            .map(|(head, bound, whole)| (head.to_string(), *bound, *whole))
            .collect();
        assert_eq!((function, sites), (function, expected));
    }
}

/// Each row gives the start of the function that supplies `...` to `h()`,
/// or `None` when Oak can't identify one.
#[test]
fn dots_owner_follows_the_binding() {
    let db = TestDb::new();
    let cases = [
        ("function(a, ...) h(1, ...)", Some("function(a")),
        ("function(..., a) h(...)", Some("function(..., a")),
        ("function(a, ...) h(..., ...)", Some("function(a")),
        ("function(a, ...) ... |> h()", Some("function(a")),
        ("function(a, ...) function(i) h(i, ...)", Some("function(a")),
        (
            "function(a, ...) function(i, ...) h(i, ...)",
            Some("function(i"),
        ),
        ("function(a, ...) local(h(...))", Some("function(a")),
        ("function(a, ..., x = h(...)) x", Some("function(a")),
        ("function(a, ...) h(1)", None),
        ("function(a) h(...)", None),
        ("h(...)", None),
        // The `...` may be another binding.
        ("function(a, ...) { if (k) `...` <- 1; h(...) }", None),
        ("function(a, ...) { `...` <- 1; h(...) }", None),
        ("function(a, ...) { for (... in x) h(...) }", None),
        // The index binds the parameters in order. R reads the `...` that comes
        // after the default.
        ("function(a, x = h(...), ...) x", None),
        ("function(a, ...) function(x = h(...), ...) x", None),
        (
            "function(a, ...) function(x = function(i) h(i, ...), ...) x",
            None,
        ),
        (
            "function(x = function(a, ...) h(...), ...) x",
            Some("function(a"),
        ),
        // The escaped parameter is a nearer `...`.
        (r"function(a, ...) function(`\x2e..`) h(...)", None),
        (
            r"function(a, ...) function(`\x2e..`) function(i) h(i, ...)",
            None,
        ),
        // An escaped name in the owner or an enclosing function doesn't
        // rule out the owner's explicit `...`.
        (
            r"function(a, ...) function(`\x2e..`) function(i, ...) h(i, ...)",
            Some("function(i"),
        ),
        (
            r"function(`\x2e..`) function(a, ...) function(i) h(i, ...)",
            Some("function(a"),
        ),
        (r"function(`a\x62`, ...) h(...)", Some("function(")),
    ];
    for (source, owner) in cases {
        let file = new_file(&db, source);
        let is_h = |call: &RCall| call.function().unwrap().syntax().text_trimmed() == "h";
        let (_, call) = file.analyzed_calls(&db, is_h).next().unwrap();
        let start = file.dots_owner(&db, &call).map(|function| {
            let literal = function.literal(&db).unwrap();
            literal.syntax().text_trimmed_range().start()
        });
        assert_eq!(
            (source, start),
            (source, owner.map(|owner| offset_of(source, owner)))
        );
    }
}

/// `e()` runs in the function's frame but has a separate scope for lookup.
/// In `bquote(i(.(j())))`, Oak analyzes `j()` inside the hole but not the
/// enclosing call to `i()`.
#[test]
fn frame_calls_leave_out_other_frames() {
    let db = TestDb::new();
    let function = "function(a = b()) { c(d()); on.exit(e()); evalq(f()); local(g()); quote(h()); bquote(i(.(j()))); function(x = k()) l() }";
    let source = format!("before(); before <- {function}; after()");
    let file = new_file(&db, &source);
    let start = offset_of(&source, "function(a");
    let (scope, _) = file.scopes(&db)[0]
        .child_scopes(&db)
        .into_iter()
        .map(|scope| (scope, scope.range(&db)))
        .find(|(_, range)| range.start() == start)
        .unwrap();
    let owner = file.function(&db, scope.scope_id(&db)).unwrap();

    let calls: Vec<(String, bool)> = owner
        .frame_calls(&db)
        .map(|(at, call)| {
            let head = call.function().unwrap().syntax().text_trimmed().to_string();
            (head, at == scope)
        })
        .collect();
    let expected = [
        ("b", true),
        ("c", true),
        ("d", true),
        ("on.exit", true),
        ("e", false),
        ("evalq", true),
        ("f", true),
        ("local", true),
        ("quote", true),
        ("bquote", true),
        ("j", true),
    ];
    assert_eq!(calls, expected.map(|(head, at)| (head.to_string(), at)));
}
