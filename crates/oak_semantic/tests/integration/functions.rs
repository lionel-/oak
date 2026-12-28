use biome_rowan::TextSize;
use oak_db::stub_file;
use oak_db::Name;
use oak_db::NamespaceVisibility;
use oak_db::OakDatabase;
use oak_semantic::SemanticModel;
use oak_semantic::Type;
use salsa::plumbing::AsId;
use salsa::Setter;

use crate::support::install_package;
use crate::support::shown;
use crate::support::type_at;
use crate::support::type_in;
use crate::support::upsert;
use crate::support::workspace_package;
use crate::support::workspace_scripts;

#[test]
fn test_function_values_display_their_headers() {
    assert_eq!(type_in("x <- function() 1\nx\n", "x"), shown("function()"));
    assert_eq!(
        type_in("f <- function(x, `my arg` = 1e3, ...) x\ng <- f\ng", "g"),
        shown("function(x, `my arg` = 1e3, ...)")
    );
    assert_eq!(
        type_in("assign('f', function(x) x); f", "f"),
        shown("function(x)")
    );
    assert_eq!(
        type_in("use(function(x) x)", "function"),
        shown("function(x)")
    );
    assert_eq!(
        type_in("f <- { 1; function(a) a }; f", "f"),
        shown("function(a)")
    );
    assert_eq!(
        type_in("function(f = function(x) x) f", "function(x)"),
        shown("function(x)")
    );
    // Wrappers belong to the enclosing scope, unlike the `function` token.
    assert_eq!(
        type_in("use((function(x) x))", "(function"),
        shown("function(x)")
    );
    assert_eq!(
        type_in("function(f = { function(x) x }) f", "{"),
        shown("function(x)")
    );
    // The caller can supply a value other than the default.
    assert_eq!(
        type_in("function(f = function(x) x) f", "f"),
        shown("Unknown")
    );
}

#[test]
fn test_function_assignment_forms() {
    for (text, name) in [
        ("f <- \\(x) x; f", "f"),
        ("(function(x) x) -> f; f", "f"),
        ("f <- g <- function(x) x; f", "f"),
        ("f <- g <- function(x) x; g", "g"),
        ("outer <- function() { f <<- function(x) x }; f", "f"),
    ] {
        assert_eq!(type_in(text, name), shown("function(x)"));
    }
    assert_eq!(
        type_in("f <- local(function(x) x); f", "f"),
        shown("Unknown")
    );
}

#[test]
fn test_compound_assignment_binds_the_result_not_the_pipe_stage() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "magrittr", Some(&["%<>%"]), &[]);
    let file = upsert(
        &mut db,
        "pipe.R",
        "library(magrittr)\nx <- 1\nx %<>% (function(y) y + 1)\nx",
    );
    assert_eq!(type_at(&db, file, "x"), shown("Unknown"));
}

#[test]
fn test_incomplete_headers_do_not_claim_a_parameter_list() {
    let inputs = [
        "f <- function",
        "f <- function(x, 1, y) x",
        "f <- function(x = , y) x",
    ];
    assert_eq!(inputs.map(|text| type_in(text, "f <-")), [
        shown("function"),
        shown("function"),
        shown("function")
    ]);
}

#[test]
fn test_function_header_limits_each_parameter_label() {
    let text = format!(
        "f <- function(x = '{}', ..1, `two words`) x",
        "a".repeat(200)
    );
    assert_eq!(
        type_in(&text, "f <-"),
        shown(&format!(
            "function(x = '{}..., ..1, `two words`)",
            "a".repeat(195)
        ))
    );
}

#[test]
fn test_parameter_punctuation_has_no_function_type() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "params.R", "function(x, y = 1, ...) x");
    let tokens = ["function", "(", "x,", ", y", "y", "=", "1", "...", ")"];
    assert_eq!(tokens.map(|token| type_at(&db, file, token)), [
        shown("function(x, y = 1, ...)"),
        None,
        shown("Unknown"),
        None,
        shown("Unknown"),
        None,
        shown("1"),
        shown("Unknown"),
        None
    ]);
}

