//! Which argument names may select a parameter and which matches Oak
//! can prove. See [`CallMatches::possible_names()`] and
//! [`CallMatches::proven_names()`].
//!
//! [`CallMatches::possible_names()`]: crate::CallMatches::possible_names
//! [`CallMatches::proven_names()`]: crate::CallMatches::proven_names

use aether_path::FilePath;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use oak_db::File;
use oak_db::FunctionId;
use oak_db::OakDatabase;
use oak_index::signature::MatchKind;
use oak_scan::DbScan;
use url::Url;

use crate::forwarding::NameMatch;
use crate::CallLookup;

const SETUP: &str = "h <- function(width = 1, weight = 2, ...) c(width, weight)
other <- function(wide = 1, ...) wide
strict <- function(width) width
";

/// The possible and the proven names in the last call of `source` that starts
/// with `outer`. In `0 h width~`, the argument at index 0 abbreviates the
/// parameter `width` of `h()`, and `0 h width=` is an exact match.
fn names(source: &str, outer: &str) -> [Vec<String>; 2] {
    let mut db = OakDatabase::new();
    let url = Url::parse("file:///project/R/test.R").unwrap();
    let file = db.upsert_editor(FilePath::from_url(&url), format!("{SETUP}{source}"));
    let starts = |call: &RCall| call.syntax().text_trimmed().to_string().starts_with(outer);
    let (scope, call) = file.analyzed_calls(&db, starts).last().unwrap();
    let answer = CallLookup::new(&db).resolve(scope, &call);
    let parameters = parameters(&db, file);
    let possible = answer.possible_names(&parameters);
    let proven = answer.proven_names();
    assert!(proven.iter().all(|name| possible.contains(name)));
    // Use a fresh lookup so `proven_partial_names()` can't reuse the
    // receiver matches from `proven_names()`.
    let partial: Vec<_> = proven
        .iter()
        .filter(|name| name.kind == MatchKind::Partial)
        .copied()
        .collect();
    let single = CallLookup::new(&db).resolve_single(scope, &call);
    let skipping = single.map(|answer| answer.proven_partial_names());
    assert_eq!(skipping.unwrap_or_default(), partial);
    // The answer for one parameter doesn't depend on the others.
    for parameter in &parameters {
        let expected: Vec<_> = possible
            .iter()
            .filter(|name| (name.function, name.slot) == *parameter)
            .copied()
            .collect();
        assert_eq!(answer.possible_names(&[*parameter]), expected);
        assert_eq!(
            answer.possible_names_without_reachability_check(&[*parameter]),
            expected
        );
    }
    let show = |name: NameMatch<'_>| {
        let mut definitions = file
            .scopes(&db)
            .iter()
            .flat_map(|scope| scope.definitions(&db));
        let definition =
            definitions.find(|definition| definition.function(&db) == Some(name.function));
        let function = definition.unwrap().name(&db).text(&db);
        let formal = name.function.signature(&db).formals()[name.slot].name();
        let kind = match name.kind {
            MatchKind::Exact => "=",
            MatchKind::Partial => "~",
            MatchKind::Positional => "@",
        };
        format!("{} {function} {formal}{kind}", name.argument)
    };
    [possible, proven].map(|names| names.into_iter().map(show).collect())
}

/// `resolve_single()` rejects a union even when both functions have
/// a `width` parameter and `w` matches it in both.
#[test]
fn a_single_callee_is_one_source_function() {
    for (source, outer, is_single) in [
        ("h(w = 1)", "h(w", true),
        ("g <- h; g(w = 1)", "g(w", true),
        // `resolve_single()` checks the type of `h`, not `h<-`.
        ("h(wi = 1) <- 2", "h(wi", true),
        ("g <- if (flag) h else other; g(w = 1)", "g(w", false),
        ("g <- if (flag) h else unknown; g(w = 1)", "g(w", false),
        (
            "if (flag) strict <- function(width) 1; strict(w = 1)",
            "strict(w",
            false,
        ),
        ("lapply(X = 1)", "lapply(", false),
        ("unknown(w = 1)", "unknown(", false),
    ] {
        let mut db = OakDatabase::new();
        let url = Url::parse("file:///project/R/test.R").unwrap();
        let file = db.upsert_editor(FilePath::from_url(&url), format!("{SETUP}{source}"));
        let starts = |call: &RCall| call.syntax().text_trimmed().to_string().starts_with(outer);
        let (scope, call) = file.analyzed_calls(&db, starts).last().unwrap();
        let answer = CallLookup::new(&db).resolve_single(scope, &call);
        assert_eq!((source, answer.is_some()), (source, is_single));
    }
}

