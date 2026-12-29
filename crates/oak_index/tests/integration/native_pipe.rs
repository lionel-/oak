//! R parses `x |> f(y)` as `f(x, y)`, so the index records the same facts for
//! both spellings, in the same order.

use std::thread;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_index::semantic_index::AttachRegion;
use oak_index::semantic_index::DefinitionKind;
use oak_index::semantic_index::ScopeId;
use oak_index::semantic_index::SemanticCallKind;
use oak_index::semantic_index::SemanticIndex;

use crate::common::build_with;
use crate::resolvers::TestImportsResolver;

/// Compare scopes in index order, definitions and uses within each scope,
/// and source and attach calls in recorded order. Omit source positions
/// because the two spellings put the same expressions in different places.
#[derive(Debug, PartialEq)]
struct Facts {
    scopes: Vec<String>,
    definitions: Vec<String>,
    uses: Vec<String>,
    calls: Vec<String>,
}

fn build(code: &str) -> SemanticIndex {
    let resolver = ["a.R", "b.R"]
        .into_iter()
        .fold(TestImportsResolver::with_base(), |resolver, path| {
            resolver.with_source(path, &[])
        });
    build_with(code, resolver)
}

fn facts(index: &SemanticIndex) -> Facts {
    let mut scopes = Vec::new();
    let mut definitions = Vec::new();
    let mut uses = Vec::new();
    for scope in index.scope_ids() {
        let symbols = index.symbols(scope);
        scopes.push(format!("{:?}", index.scope(scope).kind()));
        for (id, definition) in index.definitions(scope).iter() {
            let name = symbols.symbol(definition.symbol()).name();
            let kind = definition_kind(index, definition.kind());
            definitions.push(format!("{scope:?} {id:?} {name} {kind}"));
        }
        for (id, site) in index.uses(scope).iter() {
            let name = symbols.symbol(site.symbol()).name();
            let kind = site.kind();
            let reaching: Vec<_> = index.reaching_definitions(scope, id).collect();
            let bound = index.use_is_bound(scope, id);
            uses.push(format!("{scope:?} {name} {kind:?} {reaching:?} {bound}"));
        }
    }
    let calls = index
        .semantic_calls()
        .iter()
        .map(|call| match call.kind() {
            SemanticCallKind::Source { path, .. } => format!("source {path}"),
            SemanticCallKind::Attach { package, region } => {
                let certain = *region != AttachRegion::Unknown;
                format!("attach {package} {certain}")
            },
        })
        .collect();
    Facts {
        scopes,
        definitions,
        uses,
        calls,
    }
}

/// The kind of a definition, with the use at the root of a replacement.
fn definition_kind(index: &SemanticIndex, kind: &DefinitionKind) -> String {
    let kind = match kind {
        DefinitionKind::Assignment(_) => "assignment",
        DefinitionKind::SuperAssignment(_) => "super-assignment",
        DefinitionKind::Replacement { root_use, .. } => {
            let site = &index.uses(root_use.scope)[root_use.use_id];
            let symbols = index.symbols(root_use.scope);
            let name = symbols.symbol(site.symbol()).name();
            return format!("replacement of {name} at {root_use:?}");
        },
        DefinitionKind::Parameter(_) => "parameter",
        DefinitionKind::ForVariable(_) => "loop variable",
        DefinitionKind::Import { .. } => "import",
        DefinitionKind::Assign { .. } => "assign",
    };
    kind.to_string()
}

fn sourced(index: &SemanticIndex) -> Vec<&str> {
    index
        .semantic_calls()
        .iter()
        .filter_map(|call| match call.kind() {
            SemanticCallKind::Source { path, .. } => Some(path.as_str()),
            SemanticCallKind::Attach { .. } => None,
        })
        .collect()
}

/// Each row is a setup, a pipe, the call R parses it as, and the files sourced
/// by them and by the `source(p)` that follows. A write in the argument of a
/// function without a declaration, or by `assign()`, leaves `p` without a
/// static value.
type Row = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
);

fn check(rows: &[Row]) {
    let contexts: [fn(&str) -> String; 3] = [
        |body| format!("p <- 'a.R'; {body}; source(p)"),
        |body| format!("outer <- function() {{ p <- 'a.R'; {body}; source(p) }}"),
        |body| format!("p <- 'a.R'; local({{ {body}; source(p) }})"),
    ];
    let mut failures = String::new();
    for (setup, piped, ordinary, expected) in rows {
        for context in contexts {
            let [piped, ordinary] = [piped, ordinary].map(|call| {
                let separator = if setup.is_empty() { "" } else { "; " };
                context(&format!("{setup}{separator}{call}"))
            });
            let [left, right] = [&piped, &ordinary].map(|code| build(code));
            if facts(&left) != facts(&right) {
                failures.push_str(&format!(
                    "{piped}\n{:#?}\n{ordinary}\n{:#?}\n",
                    facts(&left),
                    facts(&right)
                ));
            }
            if sourced(&left) != *expected {
                failures.push_str(&format!("{piped}\nsources {:?}\n", sourced(&left)));
            }
        }
    }
    assert!(failures.is_empty(), "{failures}");
}