#[test]
fn test_function_types_follow_reaching_definitions() {
    assert_eq!(
        type_in("f <- function(x) x; function() f", "f"),
        shown("function(x)")
    );
    assert_eq!(
        type_in("f <- function(x) x; function() { f <- 2; f }", "f"),
        shown("2")
    );
    assert_eq!(
        type_in("f <- function(x) x; if (flag) f <- function(y) y; f", "f"),
        shown("function(x) | function(y)")
    );
    assert_eq!(
        type_in("f <- function(x) x; if (flag) f <- 2; f", "f"),
        shown("function(x) | 2")
    );
    assert_eq!(
        type_in("f <- if (flag) function(x) x else g(); f", "f"),
        shown("function(x) | Unknown")
    );
}

#[test]
fn test_identity_distinguishes_literals_with_identical_text() {
    let mut db = OakDatabase::new();
    let text = "a <- function(x) x\nb <- function(x) x\ng <- a\na\ng\nif (flag) a else b\nif (flag) a else g";
    let file = upsert(&mut db, "test.R", text);
    let model = SemanticModel::new(&db, file);
    let at = |needle: &str| {
        let Some(offset) = text.find(needle) else {
            panic!("Missing {needle}")
        };
        let Some(ty) = model.type_at(TextSize::from(offset as u32)) else {
            panic!("Missing type of {needle}")
        };
        ty
    };
    let first = at("a <-");
    let second = at("b <-");
    assert!(matches!(first, Type::Function(_)));
    assert!(matches!(second, Type::Function(_)));
    assert_ne!(first, second);
    assert!(!first.contains(&db, second));
    assert_eq!(at("a\na\n"), first);
    assert_eq!(at("a\ng\n"), first);
    assert_eq!(at("g\nif"), first);
    assert_eq!(at("if (flag) a else g"), first);
    let Type::Union(union) = at("if (flag) a else b") else {
        panic!("Expected two functions")
    };
    assert_eq!(union.elements(&db), &[first, second]);
}

/// The scan enters a helper through the literal its call head selects.
/// That literal's identity is a member of the head's type, read where the
/// call is. `x` shows that the call was entered: only `a.R` binds it.
/// `(program, the literal the scan enters, the call head, a literal with
/// the same text that the head doesn't select)`.
#[test]
fn test_an_entered_helper_is_a_member_of_its_call_head_type() {
    let rows = [
        // An alias keeps the literal after the original name is rebound.
        (
            "f <- function() source('a.R')\ng <- f\nf <- identity\ng()\nx\n",
            "f <- function",
            "g()",
            None,
        ),
        (
            "f <- function() source('a.R')\nh <- function() source('a.R')\nf()\nx\n",
            "f <- function",
            "f()",
            Some("h <- function"),
        ),
        // A helper local to a deferred body.
        (
            "h <- function() source('a.R')\nrun <- function() {\n  f <- function() source('a.R')\n  f()\n  x\n}\n",
            "f <- function",
            "f()",
            Some("h <- function"),
        ),
    ];
    for (text, literal, head, other) in rows {
        let mut db = OakDatabase::new();
        let files = workspace_scripts(&mut db, &[("main.R", text), ("a.R", "x <- 1L\n")]);
        let model = SemanticModel::new(&db, files[0]);
        let at = |needle: &str| {
            let Some(offset) = text.rfind(needle) else {
                panic!("Missing {needle}")
            };
            let Some(ty) = model.type_at(TextSize::from(offset as u32)) else {
                panic!("Missing type of {needle}")
            };
            ty
        };
        let entered = at(literal);
        assert!(matches!(entered, Type::Function(_)));
        let head_type = at(head);
        assert_eq!((text, is_member(&db, head_type, entered)), (text, true));
        if let Some(other) = other {
            let other = at(other);
            assert!(matches!(other, Type::Function(_)));
            assert_ne!(other, entered);
            assert_eq!((text, head_type.contains(&db, other)), (text, false));
        }
        assert_eq!((text, type_at(&db, files[0], "x\n")), (text, shown("1L")));
    }
}

/// Whether `member` is `ty` itself or one of its union's elements. Unlike
/// [`Type::contains()`], under which `Unknown` contains every function,
/// `Unknown` adds no implicit members: a union of `Unknown` and an explicit
/// literal still has that literal as a member, but no other function.
fn is_member<'db>(db: &'db OakDatabase, ty: Type<'db>, member: Type<'db>) -> bool {
    match ty {
        Type::Union(union) => union.elements(db).contains(&member),
        _ => ty == member,
    }
}