/// Every parameter in `file` except `...`, paired with its function.
fn parameters(db: &OakDatabase, file: File) -> Vec<(FunctionId<'_>, usize)> {
    let functions = file
        .scopes(db)
        .iter()
        .filter_map(|scope| file.function(db, scope.scope_id(db)));
    functions
        .flat_map(|function| {
            let formals = function.signature(db).formals().iter().enumerate();
            formals
                .filter(|(_, formal)| !formal.is_dots())
                .map(move |(slot, _)| (function, slot))
        })
        .collect()
}

/// Each row gives the definitions, the outer call and the expected names.
/// In these cases the possible and proven matches agree.
#[test]
fn names_need_an_accepted_match() {
    let relay = "relay <- function(...) h(...)";
    let cases: &[(&str, &str, &[&str])] = &[
        // Argument indices include the input of a native pipe.
        ("", "h(width = 1, wei = 2, size = 3)", &[
            "0 h width=",
            "1 h weight~",
        ]),
        ("", "h(1, weight = 2)", &["1 h weight="]),
        ("", "h(width = , 1)", &["0 h width="]),
        ("1 |> h(weight = _)", "h(weight", &["0 h weight="]),
        ("1 |> h(weight = 2)", "h(weight", &["1 h weight="]),
        ("", "unknown(width = 1)", &[]),
        // A shipped declaration.
        ("", "lapply(X = 1)", &[]),
        // The callee rejects the call, although one of the names matches.
        ("", "strict(width = 1, size = 2)", &[]),
        ("", "h(width = 1, width = 2)", &[]),
        ("", "h(w = 1)", &[]),
        // `relay()` forwards these arguments to `h()`.
        (relay, "relay(1, width = 2, wei = 3)", &[
            "1 h width=",
            "2 h weight~",
        ]),
        (
            "relay <- function(size, ...) h(...)",
            "relay(size = 1, width = 2)",
            &["0 relay size=", "1 h width="],
        ),
        // `width` is written in the call to `h()`, not the call to `relay()`.
        (
            "relay <- function(...) h(width = 1, ...)",
            "relay(wei = 2)",
            &["0 h weight~"],
        ),
        // Neither an unplaced pipe input nor a call modified by an
        // assignment contributes names. A call that computes an index
        // is an ordinary call.
        ("1 %>% h(width = 2)", "h(width", &[]),
        ("h(1, weight = 2)[1] <- 3", "h(1", &[]),
        ("`<-`(h(1, weight = 2), 3)", "h(1", &[]),
        (
            "relay <- function(...) h(1, ...)[1] <- 3",
            "relay(weight = 2)",
            &[],
        ),
        (
            "relay <- function(...) h(1, ...)\nrelay(weight = 2)[1] <- 3",
            "relay(weight",
            &[],
        ),
        ("y[h(1, weight = 2)] <- 3", "h(1", &["1 h weight="]),
    ];
    for (definitions, outer, expected) in cases {
        check_names(definitions, outer, [expected, expected]);
    }
}

