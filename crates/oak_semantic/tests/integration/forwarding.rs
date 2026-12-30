//! Following the arguments of one call through the `...` of one wrapper.

use aether_syntax::RCall;
use biome_rowan::AstNode;
use oak_db::Db;
use oak_db::File;
use oak_db::FunctionId;
use oak_db::OakDatabase;
use oak_db::Scope;
use oak_index::signature::ArgumentMap;
use oak_index::signature::ArgumentMatch;
use oak_index::signature::ArgumentSource;
use oak_index::signature::MatchKind;
use oak_index::signature::Signature;
use oak_index::signature::SuppliedArgument;
use oak_semantic::CallLookup;
use oak_semantic::CallMatches;
use oak_semantic::CalleeMatch;
use oak_semantic::ComparedArgument;
use oak_semantic::Substitution;
use oak_semantic::Type;
use oak_semantic::Unresolved;

use crate::support::install_package;
use crate::support::upsert;
use crate::support::workspace_package;

const H: &str = "h <- function(width = 1, weight = 2, ...) c(width, weight)\n";

/// The last analyzed call in `file` that starts with `text`.
fn call_at<'db>(db: &'db OakDatabase, file: File, text: &str) -> (Scope<'db>, RCall) {
    let starts = |call: &RCall| call.syntax().text_trimmed().to_string().starts_with(text);
    let Some(found) = file.analyzed_calls(db, starts).last() else {
        panic!("no call `{text}`");
    };
    found
}

/// The answer for the last call of `outer` in `source`, one line per fact:
///
/// - `outer: <unresolved>` if something is unresolved at the outer call.
/// - `relay(0 dots)`: the matches of a function that the outer call may run,
///   by index in the supplied arguments. `width=` is an exact match,
///   `width~` a partial one and `width@` a positional one.
/// - `  h(...): <unresolved>` for a site with something unresolved.
/// - `  h(o0 width=, r1 dots)`: the matches of a receiver, by source, `o` for
///   the outer call and `r` for the receiver's own.
/// - `route: relay -> h` for a complete route.
fn answer(source: &str, outer: &str) -> Vec<String> {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);
    answer_in(&db, file, outer)
}

fn answer_in(db: &OakDatabase, file: File, outer: &str) -> Vec<String> {
    let (scope, call) = call_at(db, file, outer);
    let lookup = CallLookup::new(db);
    shown(db, &lookup.resolve(scope, &call))
}

fn shown<'db>(db: &'db OakDatabase, answer: &CallMatches<'db>) -> Vec<String> {
    let mut lines = Vec::new();
    if !answer.unresolved().is_empty() {
        lines.push(format!("outer: {:?}", answer.unresolved()));
    }
    for site in answer.sites() {
        if !site.unresolved().is_empty() {
            let call = site.call().syntax().text_trimmed();
            lines.push(format!("  {call}: {:?}", site.unresolved()));
        }
    }
    lines.extend(shown_matches(db, answer.matches(), None));
    if let Some(route) = answer.complete_route() {
        let [wrapper, receiver] = [route.wrapper(), route.receiver()].map(|f| name(db, f));
        lines.push(format!("route: {wrapper} -> {receiver}"));
    }
    lines
}

fn changed_matches<'db>(
    answer: &CallMatches<'db>,
    change: Substitution<'_, 'db>,
) -> Vec<CalleeMatch<'db>> {
    let compared = answer.compare(change).for_every_expansion();
    compared.into_iter().map(|callee| callee.after).collect()
}

fn shown_matches<'db>(
    db: &'db OakDatabase,
    matches: &[CalleeMatch<'db>],
    changed: Option<(FunctionId<'db>, &Signature)>,
) -> Vec<String> {
    let signature = |function: FunctionId<'db>| match changed {
        Some((changed, signature)) if changed == function => signature.clone(),
        _ => function.signature(db).clone(),
    };
    let mut lines = Vec::new();
    for outer in matches {
        let sources: Vec<String> = (0..outer.arguments.arguments().len())
            .map(|index| index.to_string())
            .collect();
        lines.push(shown_map(
            &name(db, outer.callee),
            &signature(outer.callee),
            &outer.arguments,
            &sources,
        ));
        for inner in &outer.receivers {
            let sources: Vec<String> = inner
                .sources
                .iter()
                .map(|source| match source {
                    ArgumentSource::Outer(index) => format!("o{index}"),
                    ArgumentSource::Receiver(index) => format!("r{index}"),
                })
                .collect();
            let line = shown_map(
                &name(db, inner.receiver),
                &signature(inner.receiver),
                &inner.arguments,
                &sources,
            );
            lines.push(format!("  {line}"));
        }
    }
    lines
}

fn shown_map(name: &str, signature: &Signature, map: &ArgumentMap, sources: &[String]) -> String {
    assert_eq!(map.arguments().len(), sources.len());
    let arguments: Vec<String> = map
        .arguments()
        .iter()
        .zip(sources)
        .map(|(matched, source)| {
            let matched = match matched {
                ArgumentMatch::Formal { index, kind } => {
                    let kind = match kind {
                        MatchKind::Exact => "=",
                        MatchKind::Partial => "~",
                        MatchKind::Positional => "@",
                    };
                    format!("{}{kind}", signature.formals()[*index].name())
                },
                ArgumentMatch::Dots => "dots".to_string(),
                ArgumentMatch::Duplicate { .. } => "duplicate".to_string(),
                ArgumentMatch::AmbiguousPartial { .. } => "ambiguous".to_string(),
                ArgumentMatch::Unused => "unused".to_string(),
                ArgumentMatch::Unknown => "unknown".to_string(),
            };
            format!("{source} {matched}")
        })
        .collect();
    let rejected = match map.is_rejected() {
        true => " rejected",
        false => "",
    };
    format!("{name}({}){rejected}", arguments.join(", "))
}

/// The name that the first definition of `function` in its file binds.
fn name<'db>(db: &'db dyn Db, function: FunctionId<'db>) -> String {
    let definitions = function
        .file(db)
        .scopes(db)
        .iter()
        .flat_map(|scope| scope.definitions(db))
        .find(|definition| definition.function(db) == Some(function));
    let Some(definition) = definitions else {
        return "anonymous".to_string();
    };
    let shipped = match function.is_shipped(db) {
        true => "shipped ",
        false => "",
    };
    format!("{shipped}{}", definition.name(db).text(db))
}

fn lines(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| line.to_string()).collect()
}

#[test]
fn test_worked_example() {
    let source = "h <- function(width, height, colour, ...) list(width, height, colour, list(...))
relay <- function(debug = FALSE, ...) h(height = 20, ...)
relay(w = 10, debug = TRUE, 'red', extra = 4)";
    assert_eq!(
        answer(source, "relay("),
        lines(&[
            "relay(0 dots, 1 debug=, 2 dots, 3 dots)",
            "  h(r0 height=, o0 width~, o2 colour@, o3 dots)",
            "route: relay -> h",
        ])
    );
}

/// The three answers that Rename has to tell apart.
#[test]
fn test_unknown_partial_and_complete_answers() {
    let cases: [(&str, &[&str]); 3] = [
        ("relay <- function(...) unknown(...)", &[
            "  unknown(...): [Callee]",
            "relay(0 dots)",
        ]),
        ("relay <- function(...) c(h(...), unknown(...))", &[
            "  unknown(...): [Callee]",
            "relay(0 dots)",
            "  h(o0 width=)",
        ]),
        ("relay <- function(...) h(...)", &[
            "relay(0 dots)",
            "  h(o0 width=)",
            "route: relay -> h",
        ]),
    ];
    for (relay, expected) in cases {
        let source = format!("{H}{relay}\nrelay(width = 10)");
        assert_eq!((relay, answer(&source, "relay(")), (relay, lines(expected)));
    }
}