/// A call head whose type is `Unknown`, or a union of `Unknown` and
/// another literal, contains the helper's literal but doesn't have it as a
/// member, so it can't show that the scan entered the helper.
#[test]
fn test_an_unknown_call_head_has_no_helper_member() {
    for (text, unknown_alone) in [
        ("f <- function() source('a.R')\ng <- e$f\ng()\n", true),
        (
            "f <- function() source('a.R')\nh <- function() 1\nif (k) g <- h else g <- e$f\ng()\n",
            false,
        ),
    ] {
        let mut db = OakDatabase::new();
        let files = workspace_scripts(&mut db, &[("main.R", text), ("a.R", "x <- 1L\n")]);
        let model = SemanticModel::new(&db, files[0]);
        let at = |needle: &str| {
            let Some(offset) = text.rfind(needle) else {
                panic!("Missing {needle}")
            };
            let Some(ty) = model.type_at(TextSize::from(offset as u32)) else {
                panic!("Missing type of {needle}")
            };
            ty
        };
        let entered = at("f <- function");
        assert!(matches!(entered, Type::Function(_)));
        let head_type = at("g()");
        let includes_unknown = match head_type {
            Type::Union(union) => union.elements(&db).contains(&Type::Unknown),
            _ => false,
        };
        assert_eq!(
            (text, head_type == Type::Unknown, includes_unknown),
            (text, unknown_alone, !unknown_alone)
        );
        assert_eq!((text, head_type.contains(&db, entered)), (text, true));
        assert_eq!((text, is_member(&db, head_type, entered)), (text, false));
    }
}

#[test]
fn test_package_headers_use_only_the_declaration_of_the_selected_literal() {
    let mut db = OakDatabase::new();
    let files = install_package(&mut db, "base", None, &[(
        "stop.R",
        "stop <- function(msg) declare(oak({ Returns(Integer) }))",
    )]);
    let Some(package) = files[0].package(&db) else {
        panic!("Missing base")
    };
    let name = Name::new(&db, "stop");
    let visibility = NamespaceVisibility::Exported;
    let (_, resolution) =
        files[0].resolve_qualified_name(&db, Name::new(&db, "base"), name, visibility);
    let header = |definitions: &[oak_db::Definition]| {
        let [definition] = definitions else {
            panic!("Missing stop")
        };
        let Some(range) = definition.name_range(&db) else {
            panic!("Missing name")
        };
        let Some(ty) = SemanticModel::new(&db, definition.file(&db)).type_at(range.start()) else {
            panic!("Missing type")
        };
        assert_eq!(Some(ty), definition.function(&db).map(Type::Function));
        ty.display(&db).to_string()
    };
    let value = resolution.value(&db);
    let [function] = value.functions() else {
        panic!("Missing stop function")
    };
    assert_eq!(Some(function.file(&db)), stub_file(&db, "base"));
    let definitions = function.file(&db).resolve_export(&db, name);
    assert_eq!(definitions[0].function(&db), Some(*function));
    assert_eq!(
        header(&definitions),
        "function(..., call. = TRUE, domain = NULL) -> Never"
    );
    assert_eq!(
        header(&package.resolve(&db, name, visibility)),
        "function(msg)"
    );
}

#[test]
fn test_declared_type_words_follow_their_formals() {
    let mut db = OakDatabase::new();
    let Some(file) = stub_file(&db, "base") else {
        panic!("Missing base stub")
    };
    let text = "f <- function(x, y = 1, ...) declare(oak(y = Double, x = Integer, { .(substitute(x)); Returns(Character) }))\n\
                g <- function(h = function() 1) declare(oak({ Returns(.(h)) }))";
    file.set_source_text_override(&mut db)
        .to(Some(text.to_string()));
    assert_eq!(
        type_at(&db, file, "f <-"),
        shown("function(x: Integer, y: Double = 1, ...) -> Character")
    );
    assert_eq!(
        type_at(&db, file, "g <-"),
        shown("function(h = function() 1) -> .(h)")
    );
    assert_eq!(type_at(&db, file, "function()"), shown("function()"));
    let reader = upsert(&mut db, "reader.R", "base::f");
    assert_eq!(
        type_at(&db, reader, "f"),
        shown("function(x: Integer, y: Double = 1, ...) -> Character")
    );
}