/// Each row gives the definitions, the outer call, the possible names and the
/// proven ones.
#[test]
fn possible_names_judge_each_function_by_itself() {
    let either = "f <- if (k) h else other";
    let cases: &[(&str, &str, &[&str], &[&str])] = &[
        (either, "f(wi = 1)", &["0 h width~", "0 other wide~"], &[]),
        (either, "f(width = 1)", &["0 h width="], &[]),
        // `w` is ambiguous in `h()`.
        (either, "f(w = 1)", &["0 other wide~"], &[]),
        (
            "f <- if (k) h else strict",
            "f(width = 1, size = 2)",
            &["0 h width="],
            &[],
        ),
        (
            "f <- if (k) h else unknown",
            "f(width = 1)",
            &["0 h width="],
            &[],
        ),
        // An exact name holds for every expansion.
        (
            either,
            "f(width = 1, wide = 2, ...)",
            &["0 h width=", "1 other wide="],
            &[],
        ),
        // An exact `width` or `wide` in `...` can change what `wi` matches.
        (
            either,
            "f(wi = 1, ...)",
            &["0 h width~", "0 other wide~"],
            &[],
        ),
        // A forwarding site can have several possible receivers.
        (
            "f <- if (k) h else strict; relay <- function(...) c(f(...), h(...))",
            "relay(width = 1)",
            &["0 h width=", "0 strict width=", "0 h width="],
            &[],
        ),
        (
            "f <- if (k) h else strict; relay <- function(...) f(...)",
            "relay(width = 1, size = 2)",
            &["0 h width="],
            &[],
        ),
        (
            "f <- if (k) h else unknown; relay <- function(size, ...) f(...)",
            "relay(size = 1, width = 2)",
            &["0 relay size=", "1 h width="],
            &["0 relay size="],
        ),
        (
            "relay <- function(...) h(...); f <- if (k) h else relay",
            "f(width = 1)",
            &["0 h width=", "0 h width="],
            &[],
        ),
        // An assignment modifies the call.
        (
            "f <- if (k) h else other; f(1, width = 2)[1] <- 3",
            "f(1",
            &[],
            &[],
        ),
        (
            "f <- if (k) h else other; relay <- function(...) f(1, ...)[1] <- 3",
            "relay(width = 2)",
            &[],
            &[],
        ),
    ];
    for (definitions, outer, possible, proven) in cases {
        check_names(definitions, outer, [possible, proven]);
    }
}

/// Only forwarded names need a complete route. Oak can prove a match
/// with the wrapper's own parameter even when it can't tell where `...`
/// goes. Rows follow [`possible_names_judge_each_function_by_itself()`].
#[test]
fn a_forwarded_name_needs_a_complete_route() {
    let cases: &[(&str, &str, &[&str], &[&str])] = &[
        ("relay <- function(...) strict(...)", "relay(w = 1)", &["0 strict width~"], &[
            "0 strict width~",
        ]),
        ("relay <- function(...) { strict(...) }", "relay(w = 1)", &["0 strict width~"], &[
            "0 strict width~",
        ]),
        // `w` can't abbreviate a parameter after `...`, so `relay()` passes it on.
        (
            "relay <- function(..., width = 99) strict(...)",
            "relay(w = 1)",
            &["0 strict width~"],
            &["0 strict width~"],
        ),
        // R matches `weight` exactly before considering `w` for `width`.
        (
            "k <- function(width, weight) 1; relay <- function(...) k(...)",
            "relay(w = 1, weight = 3)",
            &["0 k width~", "1 k weight="],
            &["0 k width~", "1 k weight="],
        ),
        (
            "k <- function(...arg) 1; relay <- function(...) k(...)",
            "relay(.. = 1)",
            &["0 k ...arg~"],
            &["0 k ...arg~"],
        ),
        (
            "k <- function(...arg) 1; relay <- function(...) k(...)",
            "relay(... = 1)",
            &["0 k ...arg~"],
            &["0 k ...arg~"],
        ),
        // `relay()` keeps one abbreviation and forwards the other.
        (
            "relay <- function(size, ...) strict(...)",
            "relay(s = 1, w = 2)",
            &["0 relay size~", "1 strict width~"],
            &["0 relay size~", "1 strict width~"],
        ),
        // Only the wrapper's own parameter has a partial match.
        (
            "relay <- function(size, ...) h(...)",
            "relay(s = 1, other = 2)",
            &["0 relay size~"],
            &["0 relay size~"],
        ),
        // `strict()` rejects `other`, but `s` still matches `size` in `relay()`.
        (
            "relay <- function(size, ...) strict(...)",
            "relay(s = 1, w = 2, other = 3)",
            &["0 relay size~"],
            &["0 relay size~"],
        ),
        // The outer `...` rules out a complete route even for an exact name.
        (
            "relay <- function(...) strict(...)",
            "relay(width = 1, ...)",
            &["0 strict width="],
            &[],
        ),
        // Each forwarding site contributes its own possible matches, even
        // when two sites call the same function.
        (
            "relay <- function(...) c(h(...), other(...))",
            "relay(wi = 1)",
            &["0 h width~", "0 other wide~"],
            &[],
        ),
        (
            "relay <- function(...) c(h(...), h(...))",
            "relay(width = 1)",
            &["0 h width=", "0 h width="],
            &[],
        ),
        (
            "relay <- function(...) c(strict(...), h(...))",
            "relay(width = 1, size = 2)",
            &["0 h width="],
            &[],
        ),
        // R runs only one of the calls.
        (
            "k <- function(w) w; relay <- function(..., flag = FALSE) if (flag) strict(...) else k(...)",
            "relay(w = 1)",
            &["0 strict width~", "0 k w="],
            &[],
        ),
        (
            "relay <- function(...) { stopifnot(TRUE); strict(...) }",
            "relay(w = 1)",
            &["0 strict width~"],
            &[],
        ),
        // R reads the inner `...` in both functions, but the index finds the
        // outer one.
        (
            "relay <- function(...) function(x = other(...), ...) x",
            "relay(w = 1)",
            &["0 other wide~"],
            &[],
        ),
        (
            "relay <- function(...) function(`\\x2e..`) other(...)",
            "relay(w = 1)",
            &["0 other wide~"],
            &[],
        ),
        // `relay()` keeps `wid`, whatever happens to its `...`.
        (
            "relay <- function(width, ...) c(unknown(...), other(...), x[...])",
            "relay(wid = 1, wide = 2)",
            &["0 relay width~", "1 other wide="],
            &["0 relay width~"],
        ),
        (
            "relay <- function(width, ...) function(x = other(...), ...) x",
            "relay(wid = 1, wide = 2)",
            &["0 relay width~", "1 other wide="],
            &["0 relay width~"],
        ),
    ];
    for (definitions, outer, possible, proven) in cases {
        check_names(definitions, outer, [possible, proven]);
    }
}