/// Each row gives the wrapper and the outer call, after the definitions of
/// `h()` and `other()`.
#[test]
fn test_sites_and_receivers() {
    let cases: &[(&str, &str, &[&str])] = &[
        // Two known receivers, in two sites and in one.
        (
            "relay <- function(...) c(h(...), other(...))",
            "relay(width = 10)",
            &["relay(0 dots)", "  h(o0 width=)", "  other(o0 width=)"],
        ),
        (
            "r <- if (k) h else other; relay <- function(...) r(...)",
            "relay(w = 10)",
            &[
                "  r(...): [Callee]",
                "relay(0 dots)",
                "  h(o0 ambiguous) rejected",
                "  other(o0 width~)",
            ],
        ),
        (
            "r <- if (k) h else unknown; relay <- function(...) r(...)",
            "relay(width = 10)",
            &["  r(...): [Callee]", "relay(0 dots)", "  h(o0 width=)"],
        ),
        // Outer heads.
        (
            "relay <- function(...) h(...); outer <- if (k) relay else other",
            "outer(width = 10)",
            &[
                "outer: [Callee]",
                "relay(0 dots)",
                "  h(o0 width=)",
                "other(0 width=)",
            ],
        ),
        (
            "relay <- function(...) h(...); outer <- if (k) relay else unknown",
            "outer(width = 10)",
            &["outer: [Callee]", "relay(0 dots)", "  h(o0 width=)"],
        ),
        ("", "unknown(width = 10)", &["outer: [Callee]"]),
        ("", "h(width = 10)", &["h(0 width=)"]),
        // A nested function that reads the wrapper's `...`, and one that has
        // its own.
        (
            "relay <- function(...) lapply(1:2, function(i) h(i, ...))",
            "relay(width = 10)",
            &["relay(0 dots)", "  h(r0 weight@, o0 width=)"],
        ),
        (
            "relay <- function(...) lapply(1:2, function(i, ...) h(i, ...))",
            "relay(width = 10)",
            &["relay(0 dots)"],
        ),
        (
            "relay <- function(x) function(...) h(...)",
            "relay(width = 10)",
            &["relay(0 unused) rejected"],
        ),
        // Captured code.
        (
            "relay <- function(...) quote(h(...))",
            "relay(width = 10)",
            &["relay(0 dots)"],
        ),
        (
            "relay <- function(...) bquote(h(.(h(...))))",
            "relay(width = 10)",
            &["relay(0 dots)", "  h(o0 width=)"],
        ),
        // The binding of `...` isn't certain. Neither the escape nor the
        // assigned name has definite evidence.
        (
            r"relay <- function(...) h(`\x2e..`)",
            "relay(width = 10)",
            &[r"  h(`\x2e..`): [DotsBinding]", "relay(0 dots)"],
        ),
        (
            "relay <- function(...) { if (k) `...` <- 1; h(...) }",
            "relay(width = 10)",
            &["  h(...): [DotsBinding]", "relay(0 dots)"],
        ),
        (
            "relay <- function(...) { `...` <- 1; h(...) }",
            "relay(width = 10)",
            &["relay(0 dots)"],
        ),
        // The input of a native pipe is one of the supplied arguments.
        (
            "relay <- function(...) 1 |> h(...)",
            "relay(width = 10)",
            &[
                "relay(0 dots)",
                "  h(r0 weight@, o0 width=)",
                "route: relay -> h",
            ],
        ),
        (
            "relay <- function(...) 1 |> h(3, width = _, ...)",
            "relay(weight = 10)",
            &[
                "relay(0 dots)",
                "  h(r0 dots, r1 width=, o0 weight=)",
                "route: relay -> h",
            ],
        ),
        ("relay <- function(...) ... |> h()", "relay(width = 10)", &[
            "relay(0 dots)",
            "  h(o0 width=)",
            "route: relay -> h",
        ]),
        // R ignores the name on `...`.
        (
            "relay <- function(...) ... |> h(3, width = _)",
            "relay(weight = 10)",
            &[
                "relay(0 dots)",
                "  h(r0 width@, o0 weight=)",
                "route: relay -> h",
            ],
        ),
        ("relay <- function(...) ... |> h(...)", "relay(5)", &[
            "relay(0 dots)",
            "  h(o0 width@, o0 weight@)",
        ]),
        (
            "relay <- function(...) h(...)",
            "0 |> relay(width = 10)",
            &[
                "relay(0 dots, 1 dots)",
                "  h(o0 weight@, o1 width=)",
                "route: relay -> h",
            ],
        ),
        (
            "relay <- function(x, ...) x |> h(...)",
            "0 |> relay(5, width = _)",
            &[
                "relay(0 x@, 1 dots)",
                "  h(r0 weight@, o1 width=)",
                "route: relay -> h",
            ],
        ),
        // Oak can't place this input.
        (
            "relay <- function(...) 1 %>% h(...)",
            "relay(width = 10)",
            &["  h(...): [ImplicitInput]", "relay(0 dots)"],
        ),
        (
            "relay <- function(...) h(...)",
            "0 %>% relay(width = 10)",
            &["outer: [ImplicitInput]"],
        ),
        (
            "relay <- function(...) 1 |> h(_, ...)",
            "relay(width = 10)",
            &["  h(_, ...): [ImplicitInput]", "relay(0 dots)"],
        ),
        (
            "relay <- function(...) h(...) <- 1",
            "relay(width = 10)",
            &["  h(...): [Callee, ImplicitInput]", "relay(0 dots)"],
        ),
        (
            "relay <- function(...) h(...)",
            "relay(width = 10) <- 1",
            &["outer: [Callee, ImplicitInput]"],
        ),
        // `h(x)[1] <- v` calls `h()` before `h<-`.
        (
            "relay <- function(...) h(...)",
            "relay(x, width = 10)[1] <- 1",
            &[
                "outer: [Callee]",
                "relay(0 dots, 1 dots)",
                "  h(o0 weight@, o1 width=)",
            ],
        ),
        (
            "relay <- function(x, ...) names(h(x, ...)) <- 1",
            "relay(2, width = 10)",
            &[
                "  h(x, ...): [Callee]",
                "relay(0 x@, 1 dots)",
                "  h(r0 weight@, o1 width=)",
            ],
        ),
        // R drops the first operand's name. Otherwise `w` would match both
        // `what` and `where`, and the second call would supply `tag` twice.
        (
            "relay <- function(what, where, ...) h(...)",
            "relay(w = x, width = 10)[1] <- 1",
            &[
                "outer: [Callee]",
                "relay(0 what@, 1 dots)",
                "  h(o1 width=)",
            ],
        ),
        (
            "relay <- function(tag, ...) h(...)",
            "relay(tag = x, tag = 5, width = 10)[1] <- 1",
            &[
                "outer: [Callee]",
                "relay(0 dots, 1 tag=, 2 dots)",
                "  h(o0 weight@, o2 width=)",
            ],
        ),
        (
            "relay <- function(x, ...) h(w = x, weight = 3, ...)[1] <- 1",
            "relay(2, width = 10)",
            &[
                "  h(w = x, weight = 3, ...): [Callee]",
                "relay(0 x@, 1 dots)",
                "  h(r0 dots, r1 weight=, o1 width=)",
            ],
        ),
        // The interpreter rejects an assignment that modifies `...` before it
        // calls `h()`.
        (
            "relay <- function(...) h(...)[1] <- 1",
            "relay(width = 10)",
            &["  h(...): [Callee, ImplicitInput]", "relay(0 dots)"],
        ),
        // The operator is called by name, so `h()` may be an ordinary call.
        (
            "relay <- function(x, ...) `<-`(h(x, ...), 1)",
            "relay(2, width = 10)",
            &["  h(x, ...): [PossibleReplacement]", "relay(0 x@, 1 dots)"],
        ),
        (
            "relay <- function(...) h(...)",
            "relay(x, width = 10) |> base::`<-`(1)",
            &["outer: [PossibleReplacement]"],
        ),
        // The index of an assignment is an ordinary call.
        (
            "relay <- function(x, ...) x[h(...)] <- 1",
            "relay(2, width = 10)",
            &["relay(0 x@, 1 dots)", "  h(o1 width=)"],
        ),
        // `return()` ignores argument names, and R rejects `...` there.
        (
            "r <- return; relay <- function(...) r(...)",
            "relay(width = 10)",
            &["  r(...): [Callee]", "relay(0 dots)"],
        ),
        (
            "r <- if (k) return else h; relay <- function(...) r(...)",
            "relay(width = 10)",
            &["  r(...): [Callee]", "relay(0 dots)", "  h(o0 width=)"],
        ),
        ("r <- if (k) return else h", "r(width = 10)", &[
            "outer: [Callee]",
            "h(0 width=)",
        ]),
        // `quote(...)` returns the symbol `...` without expanding it. Oak
        // incorrectly matches the forwarded arguments to `quote()`.
        ("relay <- function(...) quote(...)", "relay(width = 10)", &[
            "  quote(...): [Callee]",
            "relay(0 dots)",
            "  shipped quote(o0 unused) rejected",
        ]),
        // Unreadable names.
        (
            "relay <- function(...) h(...)",
            r"relay(`\x77idth` = 10)",
            &["outer: [UnreadableArguments]"],
        ),
        (
            r"relay <- function(...) h(`\x77idth` = 1, ...)",
            "relay(10)",
            &[
                r"  h(`\x77idth` = 1, ...): [UnreadableArguments]",
                "relay(0 dots)",
            ],
        ),
        // Parameters that Oak can't read. Oak stops reading at an unfinished
        // default, so it doesn't list the `...` after it.
        (
            "relay <- function(dummy = , ...) h(...)",
            "relay(width = 10)",
            &["outer: [Signature]"],
        ),
        ("relay <- function(..., 1) h(...)", "relay(width = 10)", &[
            "outer: [Signature]",
        ]),
        // R reads the parameter as `width`, so `h()` doesn't get the argument.
        (
            r"relay <- function(`\x77idth` = 1, ...) h(...)",
            "relay(width = 10)",
            &["outer: [Signature]"],
        ),
        (
            "g <- function(x, 1) x; relay <- function(...) g(...)",
            "relay(5, width = 10)",
            &["  g(...): [Signature]", "relay(0 dots, 1 dots)"],
        ),
        (
            r"g <- function(`\x77idth`) 1; r <- if (k) h else g; relay <- function(...) r(...)",
            "relay(width = 10)",
            &[
                "  r(...): [Callee, Signature]",
                "relay(0 dots)",
                "  h(o0 width=)",
            ],
        ),
        // An outer splice.
        (
            "relay <- function(...) h(...); user <- function(...) relay(width = 1, ...)",
            "relay(width = 1, ...)",
            &[
                "outer: [ForwardedDots]",
                "relay(0 dots, 1 dots)",
                "  h(o0 width=, o1 dots)",
            ],
        ),
        // Rejected matches.
        (
            "relay <- function(...) h(...)",
            "relay(width = 1, width = 2)",
            &[
                "relay(0 dots, 1 dots)",
                "  h(o0 width=, o1 duplicate) rejected",
            ],
        ),
        (
            "relay <- function(size, ...) h(...)",
            "relay(size = 1, size = 2, width = 3)",
            &["relay(0 size=, 1 duplicate, 2 dots) rejected"],
        ),
        // Recursion stops at the first wrapper.
        (
            "relay <- function(...) relay(1, ...)",
            "relay(width = 10)",
            &["relay(0 dots)", "  relay(r0 dots, o0 dots)"],
        ),
        // The same source twice.
        ("relay <- function(...) h(..., ...)", "relay(5)", &[
            "relay(0 dots)",
            "  h(o0 width@, o0 weight@)",
        ]),
    ];
    for (relay, call, expected) in cases {
        let source = format!("{H}other <- function(width = 8, ...) width\n{relay}\n{call}");
        assert_eq!(
            (
                relay,
                answer(
                    &source,
                    call.trim_start_matches("0 |> ")
                        .trim_start_matches("0 %>% ")
                        .trim_end_matches("[1] <- 1")
                        .trim_end_matches(" <- 1")
                        .trim_end_matches(" |> base::`<-`(1)")
                )
            ),
            (relay, lines(expected))
        );
    }
}