#[test]
fn test_captured_and_evaluated_inputs() {
    check(&[
        ("", "(p <- 'b.R') |> quote()", "quote((p <- 'b.R'))", &[
            "a.R",
        ]),
        (
            "",
            "(p <- 'b.R') |> identity()",
            "identity((p <- 'b.R'))",
            &[],
        ),
        (
            "",
            "identity((p <- 'b.R') |> quote())",
            "identity(quote((p <- 'b.R')))",
            &["a.R"],
        ),
        ("", "{ p <- 'b.R' } |> local()", "local({ p <- 'b.R' })", &[
            "a.R",
        ]),
        (
            "",
            "quote(p <- 'b.R') |> eval()",
            "eval(quote(p <- 'b.R'))",
            &["b.R"],
        ),
        // Known gap, for both spellings: the outer `eval()` runs the
        // assignment, so R sources `b.R`.
        (
            "",
            "quote(quote(p <- 'b.R')) |> eval() |> eval()",
            "eval(eval(quote(quote(p <- 'b.R'))))",
            &["a.R"],
        ),
        (
            "",
            "eval(quote(p <- 'b.R') |> quote())",
            "eval(quote(quote(p <- 'b.R')))",
            &["a.R"],
        ),
        ("", "d |> with(p <- 'b.R')", "with(d, p <- 'b.R')", &[]),
        ("", "(p <- 'b.R') |> with(1)", "with((p <- 'b.R'), 1)", &[]),
        // Holes evaluate, in the order of the call they are in. The rest of
        // the template doesn't.
        (
            "",
            "bquote(.(mark(1)) |> list(.(mark(2)), b = _))",
            "bquote(list(.(mark(2)), b = .(mark(1))))",
            &["a.R"],
        ),
        (
            "",
            "bquote(.({ p }) |> list(.({ p <- 'b.R' }), b = _))",
            "bquote(list(.({ p <- 'b.R' }), b = .({ p })))",
            &["b.R"],
        ),
        // The whole input is the hole of the outer dot.
        (
            "",
            "bquote(.(p <- 'b.R') |> .())",
            "bquote(.(.(p <- 'b.R')))",
            &[],
        ),
        ("", ".(p <- 'b.R') |> bquote()", "bquote(.(p <- 'b.R'))", &[
            "b.R",
        ]),
        ("", "(p <- 'b.R') |> bquote()", "bquote((p <- 'b.R'))", &[
            "a.R",
        ]),
    ]);
}

#[test]
fn test_effects_read_the_input() {
    check(&[
        ("", "'p' |> assign('b.R')", "assign('p', 'b.R')", &[]),
        (
            "",
            "'b.R' |> assign('p', value = _)",
            "assign('p', value = 'b.R')",
            &[],
        ),
        (
            "",
            "for (i in xs) 'p' |> assign('b.R')",
            "for (i in xs) assign('p', 'b.R')",
            &[],
        ),
        ("", "'b.R' |> source()", "source('b.R')", &["b.R", "a.R"]),
        (
            "",
            "'b.R' |> source(local = TRUE)",
            "source('b.R', local = TRUE)",
            &["b.R", "a.R"],
        ),
        (
            "",
            "TRUE |> source('b.R', local = _)",
            "source('b.R', local = TRUE)",
            &["b.R", "a.R"],
        ),
        ("", "p |> source()", "source(p)", &["a.R", "a.R"]),
        ("", "'b.R' |> c() |> source()", "source(c('b.R'))", &[
            "b.R", "a.R",
        ]),
        ("", "p <- 'b.R' |> c()", "p <- c('b.R')", &["b.R"]),
        ("", "'grid' |> library()", "library('grid')", &["a.R"]),
        (
            "",
            "'grid' |> library(character.only = TRUE)",
            "library('grid', character.only = TRUE)",
            &["a.R"],
        ),
        ("", "grid |> library()", "library(grid)", &["a.R"]),
    ]);
}

#[test]
fn test_function_lookups_place_the_input() {
    check(&[
        (
            "",
            "'source' |> do.call(list('b.R'))",
            "do.call('source', list('b.R'))",
            &["a.R"],
        ),
        ("", "xs |> lapply('f')", "lapply(xs, 'f')", &["a.R"]),
        (
            "",
            "'f' |> lapply(xs, FUN = _)",
            "lapply(xs, FUN = 'f')",
            &["a.R"],
        ),
        ("", "f |> lapply(xs, FUN = _)", "lapply(xs, FUN = f)", &[
            "a.R",
        ]),
        ("", "xs |> lapply(attr, 'f')", "lapply(xs, attr, 'f')", &[
            "a.R",
        ]),
        (
            "",
            "xs |> lapply(function(x) p <<- x)",
            "lapply(xs, function(x) p <<- x)",
            &[],
        ),
    ]);
}