/// With 1,024 outer arguments and 1,024 splices, the splices alone
/// account for the full limit of 1,048,576 entries. The remaining entries
/// put the call over the limit, so even `pre` has no possible or proven
/// match with the wrapper's own `prefix` parameter.
#[test]
fn a_call_over_the_limit_has_no_names() {
    let splices = vec!["..."; 1024].join(", ");
    let definitions = format!("relay <- function(prefix, ...) other({splices})");
    let outer = |count: usize| format!("relay(pre = 1, {})", vec!["1"; count].join(", "));
    let prefix = ["0 relay prefix~"];
    check_names(&definitions, &outer(1000), [&prefix, &prefix]);
    check_names(&definitions, &outer(1023), [&[], &[]]);
}

/// When the outer call forwards `...`, an abbreviation counts for each
/// parameter it may select. Oak proves only exact matches. Rows follow
/// [`possible_names_judge_each_function_by_itself()`].
#[test]
fn possible_names_depend_on_dots() {
    let relay = "relay <- function(...) h(...)";
    let abc = "k <- function(ab, abc, ac, ...) 1";
    let cases: &[(&str, &str, &[&str], &[&str])] = &[
        ("", "h(w = 1, ...)", &["0 h width~", "0 h weight~"], &[]),
        ("", "h(..., w = 1)", &["1 h width~", "1 h weight~"], &[]),
        ("", "h(w = , ...)", &["0 h width~", "0 h weight~"], &[]),
        ("", "strict(w = 1, ...)", &["0 strict width~"], &[]),
        // An exact name takes `width`, even without a value.
        (
            "",
            "h(width = 1, wei = 2, ...)",
            &["0 h width=", "1 h weight~"],
            &["0 h width="],
        ),
        (
            "",
            "h(width = , w = 2, ...)",
            &["0 h width=", "1 h weight~"],
            &["0 h width="],
        ),
        ("", "h(width = 1, wi = 2, ...)", &["0 h width="], &[
            "0 h width=",
        ]),
        // `w` and `wi` compete for `width`. If `...` supplies `width`
        // exactly, `wi` goes to the `...` of `h()` and `w` may select `weight`.
        ("", "h(w = 1, wi = 2, ...)", &["0 h weight~"], &[]),
        ("", "h(wi = 1, wid = 2, ...)", &[], &[]),
        // To disambiguate `w`, `...` must supply `width` or `weight`
        // exactly. Splicing it twice would duplicate that exact match.
        ("", "h(w = 1, ..., ...)", &[], &[]),
        ("", "h(..., w = 1, ...)", &[], &[]),
        ("", "h(..., wi = 1, ...)", &["1 h width~"], &[]),
        (
            "",
            "h(..., w = 1, width = 2, ...)",
            &["2 h width=", "1 h weight~"],
            &["2 h width="],
        ),
        // The call is rejected whatever the `...` contains.
        ("", "strict(w = 1, size = 2, ...)", &[], &[]),
        ("", "h(wi = 1, weight = 2, weight = 3, ...)", &[], &[]),
        // An exact name isn't an abbreviation of a longer one.
        (
            abc,
            "k(ab = 1, a = 2, ...)",
            &["0 k ab=", "1 k abc~", "1 k ac~"],
            &["0 k ab="],
        ),
        // Only an exact name matches a parameter after the dots.
        ("k <- function(..., size) 1", "k(s = 1, ...)", &[], &[]),
        (
            "k <- function(size, ..., sizes) 1",
            "k(s = 1, ...)",
            &["0 k size~"],
            &[],
        ),
        (
            "k <- function(..., size) 1",
            "k(size = 1, ...)",
            &["0 k size="],
            &["0 k size="],
        ),
        ("", "h(`...` = 1, . = 2, `NA` = 3, ...)", &[], &[]),
        // Through a wrapper.
        (
            relay,
            "relay(w = 1, ...)",
            &["0 h width~", "0 h weight~"],
            &[],
        ),
        (
            relay,
            "relay(..., w = 1)",
            &["1 h width~", "1 h weight~"],
            &[],
        ),
        (relay, "relay(w = 1, ..., ...)", &[], &[]),
        (relay, "relay(wi = 1, ..., ...)", &["0 h width~"], &[]),
        (
            relay,
            "relay(width = 1, wei = 2, ...)",
            &["0 h width=", "1 h weight~"],
            &[],
        ),
        // A site that splices `...` twice gets each name twice.
        (
            "relay <- function(...) h(..., ...)",
            "relay(w = 1, ...)",
            &[],
            &[],
        ),
        (
            "relay <- function(...) h(width = 1, ...)",
            "relay(w = 1, ...)",
            &["0 h weight~"],
            &[],
        ),
        // The `wi` written in `h()` competes with `w` for `width`.
        (
            "relay <- function(...) h(wi = 1, ...)",
            "relay(w = 1, ...)",
            &["0 h weight~"],
            &[],
        ),
        // The wrapper keeps an exact `weight`, so `h()` can't receive
        // it through `...` to disambiguate `w` in favor of `width`.
        (
            "relay <- function(..., weight) h(...)",
            "relay(w = 1, ...)",
            &["0 h weight~"],
            &[],
        ),
        // `w` passes once `weight` is supplied, and `weight` stays with the
        // wrapper.
        (
            "relay <- function(weight, ...) h(...)",
            "relay(w = 1, ...)",
            &["0 relay weight~", "0 h weight~"],
            &[],
        ),
        (
            "relay <- function(w, ...) h(...)",
            "relay(w = 1, ...)",
            &["0 relay w="],
            &["0 relay w="],
        ),
        // The wrapper may keep `width`, which is an abbreviation there.
        (
            "relay <- function(widths, ...) h(...)",
            "relay(width = 1, ...)",
            &["0 relay widths~", "0 h width="],
            &[],
        ),
        // Splicing `...` twice would supply `widths` twice, so the wrapper
        // keeps `width` in every accepted expansion.
        (
            "relay <- function(widths, ...) h(...)",
            "relay(width = 1, ..., ...)",
            &["0 relay widths~"],
            &[],
        ),
        // For `w` to pass, the `...` has to supply `wider`. Then `wide` passes
        // too and takes the parameter.
        (
            "relay <- function(wider, ...) other(...)",
            "relay(w = 1, wide = 2, ...)",
            &["1 other wide="],
            &[],
        ),
        // Both abbreviations need `wider`, so neither passes without the other,
        // and they compete for `wide`. With `woe` too, `wid` can pass alone.
        (
            "relay <- function(wider, ...) other(...)",
            "relay(w = 1, wid = 2, ...)",
            &[],
            &[],
        ),
        (
            "relay <- function(wider, woe, ...) other(...)",
            "relay(w = 1, wid = 2, ...)",
            &["0 relay woe~", "1 other wide~"],
            &[],
        ),
        // `wi` can pass without `w`.
        (
            "relay <- function(wider, woe, ...) h(...)",
            "relay(w = 1, wi = 2, ...)",
            &["0 relay woe~", "1 h width~", "0 h weight~"],
            &[],
        ),
        // Whenever `w` reaches `strict()`, `wide` does too. `strict()`
        // has no parameter for `wide` and no `...`.
        (
            "relay <- function(widest, ...) strict(...)",
            "relay(w = 1, wide = 2, ...)",
            &[],
            &[],
        ),
        (
            "relay <- function(wider, ...) other(wide = 1, ...)",
            "relay(w = 1, wide = 2, ...)",
            &[],
            &[],
        ),
        // `width` can arrive without `weight`, and conversely. Either leaves
        // the other parameter of `k()` for `w`.
        (
            "k <- function(width, weight) 1; relay <- function(widths, weights, ...) k(w = 1, ...)",
            "relay(width = 2, weight = 3, ...)",
            &[
                "0 relay widths~",
                "1 relay weights~",
                "0 k width=",
                "1 k weight=",
            ],
            &[],
        ),
        // With an exact `widths` but no `weight` in `...`, `relay()` keeps
        // `w` for `weight` and forwards `width`. Only `k()`'s own `w` remains.
        (
            "k <- function(w, width) 1; relay <- function(weight, widths, ...) k(..., w = 1)",
            "relay(w = 2, width = 3, ...)",
            &["0 relay weight~", "1 k width="],
            &[],
        ),
        // `w` names a parameter of `k()`, so it doesn't compete for `width`.
        (
            "k <- function(width, ..., w = 0) 1; relay <- function(weight, ...) k(..., w = 1)",
            "relay(wi = 1, w = 2, ...)",
            &["1 relay weight~", "0 k width~"],
            &[],
        ),
        // Several sites.
        (
            "relay <- function(...) c(h(...), h(width = 1, ...))",
            "relay(w = 1, ...)",
            &["0 h width~", "0 h weight~", "0 h weight~"],
            &[],
        ),
        // Each possible function by itself.
        (
            "f <- if (k) h else other",
            "f(w = 1, ...)",
            &["0 h width~", "0 h weight~", "0 other wide~"],
            &[],
        ),
        (
            "f <- if (k) h else unknown",
            "f(wi = 1, ...)",
            &["0 h width~"],
            &[],
        ),
        ("", "unknown(w = 1, ...)", &[], &[]),
        ("", "lapply(X = 1, F = 2, ...)", &[], &[]),
        ("h(1, w = 2, ...)[1] <- 3", "h(1", &[], &[]),
        (
            "relay <- function(...) h(1, ...)[1] <- 3",
            "relay(wei = 2, ...)",
            &[],
            &[],
        ),
    ];
    for (definitions, outer, possible, proven) in cases {
        check_names(definitions, outer, [possible, proven]);
    }
}