/// An outer call with a `...` of its own keeps the matches that hold whatever
/// that `...` contains. Each row gives the parameters of the wrapper, whose
/// body is `h(...)`, and the written arguments of the outer call.
#[test]
fn test_outer_splice_keeps_certain_matches() {
    let cases: &[(&str, &str, &[&str])] = &[
        ("...", "...", &["relay(0 dots)", "  h(o0 dots)"]),
        ("...", "width = 10, ...", &[
            "relay(0 dots, 1 dots)",
            "  h(o0 width=, o1 dots)",
        ]),
        ("...", "..., width = 10", &[
            "relay(0 dots, 1 dots)",
            "  h(o0 dots, o1 width=)",
        ]),
        // If the dots contain `width`, `w` matches `weight`, and the reverse.
        // `wid` can match only `width`, so it goes to the `...` of `h()` if the
        // dots contain `width`.
        ("...", "w = 10, ...", &[
            "relay(0 dots, 1 dots)",
            "  h(o0 unknown, o1 dots)",
        ]),
        ("...", "wid = 10, ...", &[
            "relay(0 dots, 1 dots)",
            "  h(o0 unknown, o1 dots)",
        ]),
        ("...", "size = 10, ...", &[
            "relay(0 dots, 1 dots)",
            "  h(o0 dots, o1 dots)",
        ]),
        ("...", "5, ...", &[
            "relay(0 unknown, 1 dots)",
            "  h(o1 dots)",
        ]),
        // `relay()` keeps `width` unless the hidden arguments name `widths`.
        ("widths = 0, ...", "width = 10, ...", &[
            "relay(0 unknown, 1 dots)",
            "  h(o1 dots)",
        ]),
        ("widths = 0, ...", "width = 10, widths = 5, ...", &[
            "relay(0 dots, 1 widths=, 2 dots)",
            "  h(o0 width=, o2 dots)",
        ]),
        ("..., widths = 0", "width = 10, ...", &[
            "relay(0 dots, 1 dots)",
            "  h(o0 width=, o1 dots)",
        ]),
        // Rejected whatever the `...` contains.
        ("...", "width = 1, width = 2, ...", &[
            "relay(0 dots, 1 dots, 2 dots)",
            "  h(o0 width=, o1 duplicate, o2 dots) rejected",
        ]),
        ("size, ...", "size = 1, size = 2, width = 3, ...", &[
            "relay(0 size=, 1 duplicate, 2 dots, 3 dots) rejected",
        ]),
    ];
    for (formals, arguments, expected) in cases {
        let source = format!(
            "{H}relay <- function({formals}) h(...)\nuser <- function(...) relay({arguments})"
        );
        let mut expected = lines(expected);
        expected.insert(0, "outer: [ForwardedDots]".to_string());
        assert_eq!(
            (formals, arguments, answer(&source, "relay(")),
            (formals, arguments, expected)
        );
    }
}