#[test]
fn test_function_bindings_do_not_change_callee_lookup() {
    let text = "f <- function(x) x; a <- c(1L, 2L); b <- stop(); f(1)";
    assert_eq!(type_in(text, "a <-"), shown("c(1L, 2L)"));
    assert_eq!(type_in(text, "b <-"), shown("Never"));
    assert_eq!(type_in(text, "(1)"), shown("Unknown"));
    assert_eq!(
        type_in("stop <- function() 1; stop()", "()"),
        shown("Unknown")
    );
    assert_eq!(type_in("c <- function() 1; c()", "()"), shown("Unknown"));
}

#[test]
fn test_c_keeps_the_vector_alternative_of_a_possible_function() {
    let results = ["2", "stop()", "\"a\""].map(|arg| {
        type_in(
            &format!("y <- if (flag) 1 else function() 1; x <- c(y, {arg})"),
            "x <-",
        )
    });
    assert_eq!(results, [
        shown("double[2] | Unknown"),
        shown("Never"),
        shown("character[2] | Unknown")
    ]);
    assert_eq!(type_in("x <- c(function() 1, 2)", "x"), shown("Unknown"));
    assert_eq!(
        type_in(
            "y <- if (flag) function() 1 else function() 2; x <- c(y, 2)",
            "x"
        ),
        shown("Unknown")
    );
}

const STOP: &str = "function(..., call. = TRUE, domain = NULL) -> Never";

#[test]
fn test_package_values_without_a_library() {
    assert_eq!(type_in("g <- stop; g", "g"), shown(STOP));
    assert_eq!(type_in("f <- function() stop", "stop"), shown(STOP));
    assert_eq!(type_in("stop <- 1; stop\n", "stop\n"), shown("1"));
    assert_eq!(type_in("stop <- 1; base::stop", "base::stop"), shown(STOP));
    assert_eq!(type_in("g <- base:::stop; g", "g"), shown(STOP));
    assert_eq!(
        type_in("f <- function() base::stop; base::c", "base::stop"),
        shown(STOP)
    );
    assert_eq!(type_in("'base'::'stop'", "'stop'"), shown(STOP));
    assert_eq!(
        type_in("with(df, stop)", "stop"),
        shown(&format!("Unknown | ({STOP})"))
    );
}

#[test]
fn test_package_call_heads_have_function_types() {
    assert_eq!(type_in("stop('x')", "stop"), shown(STOP));
    assert_eq!(type_in("base::stop('x')", "base::stop"), shown(STOP));
    assert_eq!(type_in("base::stop('x')", "('x')"), shown("Never"));
    assert_eq!(type_in("g <- stop; g('x')", "('x')"), shown("Never"));
}

#[test]
fn test_package_values_join_the_reaching_bindings() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "base", None, &[(
        "base.R",
        "identity <- function(x) x",
    )]);
    let file = upsert(&mut db, "test.R", "if (flag) stop <- identity; stop\n");
    assert_eq!(
        type_at(&db, file, "stop\n"),
        shown(&format!("function(x) | ({STOP})"))
    );
}

#[test]
fn test_package_values_keep_the_stub_identity_when_sources_arrive() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "stop\nbase::stop");
    let identity = |db: &OakDatabase| {
        let model = SemanticModel::new(db, file);
        let Some(Type::Function(function)) = model.type_at(TextSize::from(0)) else {
            panic!("Missing stop")
        };
        assert_eq!(
            model.type_at(TextSize::from(11)),
            Some(Type::Function(function))
        );
        assert_eq!(Some(function.file(db)), stub_file(db, "base"));
        function.as_id()
    };
    let before = identity(&db);
    let files = install_package(&mut db, "base", None, &[(
        "base.R",
        "stop <- function(msg) msg",
    )]);
    assert_eq!(identity(&db), before);
    let Some(base) = files[0].package(&db) else {
        panic!("Missing base")
    };
    base.set_source_files(&mut db, Vec::new());
    assert_eq!(identity(&db), before);
    base.set_export_names(&mut db, Some(Vec::new()));
    assert_eq!(type_at(&db, file, "stop\n"), shown("Unknown"));
    assert_eq!(type_at(&db, file, "base::"), shown("Unknown"));
}