/// The input goes first, or where `_` stands, and the arguments are visited in
/// that order.
#[test]
fn test_order_follows_the_supplied_arguments() {
    check(&[
        ("", "p |> list(p <- 'b.R')", "list(p, p <- 'b.R')", &[]),
        (
            "",
            "p |> list(p <- 'b.R', saved = _)",
            "list(p <- 'b.R', saved = p)",
            &[],
        ),
        (
            "",
            "{ p <- 'b.R' } |> list(p <- 'a.R')",
            "list({ p <- 'b.R' }, p <- 'a.R')",
            &[],
        ),
        (
            "",
            "{ p <- 'b.R' } |> list(p <- 'a.R', last = _)",
            "list(p <- 'a.R', last = { p <- 'b.R' })",
            &[],
        ),
        (
            "",
            "function(x) x |> (function(f) f)()",
            "function(x) (function(f) f)(x)",
            &["a.R"],
        ),
        (
            "",
            "(function(x) x) |> (function(f) f)()",
            "(function(f) f)((function(x) x))",
            &["a.R"],
        ),
        (
            "h <- function(x) x; new <- function(x) x",
            "(h <- new) |> h()",
            "h((h <- new))",
            &["a.R"],
        ),
    ]);
}

#[test]
fn test_replacement_targets_and_nested_pipes() {
    check(&[
        ("x <- 1", "x |> names() <- 'a'", "names(x) <- 'a'", &["a.R"]),
        ("", "p |> names() <- 'a'", "names(p) <- 'a'", &[]),
        (
            "",
            "p |> names() |> rev() <- 'a'",
            "rev(names(p)) <- 'a'",
            &[],
        ),
        (
            "",
            "z |> take(h(x), i = _) <- v",
            "take(h(x), i = z) <- v",
            &["a.R"],
        ),
        (
            "",
            "h(x) |> take(z, i = _) <- v",
            "take(z, i = h(x)) <- v",
            &["a.R"],
        ),
        (
            "",
            "p |> f(p |> g((p <- 'b.R') |> h()))",
            "f(p, g(p, h((p <- 'b.R'))))",
            &[],
        ),
        (
            "",
            "return('b.R' |> assign('p', value = _))",
            "return(assign('p', value = 'b.R'))",
            &[],
        ),
    ]);
}

/// R calls only `` `quote<-`() `` for `quote(p) <- v`, so nothing captures or
/// sources `p`, and the call reads and rebinds it. A nested getter runs.
#[test]
fn test_direct_replacement_skips_the_effects_of_the_getter() {
    check(&[
        ("", "p |> quote() <- 'b.R'", "quote(p) <- 'b.R'", &[]),
        ("", "p |> source() <- 'b.R'", "source(p) <- 'b.R'", &[]),
        ("", "'b.R' |> source() <- 1", "source('b.R') <- 1", &["a.R"]),
        ("", "x |> quote() <- 'b.R'", "quote(x) <- 'b.R'", &["a.R"]),
        (
            "",
            "x |> quote((p <- 'b.R')) <- 1",
            "quote(x, (p <- 'b.R')) <- 1",
            &[],
        ),
        (
            "",
            "p |> source() |> names() <- 'b.R'",
            "names(source(p)) <- 'b.R'",
            &["a.R"],
        ),
        (
            "",
            "x |> quote((p <- 'b.R')) |> names() <- 'a'",
            "names(quote(x, (p <- 'b.R'))) <- 'a'",
            &["a.R"],
        ),
    ]);

    for (code, linked) in [
        ("x <- 1; quote(x) <- 2", true),
        ("x <- 1; x |> quote() <- 2", true),
        ("x <- 1; source(x) <- 2", true),
        // The assignment reads and rebinds `x`, even if a getter captures it.
        ("x <- 1; names(quote(x)) <- 2", true),
        ("x <- 1; quote(x)[1] <- 2", true),
        ("x <- 1; x |> quote() |> names() <- 2", true),
        ("x <- 1; names(local(x)) <- 2", false),
        ("x <- 1; names(bquote(.(x))) <- 2", false),
        ("x <- 1; names(quote(x)) <<- 2", false),
    ] {
        let index = build(code);
        let replaced = index
            .definitions(ScopeId::from(0))
            .iter()
            .any(|(_, definition)| matches!(definition.kind(), DefinitionKind::Replacement { .. }));
        assert_eq!((code, replaced), (code, linked));
    }
}