/// A shipped declaration and the source functions it may stand for are
/// receivers, but neither makes the route complete.
#[test]
fn test_shipped_declarations() {
    let source = "relay <- function(...) lapply(1:2, ...)\nrelay(width = 10)\nc(1)";
    let mut db = OakDatabase::new();
    let base = [(
        "base.R",
        "lapply <- function(X, FUN, ...) NULL\nc <- function(...) NULL",
    )];
    install_package(&mut db, "base", None, &base);
    let file = upsert(&mut db, "test.R", source);
    assert_eq!(
        answer_in(&db, file, "relay("),
        lines(&[
            "  lapply(1:2, ...): [Callee]",
            "relay(0 dots)",
            "  shipped lapply(r0 X@, o0 dots)"
        ])
    );

    // The body of this declaration contains `Combine(...)`, which isn't a call
    // that `c()` makes.
    assert_eq!(
        answer_in(&db, file, "c("),
        lines(&["outer: [Callee]", "shipped c(0 dots)"])
    );

    // In a copy of withr, `withr:::defer` has the type of the shipped
    // declaration but runs the function that `R/defer.R` defines.
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "withr", &[
        ("defer.R", "defer <- function(width, ...) other(...)"),
        ("other.R", "other <- function(height, ...) height"),
        (
            "user.R",
            "relay <- function(...) withr:::defer(...)
relay(width = 10)
user <- function() withr:::defer(w = 1, height = 2)",
        ),
    ]);
    assert_eq!(
        answer_in(&db, files[2], "relay("),
        lines(&[
            "  withr:::defer(...): [Callee]",
            "relay(0 dots)",
            "  shipped defer(o0 unused) rejected",
            "  defer(o0 width=)",
        ])
    );
    assert_eq!(
        answer_in(&db, files[2], "withr:::defer(w"),
        lines(&[
            "outer: [Callee]",
            "shipped defer(0 unused, 1 unused) rejected",
            "defer(0 width~, 1 dots)",
            "  other(o1 height=)",
        ])
    );
}

/// Every row is `relay(width = 10)` or a call close to it. The first rows have
/// a complete route. Each of the others breaks one of its conditions.
#[test]
fn test_complete_route() {
    let complete = [
        ("relay <- function(...) h(...)", "relay(width = 10)"),
        (
            "relay <- function(...) { h(...) }",
            "relay(w = 1, weight = 2)",
        ),
        ("relay <- function(...) h(`...`)", "relay()"),
        (
            "relay <- function(x, y = -1, z = x, ...) h(TRUE, wei = x, NULL, 'a', ...)",
            "relay(1)",
        ),
        ("relay <- function(..., x = 1) h(junk = ...)", "relay(, 1)"),
        (
            "relay <- function(...) { h(...) }; alias <- relay",
            "alias(1)",
        ),
        ("relay <- function(...) h(...)", "1 |> relay()"),
        ("relay <- function(...) h(...)", "1 |> relay(2, width = _)"),
        ("relay <- function(...) 1 |> h(...)", "relay(1)"),
        ("relay <- function(...) { ... |> h(3) }", "relay(1)"),
        ("relay <- function(...) ... |> h(3, width = _)", "relay(1)"),
        ("relay <- function(`_`, ...) `_` |> h(...)", "2 |> relay(1)"),
    ];
    let incomplete = [
        // The outer head.
        (
            "relay <- if (k) function(...) h(...) else unknown",
            "relay(1)",
        ),
        (
            "other <- function(...) h(...); relay <- if (k) function(...) h(...) else other",
            "relay(1)",
        ),
        ("relay <- function(...) h(...)", "unknown(1)"),
        // The outer call.
        ("relay <- function(...) h(...)", "1 %>% relay()"),
        ("relay <- function(...) h(...)", "1 |> relay(_)"),
        (
            "relay <- function(...) h(...)",
            "1 |> relay() |> names() <- 1",
        ),
        ("relay <- function(...) h(...)", "relay(x) <- 1"),
        ("relay <- function(...) h(...)", "relay(x)[1] <- 1"),
        ("relay <- function(...) h(...)", "names(relay(x)) <- 1"),
        ("relay <- function(...) h(...)", "`<-`(relay(x), 1)"),
        ("relay <- function(...) h(...)", r"relay(`\x77idth` = 1)"),
        ("relay <- function(...) h(...)", "function(...) relay(...)"),
        // The body.
        ("relay <- function(...) { 1; h(...) }", "relay(1)"),
        ("relay <- function(...) { h(...); list(...) }", "relay(1)"),
        ("relay <- function(...) { h(...); 1 }", "relay(1)"),
        ("relay <- function(...) (h(...))", "relay(1)"),
        ("relay <- function(...) c(h(...))", "relay(1)"),
        ("relay <- function(...) if (k) h(...)", "relay(1)"),
        ("relay <- function(...) function() h(...)", "relay(1)"),
        ("relay <- function(...) on.exit(h(...))", "relay(1)"),
        ("relay <- function(...) local(h(...))", "relay(1)"),
        ("relay <- function(...) h(..., ...)", "relay()"),
        ("relay <- function(...) h(1)", "relay(1)"),
        // The call to the receiver.
        ("relay <- function(...) 1 %>% h(...)", "relay(1)"),
        ("relay <- function(...) 1 |> h(_, ...)", "relay(1)"),
        ("relay <- function(...) list(1) |> h(...)", "relay(1)"),
        ("relay <- function(...) ..1 |> h(...)", "relay(1)"),
        ("relay <- function(...) ... |> h(...)", "relay()"),
        ("relay <- function(...) ... |> h() |> print()", "relay(1)"),
        ("relay <- function(...) (... |> h())", "relay(1)"),
        ("relay <- function(...) h(...) <- 1", "relay(1)"),
        ("relay <- function(x, ...) h(x, ...)[1] <- 1", "relay(1)"),
        ("relay <- function(x, ...) `<-`(h(x, ...), 1)", "relay(1)"),
        ("relay <- function(...) (h)(...)", "relay(1)"),
        ("relay <- function(...) 'h'(...)", "relay(1)"),
        (r"relay <- function(...) h(`\x2e..`)", "relay(1)"),
        (r"relay <- function(...) h(`\x77idth` = 1, ...)", "relay()"),
        ("relay <- function(...) relay(...)", "relay(1)"),
        ("relay <- function(...) unknown(...)", "relay(1)"),
        ("relay <- function(h, ...) h(...)", "relay(1, 2)"),
        ("relay <- function(h = 1, ...) h(...)", "relay()"),
        (
            "other <- function(...) 1; r <- if (k) h else other; relay <- function(...) r(...)",
            "relay(1)",
        ),
        // The operands.
        ("relay <- function(...) h(..1, ...)", "relay(1)"),
        ("relay <- function(...) h(`..1`, ...)", "relay(1)"),
        (r"relay <- function(...) h(`\x2e.1`, ...)", "relay(1)"),
        ("relay <- function(...) h(...names(), ...)", "relay(1)"),
        ("relay <- function(...) h(match.call(), ...)", "relay(1)"),
        ("relay <- function(...) h((...), ...)", "relay(1)"),
        ("relay <- function(...) h(, ...)", "relay(1)"),
        ("relay <- function(x = ..1, ...) h(x, ...)", "relay(1)"),
        ("relay <- function(x = `...`, ...) h(x, ...)", "relay(1)"),
        ("relay <- function(x = nargs(), ...) h(x, ...)", "relay(1)"),
        // The signatures and matches.
        (r"relay <- function(`\x77idth` = 1, ...) h(...)", "relay()"),
        (
            r"g <- function(`\x77idth` = 1, ...) 1; relay <- function(...) g(...)",
            "relay()",
        ),
        (
            "g <- function(x) 1; relay <- function(...) g(...)",
            "relay(1, 2)",
        ),
        ("relay <- function(x, ...) h(...)", "relay(x = 1, x = 2)"),
    ];
    let rows = complete
        .map(|row| (row, true))
        .into_iter()
        .chain(incomplete.map(|row| (row, false)));
    for ((relay, call), expected) in rows {
        let source = format!("{H}{relay}\n{call}");
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &source);
        let start = ["relay(", "alias(", "unknown("]
            .into_iter()
            .find(|start| call.contains(start))
            .unwrap();
        let (scope, outer) = call_at(&db, file, start);
        let lookup = CallLookup::new(&db);
        let answer = lookup.resolve(scope, &outer);
        assert_eq!(
            (relay, call, answer.complete_route().is_some()),
            (relay, call, expected)
        );
    }
}