#[test]
fn test_package_values_respect_visibility_and_require_a_literal() {
    let mut db = OakDatabase::new();
    let source = "f <- function(x) x\n\
                  hidden <- function(y) y\n\
                  alias <- f\n\
                  val <- 1\n\
                  res <- f(1)\n\
                  if (flag) mixed <- function(a) a else mixed <- f";
    install_package(
        &mut db,
        "pkg",
        Some(&["f", "alias", "val", "res", "mixed"]),
        &[("a.R", source)],
    );
    let file = upsert(
        &mut db,
        "test.R",
        "library(pkg)\nf\npkg::f\npkg::hidden\npkg:::hidden\nhidden\nalias\nval\nres\npkg::mixed",
    );
    assert_eq!(type_at(&db, file, "f\npkg::f"), shown("function(x)"));
    assert_eq!(type_at(&db, file, "pkg::f"), shown("function(x)"));
    assert_eq!(type_at(&db, file, "pkg::hidden"), shown("Unknown"));
    assert_eq!(type_at(&db, file, "pkg:::hidden"), shown("function(y)"));
    assert_eq!(type_at(&db, file, "hidden\nalias"), shown("Unknown"));
    for name in ["alias", "val", "res"] {
        assert_eq!(type_at(&db, file, name), shown("Unknown"));
    }
    assert_eq!(type_at(&db, file, "mixed"), shown("function(a) | Unknown"));
}

#[test]
fn test_qualified_values_in_unreachable_but_not_quoted_code() {
    let source = "for (i in 1:2) { break; g <- base::stop; h <- stop }";
    assert_eq!(type_in(source, "base::stop"), shown(STOP));
    assert_eq!(type_in(source, "stop }"), shown(STOP));
    assert_eq!(type_in("quote(base::stop)", "base::stop"), None);
    assert_eq!(type_in("`base`::`stop`", "`stop`"), shown(STOP));
}

#[test]
fn test_non_base_stub_requires_a_supplier() {
    assert_eq!(type_in("current_env", "current_env"), shown("Unknown"));
    for value in ["rlang::current_env", "rlang:::current_env"] {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", value);
        let Some(Type::Function(function)) =
            SemanticModel::new(&db, file).type_at(TextSize::from(0))
        else {
            panic!("Missing qualified current_env")
        };
        assert_eq!(Some(function.file(&db)), stub_file(&db, "rlang"));
    }
}

const C: &str = "function(..., recursive = FALSE, use.names = TRUE)";