/// A positional argument need not prevent the wrapper from forwarding `w`.
/// In `relay(w = 10, 2, width = )`, the empty `width` prevents `w` from
/// matching the wrapper's parameter, but `2` can still supply its value.
#[test]
fn positional_arguments_dont_rule_out_a_name() {
    check_names(
        "strict <- function(width) width\nrelay <- function(width, ...) strict(...)",
        "relay(w = 10, 2, ...)",
        [&["0 relay width~", "0 strict width~"], &[]],
    );
}

/// The function that supplies `...` keeps arguments that exactly name its
/// other parameters. Each row gives the source, the call to inspect and
/// the possible matches. Only the exact matches in these rows are proven.
#[test]
fn possible_names_leave_out_what_the_enclosing_function_keeps() {
    let cases: &[(&str, &str, &[&str])] = &[
        // `own()` can forward `width` but keeps an exact `weight`.
        ("own <- function(weight, ...) h(w = 10, ...)", "h(w", &["0 h weight~"]),
        ("own <- function(..., weight) h(w = 10, ...)", "h(w", &["0 h weight~"]),
        ("own <- function(width, weight, ...) h(w = 10, ...)", "h(w", &[]),
        // `wi` needs no other name.
        (
            "own <- function(width, weight, ...) h(wi = 10, ...)",
            "h(wi",
            &["0 h width~"],
        ),
        // The call supplies `weight` itself.
        (
            "own <- function(weight, ...) h(w = 10, weight = 1, ...)",
            "h(w",
            &["1 h weight=", "0 h width~"],
        ),
        // Only parameters of the function that supplies `...` exclude names.
        (
            "own <- function(weight, ...) function(i) h(w = i, ...)",
            "h(w",
            &["0 h weight~"],
        ),
        (
            "own <- function(...) function(weight) h(w = weight, ...)",
            "h(w",
            &["0 h width~", "0 h weight~"],
        ),
        (
            "own <- function(weight, ...) function(i, ...) h(w = i, ...)",
            "h(w",
            &["0 h width~", "0 h weight~"],
        ),
        // R reads the inner `...`, but the index binds it after the default.
        // Oak can't identify the owner, so it rules out neither name.
        (
            "own <- function(weight, ...) function(x = h(w = 1, ...), ...) x",
            "h(w",
            &["0 h width~", "0 h weight~"],
        ),
        // The `...` may be another binding.
        (
            "own <- function(weight, ...) { if (k) `...` <- 1; h(w = 10, ...) }",
            "h(w",
            &["0 h width~", "0 h weight~"],
        ),
        // For `w` to select `width` in `h()`, `weight` must reach `h()`.
        // `own()` keeps it instead.
        (
            "relay <- function(...) h(...); own <- function(weight, ...) relay(w = 10, ...)",
            "relay(w",
            &["0 h weight~"],
        ),
        // For `relay()` to forward `w`, it must receive an exact `widths`.
        // Only the second `own()` can pass that name on.
        (
            "relay <- function(widths, ...) strict(...); own <- function(widths, ...) relay(w = 10, ...)",
            "relay(w",
            &["0 relay widths~"],
        ),
        (
            "relay <- function(widths, ...) strict(...); own <- function(...) relay(w = 10, ...)",
            "relay(w",
            &["0 relay widths~", "0 strict width~"],
        ),
        // The exact `width` passes only if the `...` supplies `widths`.
        (
            "relay <- function(widths, ...) strict(...); own <- function(widths, ...) relay(width = 10, ...)",
            "relay(width",
            &["0 relay widths~"],
        ),
    ];
    for (source, outer, possible) in cases {
        let proven: Vec<&str> = possible
            .iter()
            .filter(|name| name.ends_with('='))
            .copied()
            .collect();
        check_names(source, outer, [possible, &proven]);
    }
}