/// The user may still be writing the rest of the body.
#[test]
fn test_unclosed_body_has_no_complete_route() {
    let source = format!("{H}user <- function() relay(1)\nrelay <- function(...) {{ h(...)");
    assert_eq!(
        answer(&source, "relay("),
        lines(&["relay(0 dots)", "  h(o0 width@)"])
    );
}

#[test]
fn test_matches_with_a_substitution() {
    let source = format!(
        "{H}relay <- function(size = 9, ...) h(w = 3, ...)\nrelay(width = 10)\nrelay(weight = 20)"
    );
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", &source);
    let lookup = CallLookup::new(&db);
    let resolve = |text: &str| {
        let (scope, call) = call_at(&db, file, text);
        lookup.resolve(scope, &call)
    };

    let answer = resolve("relay(width");
    let written = lines(&["relay(0 dots)", "  h(r0 weight~, o0 width=)"]);
    assert_eq!(shown_matches(&db, answer.matches(), None), written);
    let Some(route) = answer.complete_route() else {
        panic!("no route");
    };
    let h = route.receiver();
    let renamed = h.signature(&db).with_formal_name(0, "size").unwrap();
    let signature = Some((h, &renamed));
    let changed = |change| {
        let change: Substitution = change;
        shown_matches(&db, &changed_matches(&answer, change), change.signature)
    };

    // The signature alone.
    assert_eq!(
        changed(Substitution {
            names: &[],
            signature
        }),
        lines(&["relay(0 dots)", "  h(r0 weight~, o0 dots)"])
    );
    // The wrapper takes the new name for itself, so it isn't passed on.
    assert_eq!(
        changed(Substitution {
            names: &[(0, "size")],
            signature
        }),
        lines(&["relay(0 size=)", "  h(r0 weight~)"])
    );
    // A name for an argument that doesn't exist.
    assert_eq!(
        changed(Substitution {
            names: &[(1, "size")],
            signature: None
        }),
        written
    );

    // The same `w = 3` supplies another parameter in another call.
    let answer = resolve("relay(weight");
    assert_eq!(
        shown_matches(&db, answer.matches(), None),
        lines(&["relay(0 dots)", "  h(r0 width~, o0 weight=)"])
    );

    // A renamed formal of the wrapper.
    let wrapper = route.wrapper();
    let renamed = wrapper
        .signature(&db)
        .with_formal_name(0, "weight")
        .unwrap();
    let signature = Some((wrapper, &renamed));
    assert_eq!(
        shown_matches(
            &db,
            &changed_matches(&answer, Substitution {
                names: &[],
                signature
            }),
            signature
        ),
        lines(&["relay(0 weight=)", "  h(r0 ambiguous) rejected"])
    );
}

/// Rename the first receiver's first parameter and the outer arguments at
/// `renamed` to `size`. Show whether each callee rejects the call before
/// and after the change, then each receiver and its argument matches.
fn compared(source: &str, outer: &str, renamed: &[usize]) -> Vec<String> {
    compared_in(source, outer, renamed, false)
}

/// Like [`compared()`], in the open view if `open`.
fn compared_in(source: &str, outer: &str, renamed: &[usize], open: bool) -> Vec<String> {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);
    let (scope, call) = call_at(&db, file, outer);
    let lookup = CallLookup::new(&db);
    let answer = lookup.resolve(scope, &call);
    let Some(&changed) = answer.sites().find_map(|site| site.receivers().first()) else {
        panic!("no receiver");
    };
    let signature = changed.signature(&db).with_formal_name(0, "size").unwrap();
    let names: Vec<_> = renamed.iter().map(|&index| (index, "size")).collect();
    let change = Substitution {
        names: &names,
        signature: Some((changed, &signature)),
    };
    let comparison = answer.compare(change);
    let callees = match open {
        true => comparison.with_open_dots(),
        false => comparison.for_every_expansion(),
    };
    let mut lines = Vec::new();
    for callee in callees {
        let rejected = [callee.before, &callee.after].map(|side| side.arguments.is_rejected());
        lines.push(format!(
            "{}: rejected {rejected:?}",
            name(&db, callee.before.callee)
        ));
        for receiver in callee.receivers() {
            lines.push(format!("  {}", name(&db, receiver.receiver)));
            for argument in receiver.arguments() {
                let source = match argument.source {
                    ArgumentSource::Outer(index) => format!("o{index}"),
                    ArgumentSource::Receiver(index) => format!("r{index}"),
                };
                let side = |matched: Option<ArgumentMatch>| match matched {
                    None => "absent".to_string(),
                    Some(ArgumentMatch::Formal { index, .. }) => format!("#{index}"),
                    Some(matched) => format!("{matched:?}"),
                };
                let [before, after] = [argument.before, argument.after].map(side);
                lines.push(format!("    {source} {before} -> {after}"));
            }
        }
    }
    lines
}

#[test]
fn test_comparison_pairs_the_arguments_by_source() {
    let compared = |relay: &str, outer: &str, renamed: &[usize]| {
        let source = format!("{H}{relay}\n{outer}");
        compared(&source, "relay(", renamed)
    };
    assert_eq!(
        compared("relay <- function(...) h(3, ...)", "relay(width = 10)", &[]),
        lines(&[
            "relay: rejected [false, false]",
            "  h",
            "    r0 #1 -> #0",
            "    o0 #0 -> Dots",
        ])
    );
    // `size` matches the wrapper's parameter exactly, so neither splice gets it.
    assert_eq!(
        compared(
            "relay <- function(size, ...) h(..., weight = 3, ...)",
            "relay(width = 10, other = 2)",
            &[0]
        ),
        lines(&[
            "relay: rejected [false, false]",
            "  h",
            "    o0 #0 -> absent",
            "    o1 Dots -> Dots",
            "    r1 #1 -> #1",
            "    o0 Duplicate { index: 0 } -> absent",
            "    o1 Dots -> Dots",
        ])
    );
    // `size` doesn't match the wrapper's parameter, so both splices gain it
    // before the argument that they already had.
    assert_eq!(
        compared(
            "relay <- function(width, ...) h(..., weight = 3, ...)",
            "relay(width = 10, other = 2)",
            &[0]
        ),
        lines(&[
            "relay: rejected [false, false]",
            "  h",
            "    o0 absent -> #0",
            "    o1 Dots -> Dots",
            "    r1 #1 -> #1",
            "    o0 absent -> Duplicate { index: 0 }",
            "    o1 Dots -> Dots",
        ])
    );
    // Both arguments name `size` after the rename.
    assert_eq!(
        compared(
            "relay <- function(size, ...) h(...)",
            "relay(size = 1, width = 10)",
            &[1]
        ),
        lines(&[
            "relay: rejected [false, true]",
            "  h",
            "    o1 #0 -> absent",
        ])
    );
    // Renaming the second `x` removes the duplicate.
    assert_eq!(
        compared(
            "relay <- function(x, ...) h(...)",
            "relay(x = 1, x = 2)",
            &[1]
        ),
        lines(&[
            "relay: rejected [true, false]",
            "  h",
            "    o1 absent -> #0",
        ])
    );
    // The duplicate `x` prevents `relay()` from running in either case.
    assert_eq!(
        compared(
            "relay <- function(x, ...) h(...)",
            "relay(x = 1, x = 2)",
            &[]
        ),
        lines(&["relay: rejected [true, true]"])
    );
}

