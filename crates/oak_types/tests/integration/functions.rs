use biome_rowan::TextSize;
use oak_db::stub_file;
use oak_db::Name;
use oak_db::NamespaceVisibility;
use oak_db::OakDatabase;
use oak_db::PackageProjection;
use oak_types::SemanticModel;
use oak_types::Type;
use salsa::Setter;

use crate::support::install_package;
use crate::support::shown;
use crate::support::type_at;
use crate::support::type_in;
use crate::support::upsert;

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

#[test]
fn test_package_headers_use_only_the_declaration_of_the_selected_literal() {
    let mut db = OakDatabase::new();
    let files = install_package(&mut db, "base", None, &[(
        "stop.R",
        "stop <- function(msg) declare(oak(Returns(Integer)))",
    )]);
    let Some(package) = files[0].package(&db) else {
        panic!("Missing base")
    };
    let header = |projection| {
        let [definition] = package.resolve_projected(
            &db,
            Name::new(&db, "stop"),
            NamespaceVisibility::Exported,
            projection,
        )[..] else {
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
    assert_eq!(
        header(PackageProjection::Analysis),
        "function(..., call. = TRUE, domain = NULL) -> Never"
    );
    assert_eq!(header(PackageProjection::Sources), "function(msg)");
}

#[test]
fn test_declared_type_words_follow_their_formals() {
    let mut db = OakDatabase::new();
    let Some(file) = stub_file(&db, "base") else {
        panic!("Missing base stub")
    };
    let text = "f <- function(x, y = 1, ...) declare(oak(y = Double, x = Quote + Integer, Returns(Character)))\n\
                g <- function(h = function() 1) declare(oak(Returns(.(h))))";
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