/// Asking twice for the same parameter gives one match. Asking for `...`
/// or an index outside the signature gives none.
#[test]
fn only_a_named_parameter_has_a_match() {
    let source = format!("{SETUP}relay <- function(...) h(...)\npick <- function(...) c(h(w = 1, ...), relay(w = 1, ...))");
    let mut db = OakDatabase::new();
    let url = Url::parse("file:///project/R/test.R").unwrap();
    let file = db.upsert_editor(FilePath::from_url(&url), source);
    let is_beside_dots = |call: &RCall| call.syntax().text_trimmed().to_string().contains("(w = 1");
    let (function, _) = parameters(&db, file)[0];
    let lookup = CallLookup::new(&db);
    let calls: Vec<_> = file.analyzed_calls(&db, is_beside_dots).skip(1).collect();
    assert_eq!(calls.len(), 2);
    for (scope, call) in calls {
        let answer = lookup.resolve(scope, &call);
        assert_eq!(answer.possible_names(&[(function, 1); 2]).len(), 1);
        assert_eq!(
            answer.possible_names(&[(function, 2), (function, 3)]),
            vec![]
        );
    }
}

fn check_names(definitions: &str, outer: &str, expected: [&[&str]; 2]) {
    // Some rows have the call among the definitions.
    let source = match definitions.contains(outer) {
        true => definitions.to_string(),
        false => format!("{definitions}\n{outer}"),
    };
    let expected = expected.map(|names| names.iter().map(|name| name.to_string()).collect());
    assert_eq!(
        (source.as_str(), names(&source, outer)),
        (source.as_str(), expected)
    );
}