/// If `relay()` rejects the call on one side, its receivers still appear in
/// source order, without a match on that side. `g()` has an unreadable
/// parameter, so it never appears.
#[test]
fn test_comparison_lists_the_receivers_of_a_rejected_call() {
    let compared = |formals: &str, outer: &str| {
        let source = format!(
            "{H}other <- function(...) 1
g <- function(`\\x77idth` = 1, ...) 1
r <- if (k) other else h
relay <- function({formals}) {{ h(...); g(...); r(3, ...); h(...) }}
{outer}"
        );
        compared(&source, "relay(", &[1])
    };
    // Renaming `width` to `size` gives `relay()` two arguments named `size`.
    assert_eq!(
        compared("size, ...", "relay(size = 1, width = 10)"),
        lines(&[
            "relay: rejected [false, true]",
            "  h",
            "    o1 #0 -> absent",
            "  other",
            "    r0 Dots -> absent",
            "    o1 Dots -> absent",
            "  h",
            "    r0 #1 -> absent",
            "    o1 #0 -> absent",
            "  h",
            "    o1 #0 -> absent",
        ])
    );
    // Renaming the second `x` to `size` removes the duplicate.
    assert_eq!(
        compared("x, ...", "relay(x = 1, x = 10)"),
        lines(&[
            "relay: rejected [true, false]",
            "  h",
            "    o1 absent -> #0",
            "  other",
            "    r0 absent -> Dots",
            "    o1 absent -> Dots",
            "  h",
            "    r0 absent -> #1",
            "    o1 absent -> #0",
            "  h",
            "    o1 absent -> #0",
        ])
    );
}

/// Each row gives the wrapper's parameters and body, the outer call's
/// arguments and the expected open comparison when `h()` renames `width`
/// to `size`.
#[test]
fn test_comparison_with_open_dots() {
    let rows: &[(&str, &str, &str, &[&str])] = &[
        ("...", "h(...)", "width = 1, height = 2, ...", &[
            "relay: rejected [false, false]",
            "  h",
            "    o0 #0 -> Dots",
            "    o1 Dots -> Dots",
            "    o2 Dots -> Dots",
        ]),
        // If `...` supplies `widths` exactly, `relay()` forwards both `w` and
        // `5` to `h()`.
        ("widths, ...", "h(...)", "w = 1, 5, ...", &[
            "relay: rejected [false, false]",
            "  h",
            "    o0 AmbiguousPartial { candidates: 2 } -> #1",
            "    o1 #0 -> #0",
            "    o2 Dots -> Dots",
        ]),
        ("widths, ...", "h(...)", "widths = 1, wid = 2, ...", &[
            "relay: rejected [false, false]",
            "  h",
            "    o1 #0 -> Dots",
            "    o2 Dots -> Dots",
        ]),
        // Both splices include `w`, but `weight = 3` appears only once.
        ("widths, ...", "h(..., weight = 3, ...)", "w = 1, ...", &[
            "relay: rejected [false, false]",
            "  h",
            "    o0 #0 -> Dots",
            "    o1 Dots -> Dots",
            "    r1 #1 -> #1",
            "    o0 Duplicate { index: 0 } -> Dots",
            "    o1 Dots -> Dots",
        ]),
        // `we` takes `weight` on both sides. Only the match of `w` changes.
        ("...", "h(...)", "we = 1, w = 2, ...", &[
            "relay: rejected [false, false]",
            "  h",
            "    o0 #1 -> #1",
            "    o1 AmbiguousPartial { candidates: 2 } -> Duplicate { index: 1 }",
            "    o2 Dots -> Dots",
        ]),
        // `relay()` rejects the call whatever the `...` contains.
        ("x, ...", "h(...)", "x = 1, x = 2, w = 3, ...", &[
            "relay: rejected [true, true]",
        ]),
    ];
    for (formals, body, arguments, expected) in rows {
        let source = format!(
            "{H}relay <- function({formals}) {body}\nuser <- function(...) relay({arguments})"
        );
        assert_eq!(
            (arguments, compared_in(&source, "relay(", &[], true)),
            (arguments, lines(expected))
        );
    }

    // Without an outer `...`, both views are the same.
    for (relay, outer) in [
        (
            "function(widths, ...) h(..., 3)",
            "relay(w = 1, wid = 2, 5)",
        ),
        ("function(...) h(w = 2, ...)", "relay(width = 1)"),
    ] {
        let source = format!("{H}relay <- {relay}\n{outer}");
        assert_eq!(
            compared_in(&source, "relay(", &[0], true),
            compared(&source, "relay(", &[0])
        );
    }

    // `relay()` can forward `s`, but an exact `size` matches its own parameter.
    let source =
        format!("{H}relay <- function(size, ...) h(...)\nuser <- function(...) relay(s = 1, ...)");
    assert_eq!(
        compared_in(&source, "relay(", &[0], true),
        lines(&[
            "relay: rejected [false, false]",
            "  h",
            "    o0 Dots -> absent",
            "    o1 Dots -> Dots",
        ])
    );
}

/// Computing the open view first must not add uncertain arguments to
/// [`CallMatches::matches()`].
#[test]
fn test_open_dots_change_no_certain_match() {
    let source = format!(
        "{H}relay <- function(widths, ...) h(...)
user <- function(...) relay(w = 1, width = 2, x = 3, 4, widths_ = 5, ...)"
    );
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", &source);
    let (scope, call) = call_at(&db, file, "relay(");
    let lookup = CallLookup::new(&db);
    let answer = lookup.resolve(scope, &call);
    let open = answer.compare(Substitution::default()).with_open_dots();
    let [open] = open.as_slice() else {
        panic!("one wrapper");
    };
    let maps = |sides: [&CalleeMatch; 2]| {
        sides.map(|side| shown_matches(&db, std::slice::from_ref(side), None))
    };
    let expected = lines(&[
        "relay(0 unknown, 1 unknown, 2 dots, 3 unknown, 4 dots, 5 dots)",
        "  h(o0 weight~, o1 width=, o2 dots, o3 dots, o4 dots, o5 dots)",
    ]);
    assert_eq!(maps([open.before, &open.after]), [
        expected.clone(),
        expected
    ]);

    assert_eq!(
        shown_matches(&db, answer.matches(), None),
        lines(&[
            "relay(0 unknown, 1 unknown, 2 dots, 3 unknown, 4 dots, 5 dots)",
            "  h(o2 dots, o4 dots, o5 dots)",
        ])
    );
    assert!(answer.complete_route().is_none());
}

/// Both views use the same size estimate. It counts every `w` at every
/// splice, even though [`CallMatches::matches()`] omits them all.
#[test]
fn test_open_dots_have_the_same_limit() {
    let answer = |splices: usize| {
        let splices = vec!["..."; splices].join(", ");
        let arguments = vec!["w = 1"; 1000].join(", ");
        let source = format!(
            "{H}relay <- function(widths, ...) h({splices})
user <- function(...) relay({arguments}, ...)"
        );
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &source);
        let (scope, call) = call_at(&db, file, "relay(");
        let lookup = CallLookup::new(&db);
        let answer = lookup.resolve(scope, &call);
        let too_many = answer.unresolved().contains(&Unresolved::TooManyArguments);
        let supplied = |matches: &[CalleeMatch]| {
            let receivers = matches.iter().flat_map(|callee| &callee.receivers);
            receivers
                .map(|receiver| receiver.sources.len())
                .collect::<Vec<_>>()
        };
        let open = answer.compare(Substitution::default()).with_open_dots();
        let open: Vec<_> = open
            .iter()
            .flat_map(|callee| supplied(std::slice::from_ref(callee.before)))
            .collect();
        (too_many, supplied(answer.matches()), open)
    };
    assert_eq!(answer(1000), (false, vec![1000], vec![1_001_000]));
    assert_eq!(answer(2000), (true, vec![], vec![]));
}