/// R reads `x` before the target's other effects. In each example Oak
/// records one use that reaches the initial binding. The replacement
/// definition links to that use except when the walk records it in a
/// `bquote()` hole or in the child scope of `local()`.
#[test]
fn test_captured_root_is_read_once_before_the_target() {
    for (target, linked) in [
        ("names(quote({x}))", true),
        ("quote({x})[1]", true),
        ("{x} |> quote() |> names()", true),
        ("names(quote({x}), (x <- 2))", true),
        ("{x} |> quote() |> names((x <- 2))", true),
        ("quote({x})[(x <- 2)]", true),
        ("quote({x})[[(x <- 2)]]", true),
        ("names(quote(quote({x})))", true),
        ("{x} |> quote() |> quote() |> names()", true),
        ("names(quote(local({x})))", true),
        ("names(evalq(quote({x})))", true),
        // The hole has a capture of its own.
        ("names(bquote(.(quote({x}))))", true),
        // The walk of the hole records the use.
        ("names(bquote(.({x})))", false),
        (".({x}) |> bquote() |> names()", false),
        // The use is in the scope of `local()`.
        ("names(local({x}))", false),
        ("{x} |> local() |> names()", false),
    ] {
        let code = format!("x <- 1; {target} <- 3");
        let start = TextSize::from(code.find('{').unwrap() as u32);
        let index = build(&code.replace(['{', '}'], ""));
        let sites: Vec<_> = index
            .scope_ids()
            .flat_map(|scope| {
                index
                    .uses(scope)
                    .iter()
                    .map(move |(id, site)| (scope, id, site))
            })
            .filter(|(_, _, site)| site.range().start() == start)
            .collect();
        assert_eq!((&code, sites.len()), (&code, 1));

        for &(scope, id, _) in &sites {
            assert_eq!(index.occurrence_at(start).unwrap().scope(), scope);
            let values: Vec<_> = index
                .reaching_bindings(scope, id)
                .flat_map(|(scope, bindings)| {
                    let definitions = index.definitions(scope);
                    bindings
                        .definitions()
                        .iter()
                        .map(|&id| definitions[id].range().start())
                })
                .collect();
            assert_eq!((&code, values), (&code, vec![TextSize::from(0)]));
        }
        let roots: Vec<_> = index
            .scope_ids()
            .flat_map(|scope| index.definitions(scope).iter())
            .filter_map(|(_, definition)| match definition.kind() {
                DefinitionKind::Replacement { root_use, .. } => {
                    Some((definition.range().start(), root_use.scope, root_use.use_id))
                },
                _ => None,
            })
            .collect();
        let expected: Vec<_> = sites
            .iter()
            .filter(|_| linked)
            .map(|&(scope, id, _)| (start, scope, id))
            .collect();
        assert_eq!((&code, roots), (&code, expected));
    }

    // A captured `x` isn't a use unless it's the root being modified.
    for code in [
        "x <- 1; quote(x)",
        "x <- 1; x |> quote()",
        "x <- 1; y[quote(x)] <- 2",
    ] {
        let index = build(code);
        let names: Vec<_> = index.uses(ScopeId::from(0)).iter().collect();
        assert!(names.iter().all(|(_, site)| &code[site.range()] != "x"));
    }
}

/// The walk visits the arguments in supplied order, so the input of a
/// substituted `_` comes after the arguments before it, which are later in the
/// source. Lookups by position don't depend on that.
#[test]
fn test_positions_find_names_out_of_source_order() {
    let code = "a <- 1; (\\(x) a) |> h(a, \\(y) a, later = _)";
    let index = build(code);
    let file = ScopeId::from(0);

    let text = |range: TextRange| &code[range];
    let uses: Vec<_> = index
        .uses(file)
        .iter()
        .map(|(_, site)| text(site.range()))
        .collect();
    assert_eq!(uses, ["h", "a"]);
    let scopes: Vec<_> = index
        .scope_ids()
        .skip(1)
        .map(|id| text(index.scope(id).range()))
        .collect();
    assert_eq!(scopes, ["\\(y) a", "\\(x) a"]);

    let offsets: Vec<_> = code
        .match_indices('a')
        .map(|(start, _)| TextSize::from(start as u32))
        .collect();
    // The first and last matches are the assignment and the `a` in `later`.
    let [_, in_x, argument, in_y, _] = offsets[..] else {
        panic!("Unexpected {offsets:?}");
    };
    for (offset, scope) in [(in_x, 2), (argument, 0), (in_y, 1)] {
        let occurrence = index.occurrence_at(offset).unwrap();
        assert_eq!(occurrence.range().start(), offset);
        assert_eq!(occurrence.scope(), ScopeId::from(scope));
        assert_eq!(index.scope_at(offset).0, ScopeId::from(scope));
    }
}

/// A captured `return()` or `break` doesn't run. In an argument that may not
/// be forced, both continuations are possible.
#[test]
fn test_control_flow_in_the_input() {
    check(&[
        (
            "",
            "evalq({ return(1) |> quote(); p <- 'b.R' }, environment())",
            "evalq({ quote(return(1)); p <- 'b.R' }, environment())",
            &["b.R"],
        ),
        (
            "",
            "evalq({ return(1) |> evalq(environment()); p <- 'b.R' }, environment())",
            "evalq({ evalq(return(1), environment()); p <- 'b.R' }, environment())",
            &["b.R"],
        ),
        (
            "",
            "evalq({ return(1) |> f(); p <- 'b.R' }, environment())",
            "evalq({ f(return(1)); p <- 'b.R' }, environment())",
            &[],
        ),
        (
            "",
            "evalq({ 1 |> return(value = _); p <- 'b.R' }, environment())",
            "evalq({ return(value = 1); p <- 'b.R' }, environment())",
            &["a.R"],
        ),
        // R leaves the loop in the last two. Known gap: Oak keeps the code that
        // follows a `break` in an argument, in both spellings.
        (
            "",
            "repeat { break |> quote(); source('b.R'); break }",
            "repeat { quote(break); source('b.R'); break }",
            &["b.R", "a.R"],
        ),
        (
            "",
            "repeat { break |> evalq(environment()); source('b.R'); break }",
            "repeat { evalq(break, environment()); source('b.R'); break }",
            &["b.R", "a.R"],
        ),
        (
            "",
            "repeat { break |> f(); source('b.R'); break }",
            "repeat { f(break); source('b.R'); break }",
            &["b.R", "a.R"],
        ),
    ]);
}