#[test]
fn direct_call_heads_skip_non_functions() {
    assert_eq!(type_in("c <- 1; c(2)", "c(2)"), shown(C));
    assert_eq!(type_in(r#"c <- 1; "c"(2)"#, r#""c""#), shown(C));
    assert_eq!(type_in(r#"c <- 1; "\x63"(2)"#, r#""\x63""#), shown(C));
    assert_eq!(type_in("c <- 1; (c)(2)", "c)"), shown("1"));
    assert_eq!(type_in(r#"c <- 1; ("c")(2)"#, r#""c""#), shown(r#""c""#));
    assert_eq!(type_in("c <- g(); c(2)", "c(2)"), shown("Unknown"));
    assert_eq!(type_in("c <- stop(); c(2)", "c(2)"), shown("Unknown"));
    assert_eq!(type_in("f <- 1; f(2)", "f(2)"), shown("Unknown"));
}

#[test]
fn callee_lookup_skips_frames_not_writes() {
    assert_eq!(
        type_in("c <- function(old) old; c <- 1; c(2)", "c(2)"),
        shown(C)
    );
    for code in [
        "c <- function(outer) outer; local({ c <- 1; c(2) })",
        "c <- function(outer) outer; function() { c <- 1; c(2) }",
        "c <- function(outer) outer; function() { c <- 1; function() { c <- 2; c(2) } }",
    ] {
        assert_eq!(type_in(code, "c(2)"), shown("function(outer)"));
    }
}

#[test]
fn callee_lookup_classifies_each_reaching_member() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "base", None, &[("rev.R", "rev <- function(x) x")]);
    for code in [
        "if (flag) c <- rev; c(2)",
        "if (flag) c <- rev else c <- 'a'; c(2)",
        "c <- if (flag) rev else 'a'; c(2)",
    ] {
        let file = upsert(&mut db, "test.R", code);
        assert_eq!(
            type_at(&db, file, "c(2)"),
            shown(&format!("function(x) | {C}"))
        );
    }
    let file = upsert(&mut db, "test.R", "c <- if (flag) rev else g(); c(2)");
    assert_eq!(type_at(&db, file, "c(2)"), shown("function(x) | Unknown"));
    assert_eq!(
        type_in("c <- if (flag) 1 else g(); c(2)", "c(2)"),
        shown(&format!("Unknown | {C}"))
    );
}

#[test]
fn callee_lookup_stops_at_the_last_definite_write_in_a_collation() {
    for (write, expected) in [
        ("c <- 1", C.to_string()),
        ("if (flag) c <- 1", format!("function(...) | {C}")),
    ] {
        let mut db = OakDatabase::new();
        let files = workspace_package(&mut db, "mypkg", &[
            ("a.R", "c <- function(...) 'old'"),
            ("b.R", write),
            ("reader.R", "c(2); function() c(3)"),
        ]);
        for head in ["c(2)", "c(3)"] {
            assert_eq!(type_at(&db, files[2], head), shown(&expected));
        }
    }
}

#[test]
fn a_loop_carried_callee_reaches_its_own_definition() {
    let code = r#"for (i in 1:2) f <- if (i == 1) base::stop else f("x")"#;
    assert_eq!(type_in(code, "f(\"x\")"), shown(STOP));
    assert_eq!(type_in(code, "(\"x\")"), shown("Never"));
    assert_eq!(type_in(code, "f <-"), shown(STOP));
}

#[test]
fn a_non_function_in_evalq_keeps_the_unknown_enclosure() {
    assert_eq!(
        type_in("evalq({ c <- 1; c(2) }, e)", "c(2)"),
        shown(&format!("Unknown | {C}"))
    );
    assert_eq!(
        type_in("evalq({ c <- function(x) x; c(2) }, e)", "c(2)"),
        shown("function(x)")
    );
    assert_eq!(type_in("evalq({ c <- 1; c }, e)", "c }"), shown("1"));
}

#[test]
fn a_call_uses_the_type_of_its_head() {
    for code in [
        r#"c <- 1; c("a.R")"#,
        r#"base::c("a.R")"#,
        r#"(c)("a.R")"#,
        r#""c"("a.R")"#,
        r#"g <- c; c <- rev; g("a.R")"#,
        r#"g <- base::c; function() g("a.R")"#,
    ] {
        assert_eq!(type_in(code, r#"("a.R")"#), shown(r#""a.R""#));
    }
    assert_eq!(type_in("c <- 1; (c)(2)", "(2)"), shown("Unknown"));
    assert_eq!(type_in("unknown()", "()"), shown("Unknown"));
    assert_eq!(type_in("quote(1)", "(1)"), shown("Unknown"));
}

#[test]
fn a_call_joins_the_result_of_each_candidate() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "base", None, &[("rev.R", "rev <- function(x) x")]);
    let file = upsert(&mut db, "test.R", r#"if (flag) c <- rev; c("a.R")"#);
    assert_eq!(
        type_at(&db, file, r#"("a.R")"#),
        shown(r#"Unknown | "a.R""#)
    );

    let code = r#"g <- if (flag) c else h(); g("a")"#;
    assert_eq!(type_in(code, "g("), shown(&format!("{C} | Unknown")));
    assert_eq!(type_in(code, r#"("a")"#), shown(r#""a" | Unknown"#));
    assert_eq!(
        type_in("g <- if (flag) c else globalenv; g()", "()"),
        shown("NULL | environment")
    );
    assert_eq!(
        type_in("g <- if (flag) c else stop; g(TRUE, 1L)", "(TRUE"),
        shown("c(1L, 1L)")
    );
}

#[test]
fn a_call_is_never_only_if_every_candidate_is() {
    for code in [
        r#"stop("x")"#,
        r#"g <- stop; function() g("x")"#,
        r#"g <- if (flag) stop else base::stop; g("x")"#,
    ] {
        assert_eq!(type_in(code, r#"("x")"#), shown("Never"));
    }
    let mut db = OakDatabase::new();
    install_package(&mut db, "base", None, &[(
        "identity.R",
        "identity <- function(x) x",
    )]);
    for code in [
        r#"if (flag) stop <- identity; stop("x")"#,
        r#"if (flag) stop <- function() 1; stop("x")"#,
        r#"if (flag) stop <- globalenv; stop("x")"#,
    ] {
        let file = upsert(&mut db, "test.R", code);
        assert_eq!(type_at(&db, file, r#"("x")"#), shown("Unknown"));
    }
    assert_eq!(
        type_in("stop(call. = TRUE, call. = FALSE)", "(call."),
        shown("Unknown")
    );
}

#[test]
fn a_return_call_is_never_for_each_candidate_that_accepts_it() {
    // `return(1)` gives `1` to the caller of `f()`, not to `x`.
    assert_eq!(
        type_in(
            "f <- function(k) { x <- if (k) return(1) else 2; x }",
            "x }"
        ),
        shown("2")
    );
    // `c()` contributes `"a"` whether or not `base::return()` is also
    // a candidate. `Never` adds no value to the union.
    assert_eq!(
        type_in(r#"if (k) return <- c; return("a")"#, r#"("a")"#),
        shown(r#""a""#)
    );
    assert_eq!(
        type_in(r#"return <- c; return("a")"#, r#"("a")"#),
        shown(r#""a""#)
    );
    // The tag doesn't prevent `return()` from contributing `Never`.
    assert_eq!(
        type_in(
            "f <- function(k) { x <- if (k) return(result = 1) else 2; x }",
            "x }"
        ),
        shown("2")
    );
    // Even an empty argument counts toward the limit of one. Alone, it is
    // an error when R evaluates it, unlike the omitted operand of
    // `return()`. Rejected calls have no declared result.
    assert_eq!(type_in("return(1, 2)", "(1"), shown("Unknown"));
    assert_eq!(type_in("return(value = , 1)", "(value"), shown("Unknown"));
    assert_eq!(type_in("return(result = )", "(result"), shown("Unknown"));
    for (call, expected) in [
        ("return()", "2"),
        ("return(result = )", "Unknown | 2"),
        ("return(, )", "Unknown | 2"),
    ] {
        let code = format!("f <- function(k) {{ x <- if (k) {call} else 2; x }}");
        assert_eq!((call, type_in(&code, "x }")), (call, shown(expected)));
    }
}

#[test]
fn code_after_a_return_keeps_its_types() {
    let code = "f <- function() {\n  x <- \"a\"\n  return(x)\n  y <- x\n  y\n}\n";
    assert_eq!(type_in(code, "y\n}"), shown(r#""a""#));
}

#[test]
fn a_possible_exit_from_a_competing_callee_keeps_both_values() {
    // If `identity()` forces the argument, `return()` leaves `evalq()`
    // before `p <- "x.R"`.
    for call in [
        "if (k) on.exit <- identity; on.exit(return(1))",
        "if (k) quote <- identity; quote(return(1))",
    ] {
        let code = format!("p <- \"a.R\"; evalq({{ {call}; p <- \"x.R\" }}); p");
        assert_eq!(
            (call, type_in(&code, "p")),
            (call, shown(r#""a.R" | "x.R""#))
        );
    }
}

#[test]
#[ignore = "known gap: a forwarded return doesn't carry the block's writes to the caller"]
fn a_forwarded_block_return_carries_its_writes() {
    // When `identity()` forces the block, it sets the caller's `p` to
    // `b.R` before `return()` leaves `evalq()`. The type must include `b.R`,
    // but Oak drops the block's writes when forwarding the return and
    // infers only `"a.R" | "x.R"`.
    let code = "p <- \"a.R\"; evalq({ if (k) local <- identity; local({ p <- \"b.R\"; return(1) }); p <- \"x.R\" }); p";
    assert_eq!(type_in(code, "p"), shown(r#""a.R" | "b.R" | "x.R""#));
}

#[test]
#[ignore = "known gap: a competitor's exit doesn't carry the writes of a captured block"]
fn a_competitor_exit_from_a_capture_carries_its_writes() {
    // When `identity()` forces the quoted block, it sets `p` to `b.R`
    // before `return()` leaves `evalq()`. The type must include `b.R`.
    // Oak infers only `"a.R" | "x.R"`: the walk's copy of the state at the
    // possible exit lacks the captured write, because Oak indexes no
    // definition for it. Unlike a forwarded `local()` block, there is no
    // block definition to carry over.
    let code = "p <- \"a.R\"; evalq({ if (k) quote <- identity; quote({ p <- \"b.R\"; return(1) }); p <- \"x.R\" }); p";
    assert_eq!(type_in(code, "p"), shown(r#""a.R" | "b.R" | "x.R""#));
}

#[test]
fn forwarded_dots_withhold_only_placement_dependent_results() {
    for (call, expected) in [
        ("c(...)", "Unknown"),
        ("stop(...)", "Never"),
        ("environment(...)", "Unknown"),
        ("rlang::env(...)", "environment"),
    ] {
        assert_eq!(
            type_in(&format!("function(...) {call}"), "(...)"),
            shown(expected)
        );
    }
}

#[test]
fn call_rules_follow_declarations_and_their_formal_references() {
    let mut db = OakDatabase::new();
    let Some(stub) = stub_file(&db, "base") else {
        panic!("Missing base stub")
    };
    let file = upsert(&mut db, "test.R", "flag <- FALSE; f('a', deep = flag)");
    for (body, expected) in [
        ("Returns(Combine(..., recursive = .(deep)))", r#""a""#),
        ("Returns(Never)", "Never"),
        ("Returns(Character)", "character[?, NA?]"),
        (
            "Returns(if (.(deep)) Never else Character)",
            "character[?, NA?]",
        ),
        ("Returns(.(deep))", "Unknown"),
    ] {
        let source = format!("f <- function(..., deep = FALSE) declare(oak({{ {body} }}))");
        stub.set_source_text_override(&mut db).to(Some(source));
        assert_eq!(type_at(&db, file, "('a'"), shown(expected));
    }
}

#[test]
fn combine_folds_the_inferred_value_at_each_argument() {
    let code = "y <- 'a'; c(y, { y <- 'b'; y }, (if (flag) 'c' else 'c'))";
    assert_eq!(type_in(code, "(y,"), shown(r#"c("a", "b", "c")"#));
}

#[test]
fn a_native_pipe_withholds_placement_dependent_results() {
    assert_eq!(type_in("sum |> stop()", "()"), shown("Never"));
    assert_eq!(type_in("sum |> environment()", "()"), shown("Unknown"));
    assert_eq!(type_in("sum |> c()", "()"), shown("Unknown"));
}

#[test]
fn a_magrittr_stage_need_not_run_the_call() {
    for code in [
        ". %>% stop()",
        "sum %>% stop()",
        "1 %>% globalenv()",
        "sum %>% environment()",
        "sum %>% c()",
    ] {
        assert_eq!(type_in(code, "()"), shown("Unknown"));
    }
    assert_eq!(type_in("1 %>% c(2)", "2"), shown("2"));
}

#[test]
fn combine_respects_the_folding_budget() {
    // Each argument fits the 64 KiB budget but their combination does not.
    let source = format!("x <- '{}'; c(x, x)", "a".repeat(32 * 1024 + 1));
    assert_eq!(type_in(&source, "(x,"), shown("character[2]"));
}

#[test]
fn test_scalar_effect_heads() {
    let mut effects = vec![];
    for (name, argument) in [("quote", "y <- 1"), ("local", "y <- 1"), ("c", "'a.R'")] {
        let base = type_in(&format!("{name}({argument})"), name);
        assert_ne!(base, shown("Unknown"));
        for form in ["NAME", r#""NAME""#, "(NAME)", r#"("NAME")"#] {
            let head = form.replace("NAME", name);
            let call = format!("{head}({argument})");
            let statement = if name == "c" {
                format!("source({call})")
            } else {
                call
            };
            let needle = head.trim_matches(['(', ')']);
            let code = format!("{name} <- 1; {statement}");
            let expected = match form {
                "(NAME)" => shown("1"),
                r#"("NAME")"# => shown(needle),
                _ => base.clone(),
            };
            let mut db = OakDatabase::new();
            let file = upsert(&mut db, "test.R", &code);
            assert_eq!(
                type_at(
                    &db,
                    file,
                    &format!("{needle}{}", if head.starts_with('(') { ")" } else { "(" })
                ),
                expected
            );
            effects.push(match name {
                "quote" => file.scopes(&db)[0].definitions(&db).len() == 1,
                "local" => file.scopes(&db).len() == 2,
                _ => file.source_sites(&db).len() == 1,
            });
        }
    }
    assert_eq!(effects, [true, true, false, false].repeat(3));
}