/// The limit on expansions doesn't apply to the match of the written call.
#[test]
fn test_direct_match_after_a_change() {
    let splices = vec!["..."; 2000].join(", ");
    let arguments = vec!["1"; 1000].join(", ");
    let source = format!(
        "{H}relay <- function(width = 1, ...) h({splices})
user <- function(...) relay(w = 1, ...)
relay(w = 1, {arguments})
relay(w = 1) <- 2"
    );
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", &source);
    let lookup = CallLookup::new(&db);
    let first = |text: &str| {
        let (scope, call) = call_at(&db, file, text);
        let answer = lookup.resolve(scope, &call);
        let relay = answer.head();
        let Type::Function(relay) = relay else {
            panic!("no function");
        };
        let signature = relay.signature(&db).with_formal_name(0, "size").unwrap();
        let change = Substitution {
            names: &[],
            signature: Some((relay, &signature)),
        };
        let direct = answer.match_with_empty_dots(relay)?;
        let names = &[(0, "size")];
        let edited = direct.after(Substitution { names, ..change });
        assert_eq!(edited, direct.arguments.with_exact_match(0));
        let after = direct.after(change);
        let compared: Vec<_> = ComparedArgument::in_outer_call(&direct.arguments, &after).collect();
        assert_eq!(compared.len(), direct.arguments.arguments().len());
        Some(compared[0])
    };
    let changed = Some(ComparedArgument {
        source: ArgumentSource::Outer(0),
        before: Some(ArgumentMatch::Formal {
            index: 0,
            kind: MatchKind::Partial,
        }),
        after: Some(ArgumentMatch::Dots),
    });
    assert_eq!(first("relay(w = 1, ...)"), changed);
    assert_eq!(first("relay(w = 1, 1"), changed);
    // Only `relay<-` runs.
    assert_eq!(first("relay(w = 1)"), None);
}

/// With `Unresolved::PossibleReplacement`, `possible_match()` can return
/// one entry per argument in `possible_arguments()`, including `...`.
/// `matches()` returns no matches and `match_with_empty_dots()` returns
/// `None`.
#[test]
fn test_possible_match_of_an_assignment_target() {
    let source = format!(
        "{H}relay <- function(x, widths = 0, ...) h(...)
unreadable <- function(`\\x77idth` = 1, ...) h(...)
other <- function(x, widths = 0, ...) h(...)
other(1)
user <- function(...) {{
  `<-`(relay(z, w = 1, size = 2, x = 3, ...), 1)
  `<-`(unreadable(w = 1), 1)
  `<-`(relay(`\\x77` = 1), 1)
  relay(w = 1)
  relay(w = 2) <- 1
  relay(w = 3)[1] <- 1
}}"
    );
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", &source);
    let resolve = |text: &str| {
        let (scope, call) = call_at(&db, file, text);
        CallLookup::new(&db).resolve(scope, &call)
    };
    let function = |text: &str| match resolve(text).head() {
        Type::Function(function) => function,
        _ => panic!("no function"),
    };
    // Look up the function separately so we can try one the call can't run.
    let possible = |text: &str, callee: &str| {
        let answer = resolve(text);
        let function = function(callee);
        let sources = answer.possible_arguments().map(|arguments| {
            assert!(answer.arguments().is_none());
            assert!(answer.matches().is_empty());
            assert!(answer.match_with_empty_dots(function).is_none());
            let source = |argument: &SuppliedArgument| match argument {
                SuppliedArgument::Named { name, .. } => format!("{name}:"),
                SuppliedArgument::Positional => "_:".to_string(),
                SuppliedArgument::ForwardedDots => "...:".to_string(),
                _ => panic!("unexpected argument"),
            };
            arguments.supplied().iter().map(source).collect::<Vec<_>>()
        });
        let shown = answer.possible_match(function).map(|matched| {
            let sources = sources.as_ref().unwrap();
            shown_map("", function.signature(&db), &matched, sources)
        });
        (sources.is_some(), shown)
    };

    let matched = "(_: unknown, w: unknown, size: dots, x: x=, ...: dots)";
    assert_eq!(
        possible("relay(z,", "relay("),
        (true, Some(matched.to_string()))
    );
    // This call doesn't run `other()`.
    assert_eq!(possible("relay(z,", "other("), (true, None));
    // Oak can't read the parameters of `unreadable()`.
    assert_eq!(possible("unreadable(", "unreadable("), (true, None));
    // Oak can't read the name of the argument.
    assert_eq!(possible("relay(`", "relay("), (false, None));
    // An ordinary call, a setter alone, and a getter followed by a setter.
    assert_eq!(possible("relay(w = 1", "relay("), (false, None));
    assert_eq!(possible("relay(w = 2", "relay("), (false, None));
    assert_eq!(possible("relay(w = 3", "relay("), (false, None));
}

/// A backslash in a substituted name is a character of the name, so its function
/// stays in the answer, at the same place. A substitute doesn't add `g()`, whose
/// original signature is unreadable.
#[test]
fn test_a_substituted_name_can_contain_a_backslash() {
    let source = format!(
        "{H}other <- function(width = 8, ...) width
g <- function(`\\x77idth` = 1, ...) 1
relay <- function(size = 9, ...) c(h(...), other(...), g(...))
relay(width = 10)"
    );
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", &source);
    let (scope, call) = call_at(&db, file, "relay(");
    let lookup = CallLookup::new(&db);
    let answer = lookup.resolve(scope, &call);

    let [outer] = answer.matches() else {
        panic!("one wrapper");
    };
    let functions: Vec<FunctionId> = answer
        .sites()
        .flat_map(|site| site.receivers().to_vec())
        .collect();
    let [h, other, g] = functions.as_slice() else {
        panic!("three receivers");
    };
    let changed = |function, new_name: &str| {
        let function: FunctionId = function;
        let renamed = function
            .signature(&db)
            .with_formal_name(0, new_name)
            .unwrap();
        let signature = Some((function, &renamed));
        let names = &[(0, new_name)];
        let changed = |names| {
            let change = Substitution { names, signature };
            shown_matches(&db, &changed_matches(&answer, change), signature)
        };
        (changed(&[]), changed(names))
    };

    let new_name = r"a\n";
    assert_eq!(
        changed(*h, new_name),
        (
            lines(&["relay(0 dots)", "  h(o0 dots)", "  other(o0 width=)"]),
            lines(&["relay(0 dots)", r"  h(o0 a\n=)", "  other(o0 dots)"]),
        )
    );
    assert_eq!(
        changed(*other, new_name),
        (
            lines(&["relay(0 dots)", "  h(o0 width=)", "  other(o0 dots)"]),
            lines(&["relay(0 dots)", "  h(o0 dots)", r"  other(o0 a\n=)"]),
        )
    );
    assert_eq!(
        changed(outer.callee, new_name),
        (
            lines(&["relay(0 dots)", "  h(o0 width=)", "  other(o0 width=)"]),
            lines(&[r"relay(0 a\n=)", "  h()", "  other()"]),
        )
    );
    // A readable substitute doesn't make `g()` readable.
    assert_eq!(
        changed(*g, "width").0,
        lines(&["relay(0 dots)", "  h(o0 width=)", "  other(o0 width=)"])
    );
}