/// With `splice = TRUE`, `bquote()` evaluates each direct `..()` of a call
/// before the operands to its left that it hasn't processed yet.
#[test]
fn test_bquote_splice_order() {
    check(&[
        (
            "",
            "bquote(..({ p <- 'b.R' }) |> f(.({ p <- 'a.R' }), y = _), splice = TRUE)",
            "bquote(f(.({ p <- 'a.R' }), y = ..({ p <- 'b.R' })), splice = TRUE)",
            &["a.R"],
        ),
        (
            "",
            "bquote(.({ p <- 'b.R' }) |> f(..({ p <- 'a.R' })), splice = TRUE)",
            "bquote(f(.({ p <- 'b.R' }), ..({ p <- 'a.R' })), splice = TRUE)",
            &["b.R"],
        ),
        (
            "",
            "bquote(.({ p <- 'b.R' }) |> f(.({ p <- 'a.R' })), splice = TRUE)",
            "bquote(f(.({ p <- 'b.R' }), .({ p <- 'a.R' })), splice = TRUE)",
            &["a.R"],
        ),
        (
            "",
            "bquote(.({ p <- 'b.R' }) |> f(..({ p <- 'a.R' })), splice = FALSE)",
            "bquote(f(.({ p <- 'b.R' }), ..({ p <- 'a.R' })), splice = FALSE)",
            &["b.R"],
        ),
        (
            "",
            "bquote(.({ p <- 'b.R' }) |> f(..({ p <- 'a.R' })), splice = k)",
            "bquote(f(.({ p <- 'b.R' }), ..({ p <- 'a.R' })), splice = k)",
            &["b.R"],
        ),
        (
            "",
            "bquote(..({ p <- 'b.R' }) |> f(.(p), tail = _), splice = k)",
            "bquote(f(.(p), tail = ..({ p <- 'b.R' })), splice = k)",
            &[],
        ),
    ]);

    for (body, order) in [
        ("f(.(a), ..(b), .(c), ..(d), .(e))", "badce"),
        ("f(.(a), list(.(b), ..(c)), ..(d), .(e))", "dacbe"),
        ("f(..(a), .(b), .(c))", "abc"),
        ("f(.(a), .(b), ..(c))", "cab"),
        ("f(.(a), ..(b), ..(c), .(d))", "bacd"),
        ("f(.(a), g(.(b), h(.(c), ..(d)), ..(e)))", "aebdc"),
        (".(a)(.(b), ..(c))", "cab"),
        ("{ .(a); ..(b); .(c) }", "bac"),
        (".(a) + ..(b)", "ba"),
        ("if (.(a)) ..(b) else .(c)", "bac"),
        ("f(.(a), (..(b)), ..(c))", "cab"),
        // A splice in a hole belongs to the evaluated code.
        ("f(.(a), .(g(..(b))))", "ab"),
        // The input comes first, or at `_`.
        (".(a) |> f(..(b), .(c))", "bac"),
        ("..(a) |> f(.(b), y = _)", "ab"),
        ("f(.(a), b |> ..(), .(c))", "bac"),
    ] {
        assert_eq!((body, hole_order(body, "TRUE")), (body, order.to_string()));
    }

    // With `FALSE`, holes run in call order. With an unknown flag, Oak
    // uses the order of `TRUE` unless a splice contains a hole that
    // would run with `FALSE`.
    for (body, captured, possible) in [
        ("f(.(a), ..(b), .(c))", "ac", "bac"),
        ("f(.(a), ..(b), .(c), ..(d), .(e))", "ace", "badce"),
        ("f(.(a), list(.(b), ..(c)), ..(d))", "ab", "dacb"),
        (".(a) |> f(..(b), .(c))", "ac", "bac"),
        ("..(a) |> f(.(b), y = _)", "b", "ab"),
        // With an unknown flag, `..(.(b))` stays after `.(a)` because
        // `FALSE` evaluates `b` after `a`. Even `..(d)` stays after it.
        ("f(.(a), ..(.(b)), .(c), ..(d))", "abc", "abdc"),
        ("f(.(a), ..(b), .(c), ..(g(.(d))), ..(e))", "acd", "bacde"),
        (".(a) |> f(..(.(b)), .(c), ..(d))", "abc", "abdc"),
        ("..(d) |> f(.(a), ..(.(b)), .(c), y = _)", "abc", "abdc"),
        // `FALSE` doesn't run a splice in a splice.
        ("f(.(a), ..(..(b)))", "a", "ba"),
    ] {
        let found = (hole_order(body, "FALSE"), hole_order(body, "k"));
        let expected = (captured.to_string(), possible.to_string());
        assert_eq!((body, found), (body, expected));
    }
}

/// `bquote()` compares the symbol that the parser gives a call, so a string or
/// an escaped name unquotes too. A value in parentheses and a qualified name
/// don't.
#[test]
fn test_bquote_reads_every_spelling_of_its_operators() {
    check(&[
        (
            "",
            "bquote(.(p <- 'a.R') |> list('..'('c.R'), ..(p <- 'b.R')), splice = TRUE)",
            "bquote(list(.(p <- 'a.R'), '..'('c.R'), ..(p <- 'b.R')), splice = TRUE)",
            &["b.R"],
        ),
        (
            "",
            "bquote({ p <- 'b.R' } |> '.'())",
            "bquote('.'({ p <- 'b.R' }))",
            &["b.R"],
        ),
        (
            "",
            r"bquote({ p <- 'b.R' } |> `\x2e`())",
            r"bquote(`\x2e`({ p <- 'b.R' }))",
            &["b.R"],
        ),
        (
            "",
            "bquote({ p <- 'b.R' } |> (.)())",
            "bquote((.)({ p <- 'b.R' }))",
            &["a.R"],
        ),
        (
            "",
            "bquote({ p <- 'b.R' } |> ('.')())",
            "bquote(('.')({ p <- 'b.R' }))",
            &["a.R"],
        ),
        (
            "",
            "bquote({ p <- 'b.R' } |> pkg::.())",
            "bquote(pkg::.({ p <- 'b.R' }))",
            &["a.R"],
        ),
    ]);

    for splice in ["..", "'..'", r"`\x2e.`", r"'\x2e.'", "r'(..)'"] {
        for (body, order) in [
            (format!("f(.(a), {splice}(b), .(c), ..(d))"), "badc"),
            (format!("f('.'(a), .(b), {splice}(c))"), "cab"),
            (format!(".(a) |> f({splice}(b), .(c))"), "bac"),
            (format!("f(.(a), b |> {splice}(), .(c))"), "bac"),
        ] {
            let found = hole_order(&body, "TRUE");
            assert_eq!((&body, found), (&body, order.to_string()));
        }
    }
    for other in ["(..)", "('..')", "pkg::..", r"`\\x2e.`"] {
        let body = format!("f(.(a), {other}(b), ..(c))");
        let found = hole_order(&body, "TRUE");
        assert_eq!((&body, found), (&body, "ca".to_string()));
    }
}

/// In `take(quote(h(x, ...))) <- v`, R calls `h()` before `quote()`.
/// `quote()` captures the name of the temporary holding the result of
/// `h()`, not the call. Here `h()` forces `width`, so `source(p)` reads
/// `b.R`.
///
/// Oak skips the call to `h()` inside `quote()`. Since `h()` has no
/// declaration, Oak should count the write to `p` as possible and leave
/// the path unknown, as with `identity()` instead of `quote()`.
#[test]
#[ignore = "known gap: a capturing getter hides the arguments of the getter it reads"]
fn test_getter_below_a_capture_runs_its_arguments() {
    let functions = "h <- function(x, width) { force(width); x }; \
        `take<-` <- `quote<-` <- `h<-` <- function(x, ..., value) value; x <- 1";
    check(&[(
        functions,
        "x |> h(width = { p <- 'b.R' }) |> quote() |> take() <- 2",
        "take(quote(h(x, width = { p <- 'b.R' }))) <- 2",
        &[],
    )]);
}

/// The uses of `a` through `e` in the order Oak visits them, including
/// those in possible splices.
fn hole_order(body: &str, splice: &str) -> String {
    let index = build(&format!("bquote({body}, splice = {splice})"));
    let file = ScopeId::from(0);
    let symbols = index.symbols(file);
    index
        .uses(file)
        .iter()
        .map(|(_, site)| symbols.symbol(site.symbol()).name())
        .filter(|name| ["a", "b", "c", "d", "e"].contains(name))
        .collect()
}

/// The piped `p` reads the last assignment the walk reaches before it.
/// A placeholder can put that assignment to the right of `p` in the text.
#[test]
fn test_input_reads_the_writes_before_it() {
    for (code, value) in [
        ("p <- 1; p |> list(p <- 2)", "p <- 1"),
        ("p <- 1; p |> list(p <- 2, saved = _)", "p <- 2"),
        ("p <- 1; p |> list(p <- 2) |> list()", "p <- 1"),
        (
            "p <- 1; p |> list(p <- 2, saved = _) |> list(p <- 3)",
            "p <- 2",
        ),
        (
            "p <- 1; p |> list(p <- 2) |> list(p <- 3, saved = _)",
            "p <- 3",
        ),
    ] {
        let index = build(code);
        let file = ScopeId::from(0);
        let symbols = index.symbols(file);
        let values: Vec<_> = index
            .uses(file)
            .iter()
            .filter(|(_, site)| symbols.symbol(site.symbol()).name() == "p")
            .flat_map(|(id, _)| index.reaching_definitions(file, id))
            .map(|(scope, id)| usize::from(index.definitions(scope)[id].range().start()))
            .map(|start| &code[start..start + value.len()])
            .collect();
        assert_eq!((code, values), (code, vec![value]));
    }
}

/// Oak can't place the input of `%>%` or determine what a piped `...`
/// supplies. It records no source path or named assignment from those
/// calls, so the final `source(p)` still resolves to `a.R`.
#[test]
fn test_unplaced_inputs_stay_uncertain() {
    for (code, expected) in [
        ("p <- 'a.R'; 'p' %>% assign('b.R'); source(p)", &["a.R"][..]),
        ("p <- 'a.R'; 'b.R' %>% source(); source(p)", &["a.R"]),
        ("p <- 'a.R'; ... |> assign('b.R'); source(p)", &["a.R"]),
    ] {
        assert_eq!((code, sourced(&build(code)).as_slice()), (code, expected));
    }
}