/// With 1,000 outer arguments, 600 splices for one receiver stay below the
/// limit. Two sites or two receivers exceed it together. A site without a known
/// receiver has nothing to match, so it doesn't count.
#[test]
fn test_huge_expansions_are_unresolved() {
    let splices = |count: usize| vec!["..."; count].join(", ");
    let (half, over) = (splices(600), splices(2000));
    let arguments = vec!["1"; 1000].join(", ");
    let answer = |body: &str| {
        let source = format!(
            "{H}other <- function(...) 1
r <- if (k) h else other
relay <- function(...) {body}
relay({arguments})"
        );
        answer(&source, "relay(")
    };
    let too_many = lines(&["outer: [TooManyArguments]"]);
    assert_eq!(answer(&format!("h({over})")), too_many);
    assert_eq!(answer(&format!("c(h({half}), h({half}))")), too_many);
    let union = answer(&format!("r({half})"));
    assert_eq!(union[0], "outer: [TooManyArguments]");
    assert!(union[1].ends_with("[Callee]"));
    assert_eq!(union.len(), 2);

    let unknown = answer(&format!("unknown({over})"));
    assert!(unknown[0].ends_with("[Callee]"));
    assert!(unknown[1].starts_with("relay(0 dots, 1 dots,"));
    assert_eq!(unknown.len(), 2);
    let mixed = answer(&format!("c(h(...), unknown({over}))"));
    assert!(mixed[0].ends_with("[Callee]"));
    assert!(mixed[1].starts_with("relay(0 dots, 1 dots,"));
    assert!(mixed[2].starts_with("  h(o0 width@, o1 weight@, o2 dots,"));
    assert_eq!(mixed.len(), 3);
}

/// Each match with `g()` needs an entry for each of its 1,000 parameters, even
/// if the call supplies nothing. The limit is 1,048,576 entries.
#[test]
fn test_huge_signatures_are_unresolved() {
    let formals: Vec<String> = (0..1000).map(|index| format!("x{index}")).collect();
    let formals = formals.join(", ");
    let unresolved_sites = |site: &str, receiver: &str, wrapper: &str, calls, call: &str| {
        let calls = vec![site; calls].join("; ");
        let source = format!("g <- {receiver}\nrelay <- function({wrapper}) {{ {calls} }}\n{call}")
            .replace("FORMALS", &formals);
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &source);
        let (scope, call) = call_at(&db, file, "relay(");
        let lookup = CallLookup::new(&db);
        let answer = lookup.resolve(scope, &call);
        assert_eq!(answer.matches().is_empty(), !answer.unresolved().is_empty());
        answer.unresolved().to_vec()
    };
    let unresolved = |receiver: &str, wrapper: &str, calls: usize, call: &str| {
        unresolved_sites("g(...)", receiver, wrapper, calls, call)
    };
    let too_many = [Unresolved::TooManyArguments];
    let one = "function(FORMALS) 1";
    assert_eq!(unresolved(one, "...", 1047, "relay()"), []);
    assert_eq!(unresolved(one, "...", 1048, "relay()"), too_many);
    // Passing `1` adds an argument entry to the wrapper's match and to every
    // match with `g()`.
    assert_eq!(unresolved(one, "...", 1046, "relay(1)"), []);
    assert_eq!(unresolved(one, "...", 1047, "relay(1)"), too_many);
    // A pipe into `relay()` adds an entry to both matches. A pipe into
    // `g()` adds one only to each receiver's match.
    assert_eq!(unresolved(one, "...", 1046, "1 |> relay()"), []);
    assert_eq!(unresolved(one, "...", 1047, "1 |> relay()"), too_many);
    let piped = |calls| unresolved_sites("1 |> g(...)", one, "...", calls, "relay()");
    assert_eq!(piped(1046), []);
    assert_eq!(piped(1047), too_many);
    // The parameters of the wrapper count too.
    assert_eq!(unresolved(one, "..., FORMALS", 1047, "relay()"), too_many);

    let two = "if (k) function(FORMALS) 1 else function(FORMALS) 2";
    assert_eq!(unresolved(two, "...", 523, "relay()"), []);
    assert_eq!(unresolved(two, "...", 524, "relay()"), too_many);
    assert_eq!(unresolved("unknown", "...", 1048, "relay()"), []);
}

/// Each named argument makes a pair with each parameter. The limit is 16,777,216
/// pairs. These calls stay far below the limit on entries that
/// [`test_huge_signatures_are_unresolved()`] checks. `g()` has 1,000 parameters,
/// so 16,777 named arguments fit and 16,778 don't.
#[test]
fn test_many_names_and_parameters_are_unresolved() {
    let formals = |count: usize| {
        let formals: Vec<String> = (0..count).map(|index| format!("x{index}")).collect();
        formals.join(", ")
    };
    let unresolved = |receiver: &str, body: &str, call: &str| {
        let source = format!("g <- {receiver}\nrelay <- function(...) {body}\n{call}");
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &source);
        let (scope, call) = call_at(&db, file, "relay(");
        let lookup = CallLookup::new(&db);
        let answer = lookup.resolve(scope, &call);
        assert_eq!(
            answer.matches().is_empty(),
            answer.unresolved().contains(&Unresolved::TooManyArguments)
        );
        answer.unresolved().to_vec()
    };
    let too_many = [Unresolved::TooManyArguments];
    let list = |argument: &str, count: usize| vec![argument; count].join(", ");
    let one = &format!("function({}) 1", formals(1000));

    // The names of the outer call, once for each splice.
    let outer = |count: usize| format!("relay({})", list("y = 1", count));
    let splices = format!("g({})", list("...", 100));
    assert_eq!(unresolved(one, &splices, &outer(167)), []);
    assert_eq!(unresolved(one, &splices, &outer(168)), too_many);
    // Positional arguments make no pairs.
    let positional = format!("relay({})", list("1", 168));
    assert_eq!(unresolved(one, &splices, &positional), []);

    // 128 names, 128 splices and 1,024 parameters make exactly 16,777,216 pairs.
    // The match with `relay()` adds 128 more.
    let more = &format!("function({}) 1", formals(1024));
    let splices = format!("g({})", list("...", 128));
    assert_eq!(unresolved(more, &splices, &outer(127)), []);
    assert_eq!(unresolved(more, &splices, &outer(128)), too_many);

    // The names written in the wrapper.
    let fixed = |count: usize| format!("g({}, ...)", list("y = 1", count));
    assert_eq!(unresolved(one, &fixed(16_777), "relay()"), []);
    assert_eq!(unresolved(one, &fixed(16_778), "relay()"), too_many);

    // The limit applies to all the receivers and all the calls of one answer.
    let two = &format!("if (k) {one} else {one}");
    assert_eq!(unresolved(two, &fixed(8_388), "relay()"), []);
    assert_eq!(unresolved(two, &fixed(8_389), "relay()"), too_many);
    let twice = |count: usize| format!("c({0}, {0})", fixed(count));
    assert_eq!(unresolved(one, &twice(8_388), "relay()"), []);
    assert_eq!(unresolved(one, &twice(8_389), "relay()"), too_many);
}

/// The outer calls share what the lookup found inside their wrapper.
#[test]
fn test_calls_share_the_facts_of_a_wrapper() {
    let source = format!("{H}relay <- function(...) h(...)\nrelay(1)\n0 |> relay(2)");
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", &source);
    let lookup = CallLookup::new(&db);
    let [first, second] = ["relay(1", "relay(2"].map(|text| {
        let (scope, call) = call_at(&db, file, text);
        lookup.resolve(scope, &call)
    });
    let sites = first.sites().zip(second.sites());
    let shared: Vec<bool> = sites
        .map(|(first, second)| std::ptr::eq(first, second))
        .collect();
    assert_eq!(shared, vec![true]);
}

/// A wrapper and a receiver in other files, whose scopes and nodes aren't those
/// of the outer call.
#[test]
fn test_route_across_files() {
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "pkg", &[
        ("h.R", H),
        ("relay.R", "relay <- function(...) pkg:::h(...)"),
        ("user.R", "user <- function() relay(width = 10)"),
    ]);
    assert_eq!(
        answer_in(&db, files[2], "relay("),
        lines(&["relay(0 dots)", "  h(o0 width=)", "route: relay -> h"])
    );
}