/// R takes the input of these calls for the `_`, but Oak doesn't place it. The
/// operands are visited like those of another operator.
#[test]
fn test_extraction_calls_visit_the_operands_of_the_pipe() {
    for head in ["[", "[[", "$", "@"] {
        let code = format!("x |> `{head}`(_, i)");
        assert_eq!((&code, used(&code)), (&code, names(&["x", head, "i"])));
    }
}

/// The names of the uses at file scope, in the order of the walk.
fn used(code: &str) -> Vec<String> {
    let index = build(code);
    let file = ScopeId::from(0);
    let symbols = index.symbols(file);
    index
        .uses(file)
        .iter()
        .map(|(_, site)| symbols.symbol(site.symbol()).name().to_string())
        .collect()
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// A bare `_` isn't a name. Backticks make it an identifier, and the string
/// `"_"` can name a function in a call head or a lookup by name.
#[test]
fn test_placeholder_is_not_a_use() {
    for (code, expected) in [
        ("x |> f(a, b = _)", &["f", "a", "x"][..]),
        ("x |> f(a)", &["f", "x", "a"]),
        ("f(a, b = x)", &["f", "a", "x"]),
        ("x |> _$a", &["x"]),
        ("x |> _@a", &["x"]),
        ("x |> _[i]", &["x", "i"]),
        ("x |> _[[i]]", &["x", "i"]),
        ("x |> _[`_`]", &["x", "_"]),
        ("x |> _$a[i]", &["x", "i"]),
        // R rejects a bare `_` in these places.
        ("x |> g(_)", &["x", "g"]),
        ("x |> g(`_`)", &["g", "x", "_"]),
        ("g(_)", &["g"]),
        ("_()", &[]),
        ("(_)()", &[]),
        ("`_`()", &["_"]),
        ("'_'()", &["_"]),
        ("(`_`)()", &["_"]),
        // For `lapply()`'s `FUN`, Oak records a possible function lookup
        // alongside an identifier's value read. A string has only the lookup.
        ("lapply(x, _)", &["lapply", "x"]),
        ("lapply(x, `_`)", &["lapply", "x", "_", "_"]),
        ("lapply(x, '_')", &["lapply", "x", "_"]),
        ("_ + 1", &[]),
    ] {
        assert_eq!((code, used(code)), (code, names(expected)));
    }
}

/// No bare `_` reads the variable named `_`, whether R rejects it or takes it
/// for the input of an extraction call that Oak doesn't place. Each control
/// supplies the same number of arguments with the name in backticks.
#[test]
fn test_placeholder_has_no_value() {
    let path = "`_` <- 'a.R'";
    let helper = "`_` <- 'a.R'; h <- function(x) source(x)";
    let extract = "`_` <- 'a.R'; `[` <- function(x, i) source(x)";
    let call = "`_` <- function(p) source(p); g <- function(f) f('a.R')";
    let frame = "`_` <- environment()";

    let mut failures = Vec::new();
    for (setup, bare, control) in [
        (path, "source(_)", "source(`_`)"),
        (path, "source(c(_))", "source(c(`_`))"),
        (path, "x |> list(source(_))", "x |> list(source(`_`))"),
        (path, "p <- _; source(p)", "p <- `_`; source(p)"),
        (helper, "h(_)", "h(`_`)"),
        (helper, "h((_))", "h((`_`))"),
        (helper, "x |> list(h(_))", "x |> list(h(`_`))"),
        (extract, "'b.R' |> `[`(_, 1)", "`[`(`_`, 1)"),
        (
            extract,
            "'b.R' |> `[`(_, 1) |> list()",
            "`[`(`_`, 1) |> list()",
        ),
        (extract, "list('b.R' |> `[`(_, 1))", "list(`[`(`_`, 1))"),
        (call, "g(_)", "g(`_`)"),
        (
            frame,
            "source('a.R', local = _)",
            "source('a.R', local = `_`)",
        ),
    ] {
        for (code, expected) in [(bare, &[][..]), (control, &["a.R"])] {
            for code in [
                format!("{setup}; {code}"),
                format!("f <- function() {{ {setup}; {code} }}"),
            ] {
                let found = followed(&code);
                if found != expected {
                    failures.push(format!("{code}\nfollows {found:?}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    // Known limit: Oak can't place the native pipe input, so it skips the
    // helper body and misses the `b.R` that R sources, although `source(i)`
    // doesn't depend on that input.
    let code = "`[` <- function(x, i) source(i); list(x |> `[`(_, 'b.R'))";
    assert_eq!((code, followed(code)), (code, names(&[])));

    // The other arguments keep their effects.
    for code in [
        "`_` <- 'a.R'; h <- function(x, y) x; h(_, source('b.R'))",
        "`_` <- 'a.R'; x |> list(source(_), source('b.R'))",
        "`_` <- 'a.R'; `[` <- function(x, i) source(x); x |> `[`(_, source('b.R'))",
    ] {
        assert_eq!((code, followed(code)), (code, names(&["b.R"])));
    }
}

/// The source paths Oak records for the script, including helper calls.
fn followed(code: &str) -> Vec<String> {
    let resolver = ["a.R", "b.R"].into_iter().fold(
        TestImportsResolver::with_base().with_global_file_frame(),
        |resolver, path| resolver.with_source(path, &[]),
    );
    let index = build_with(code, resolver);
    sourced(&index).into_iter().map(String::from).collect()
}

/// Outside a valid pipe, R rejects a bare `_` at the root of a complex
/// assignment target. Air parses it as an identifier, but Oak records no
/// replacement definition there. Oak still records a definition for `_ <- 7`,
/// although R rejects it too.
#[test]
fn test_replacement_of_a_placeholder_binds_nothing() {
    let definitions = |code: &str| -> Vec<String> {
        let index = build(code);
        let file = ScopeId::from(0);
        let symbols = index.symbols(file);
        index
            .definitions(file)
            .iter()
            .map(|(_, definition)| symbols.symbol(definition.symbol()).name().to_string())
            .collect()
    };
    for (code, uses, bound) in [
        ("_[1] <- 7", &[][..], &[][..]),
        ("7 -> _$a", &[], &[]),
        ("names(_)[2] <- 7", &["names"], &[]),
        ("_ |> names() <- 7", &["names"], &[]),
        ("_[1] <<- 7", &[], &[]),
        ("`_`[1] <- 7", &["_"], &["_"]),
        ("names(`_`)[2] <- 7", &["names", "_"], &["_"]),
        // Known gap. R modifies `x` in both assignments. Oak doesn't place
        // the input of an extraction, so it records the read but not the
        // replacement definition of `x`.
        ("x |> _[1] <- 7", &["x"], &[]),
        ("x |> _[`_`] <- 7", &["x", "_"], &[]),
    ] {
        assert_eq!((code, used(code)), (code, names(uses)));
        assert_eq!((code, definitions(code)), (code, names(bound)));
    }
}

/// `return(...)` fails because R evaluates `...` instead of expanding it as a
/// closure call would. Oak records no exit, so it still follows the next
/// `source()` call. Neither the string `"..."` nor the name `..` denotes
/// the symbol `...`, so Oak records an exit for both.
#[test]
fn test_return_of_dots_is_not_an_exit() {
    let paths = |code: &str| followed(&format!("f <- function(...) {{ {code}; source('a.R') }}"));
    for dots in ["...", "`...`", r"`\x2e..`"] {
        for code in [
            format!("return({dots})"),
            format!("return(value = {dots})"),
            format!("{dots} |> return(value = _)"),
            format!("{dots} |> base::return()"),
            format!("g({dots})"),
            format!("{dots} |> g()"),
            // R rejects this pipe, so Oak doesn't place the dots.
            format!("{dots} |> return()"),
        ] {
            assert_eq!((&code, paths(&code)), (&code, names(&["a.R"])));
        }
    }
    for code in [
        "return('...')",
        "'...' |> return(value = _)",
        "return(`..`)",
        "`..` |> return(value = _)",
    ] {
        assert_eq!((code, paths(code)), (code, names(&[])));
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "`join()` carries a panic to the test"
)]
fn test_deep_calls_fit_a_small_stack() {
    let nested = |stage: &str, inner: &str, levels: usize| {
        (0..levels).fold(inner.to_string(), |code, _| format!("{stage}{code})"))
    };
    let rhs = nested("x |> f(", "x", 400);
    // Static evaluation reads the path before the scan visits it.
    let path = nested("NULL |> c(", "'a.R'", 400);
    let env = "environment()".to_string() + &" |> new.env(parent = _)".repeat(300);
    for (code, uses, paths) in [
        (format!("x{}", " |> f()".repeat(600)), 601, vec![]),
        (format!("x{}", " |> f(y = _)".repeat(600)), 601, vec![]),
        (rhs, 801, vec!["a.R"; 0]),
        (
            format!("source('a.R'{})", " |> c()".repeat(900)),
            901,
            vec!["a.R"],
        ),
        (format!("source({path})"), 401, vec!["a.R"]),
        (format!("evalq(1, {env})"), 302, vec![]),
        // Deep enough to overflow in a debug build if the scan doesn't check
        // the stack at an ordinary call. The walk has a lower limit than for
        // pipes, because it checks the stack only at a pipe stage.
        (nested("f(", "x", 230), 231, vec![]),
        (nested("f(x, ", "x", 230), 461, vec![]),
        // Braces and `evalq()` send nested calls through `scan_expression()`
        // rather than `scan_evaluated_call()`, so that path needs its own
        // stack check.
        (nested("f({", "x", 150).replace(')', "})"), 151, vec![]),
        (nested("evalq(", "x", 150), 151, vec![]),
    ] {
        let worker = thread::Builder::new().stack_size(2 << 20).spawn(move || {
            let index = build(&code);
            assert_eq!(sourced(&index), paths);
            index.uses(ScopeId::from(0)).len()
        });
        assert_eq!(worker.unwrap().join().unwrap(), uses);
    }
}
