use aether_syntax::AnyRExpression;
use biome_rowan::TextSize;
use oak_semantic::declaration::EffectEntry;
use oak_semantic::declaration::Operand;
use oak_semantic::declaration::TypeExpr;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::signature::EnvOperation;
use oak_semantic::signature::Formal;
use oak_semantic::signature::FormalDefault;
use oak_semantic::signature::Signature;
use oak_semantic::value::Value;
use salsa::plumbing::AsId;
use salsa::Setter;

use crate::definition::value_node;
use crate::stub_file;
use crate::test_path::file_path;
use crate::tests::resolver::install_packages;
use crate::tests::test_db::TestDb;
use crate::Db;
use crate::File;
use crate::FileRevision;
use crate::Formal as DisplayFormal;
use crate::FunctionId;
use crate::Name;

fn new_file(db: &TestDb, source: &str) -> File {
    File::new(
        db,
        file_path("a.R"),
        FileRevision::zero(),
        Some(source.to_string()),
        None,
    )
}

#[test]
fn function_scopes_identify_literals_without_a_binding() {
    let db = TestDb::new();
    let file = new_file(&db, "f <- function(x) local(\\(y) x + y)\nfunction() NULL");
    let function = |ordinal| file.function(&db, ScopeId::from(ordinal));
    assert_eq!(function(0), None);
    // The `local()` scope and the lambda have the same range.
    assert_eq!(function(2), None);
    assert_eq!(function(5), None);
    let (Some(outer), Some(inner), Some(anonymous)) = (function(1), function(3), function(4))
    else {
        panic!("Missing function scope");
    };
    assert_eq!(Some(outer), named_function(&db, file));
    assert_eq!(outer.file(&db), file);
    assert_eq!(outer.scope_id(&db), ScopeId::from(1));
    assert_eq!(inner.scope_id(&db), ScopeId::from(3));
    assert_eq!(anonymous.scope_id(&db), ScopeId::from(4));
    assert_eq!(db.executions_of("FunctionId < 'db >::signature"), 0);
    assert_eq!(outer.signature(&db), &Signature::from_names(["x"]));
    assert_eq!(inner.signature(&db), &Signature::from_names(["y"]));
    assert_eq!(anonymous.signature(&db), &Signature::complete(vec![]));
}

#[test]
fn only_the_retained_stub_literal_has_a_declaration() {
    let mut db = TestDb::new();
    let Some(stub) = stub_file(&db, "base") else {
        panic!("Missing base stub")
    };
    let text = "f <- function(x = function() 1) declare(oak(Returns(Never)))";
    stub.set_source_text_override(&mut db).to(Some(format!(
        "{text}\nf <- function(a) declare(oak(Returns(Character)))"
    )));
    let source = new_file(&db, text);
    assert_eq!(require_named_function(&db, source).declaration(&db), &None);
    let literal = |header: &str| {
        let Some(offset) = stub.source_text(&db).find(header) else {
            panic!("Missing {header}")
        };
        let offset = TextSize::from(offset as u32);
        let scope = stub.scope_at(&db, offset);
        assert_eq!(scope.range(&db).start(), offset);
        let Some(function) = stub.function(&db, scope.scope_id(&db)) else {
            panic!("Missing function scope for {header}")
        };
        function
    };
    let retained = literal("function(x =");
    let nested_default = literal("function() 1");
    let duplicate = literal("function(a)");
    let Some(declaration) = retained.declaration(&db) else {
        panic!("Missing declaration")
    };
    assert_eq!(declaration.effects(), &[EffectEntry::Returns(
        Operand::Type(TypeExpr::Never)
    )]);
    assert_eq!(nested_default.declaration(&db), &None);
    assert_eq!(duplicate.declaration(&db), &None);
}

#[test]
fn function_pipe_stage_is_not_the_assigned_literal() {
    let mut db = TestDb::new();
    install_packages(&mut db, &["magrittr"]);
    for stage in ["function(y) y", "(function(y) y)"] {
        let file = new_file(&db, &format!("library(magrittr)\nx %<>% {stage}\n"));
        let [definition] = file.resolve_export(&db, Name::new(&db, "x"))[..] else {
            panic!("Expected one definition of x")
        };
        assert_eq!(definition.function(&db), None);
    }
}

#[test]
fn definition_requires_a_literal_value() {
    let db = TestDb::new();
    let file = new_file(
        &db,
        "x <- 1; g <- f; for (i in xs) NULL; names(x) <- function(a) a; f <- function(p) p",
    );
    let bindings: Vec<_> = file
        .scopes(&db)
        .iter()
        .flat_map(|scope| scope.definitions(&db))
        .map(|definition| {
            (
                definition.name(&db).text(&db).as_str(),
                definition.function(&db).is_some(),
            )
        })
        .collect();
    assert_eq!(bindings, [
        ("x", false), // A number is not a function literal.
        ("g", false), // An alias refers to a value, not its literal.
        ("i", false), // A loop variable takes its value from the sequence.
        ("x", false), // A replacement writes the result of `names<-`, not the RHS.
        ("f", true),  // The assignment binds the literal itself.
        ("a", false), // The replacement's literal declares `a` as a parameter.
        ("p", false), // The function bound to `f` declares `p` as a parameter.
    ]);
}

#[test]
fn literal_assignment_forms() {
    let db = TestDb::new();
    for source in [
        // `assign()` records the value argument as the assigned expression.
        "assign('f', function(x) x)",
        // Superassignment changes the target scope, not the value.
        "f <<- function(x) x",
        // `=` binds its RHS just like `<-`.
        "f = function(x) x",
    ] {
        let file = new_file(&db, source);
        let function = require_named_function(&db, file);
        assert_eq!(Some(function), file.function(&db, ScopeId::from(1)));
        assert_eq!(function.signature(&db), &Signature::from_names(["x"]));
    }
}

#[test]
fn parenthesized_function_values_keep_their_formals() {
    let db = TestDb::new();
    for source in [
        // Parentheses around the RHS preserve the literal.
        "f <- (function(x) x)",
        // Right assignment takes its value from the left operand.
        "(function(x) x) -> f",
    ] {
        let file = new_file(&db, source);
        let function = require_named_function(&db, file);
        assert_eq!(Some(function), file.function(&db, ScopeId::from(1)));
        assert_eq!(
            function.formals(&db),
            Some(vec![DisplayFormal {
                name: "x".to_string(),
                default: None,
            }])
        );
    }
}

#[test]
fn only_the_inner_assignment_has_a_literal_rhs() {
    let db = TestDb::new();
    let file = new_file(&db, "x <- y <- function(a) a");
    let values: Vec<_> = file.scopes(&db)[0]
        .definitions(&db)
        .iter()
        .map(|definition| {
            (
                definition.name(&db).text(&db).as_str(),
                definition.function(&db).is_some(),
            )
        })
        .collect();
    // `y` binds the literal. The RHS of `x` is the assignment to `y`.
    assert_eq!(values, [("y", true), ("x", false)]);
}

#[test]
fn captured_literal_is_not_the_enclosing_function() {
    let mut db = TestDb::new();
    let Some(stub) = stub_file(&db, "base") else {
        panic!("Missing base stub")
    };
    let text = "capture <- function(name, value) { declare(oak(value = Quote, Assign(.(name), .(substitute(value)), envir = .(parent.frame())))) }";
    stub.set_source_text_override(&mut db)
        .to(Some(text.to_string()));
    let file = new_file(&db, "f <- function() capture('x', function(a) a)");
    assert_eq!(file.scopes(&db).len(), 2);
    let scope = file.scopes(&db)[1];
    let definitions = scope.definitions(&db);
    let [definition] = definitions[..] else {
        panic!("Expected a captured binding: {definitions:?}")
    };
    assert_eq!(definition.name(&db).text(&db), "x");
    assert!(matches!(
        value_node(definition.kind(&db), &file.syntax_tree(&db)),
        Some(AnyRExpression::RFunctionDefinition(_))
    ));
    // The quoted literal opens no scope, so it has no identity or formals.
    assert_eq!(definition.function(&db), None);
}

#[test]
fn changed_scope_kind_invalidates_the_literal() {
    let mut db = TestDb::new();
    let file = new_file(&db, "f <- function(x) x");
    assert_eq!(formal_count(&db, file), Some(1));
    file.set_source_text_override(&mut db)
        .to(Some("f <- local({ 1 })".to_string()));
    assert_eq!(file.function(&db, ScopeId::from(1)), None);
    assert_eq!(formal_count(&db, file), None);
    assert_eq!(named_function(&db, file), None);
    assert_eq!(db.executions_of("named_function"), 2);
    assert_eq!(db.executions_of("formal_count"), 2);
}

#[test]
fn display_stops_at_the_same_parameter_as_the_signature() {
    let db = TestDb::new();
    for source in [
        "f <- function(x, 1, ..1 = 2) x",
        "f <- function(x = , y) x",
        "f <- function(x y) x",
    ] {
        let file = new_file(&db, source);
        let function = require_named_function(&db, file);
        let executions = db.executions_of("FunctionId < 'db >::signature");
        assert_eq!(
            function.formals(&db),
            Some(vec![DisplayFormal {
                name: "x".to_string(),
                default: None,
            }])
        );
        assert_eq!(
            db.executions_of("FunctionId < 'db >::signature"),
            executions
        );
        assert_eq!(function.signature(&db).formals(), &[Formal::name_only("x")]);
        assert!(!function.signature(&db).is_complete());
    }
}

#[test]
fn missing_default_and_dot_dot_parameter() {
    let db = TestDb::new();
    let file = new_file(&db, "f <- function(..1, x = ) x");
    let function = require_named_function(&db, file);
    assert_eq!(
        function.formals(&db),
        Some(vec![
            DisplayFormal {
                name: "..1".to_string(),
                default: None
            },
            DisplayFormal {
                name: "x".to_string(),
                default: None
            },
        ])
    );
    assert_eq!(function.signature(&db).formals(), &[
        Formal::name_only("..1"),
        Formal::name_only("x")
    ]);
    assert!(!function.signature(&db).is_complete());
}

#[test]
fn signature_distinguishes_defaults_and_dots() {
    let db = TestDb::new();
    let file = new_file(
        &db,
        "f <- function(x, `my arg` = 1L, ..., env = parent.frame(), flag = getOption('flag')) x",
    );
    let signature = require_named_function(&db, file).signature(&db);
    assert_eq!(
        signature,
        &Signature::complete(vec![
            Formal::name_only("x"),
            Formal::new(
                "my arg".to_string(),
                Some(FormalDefault::Value(Value::Integer(vec![Some(1)])))
            ),
            Formal::name_only("..."),
            Formal::new(
                "env".to_string(),
                Some(FormalDefault::Environment(EnvOperation::ParentFrame))
            ),
            Formal::new("flag".to_string(), Some(FormalDefault::Uninterpreted)),
        ])
    );
    assert_eq!(signature.dots(), Some(2));
}

#[test]
fn agreed_formals_keep_the_first_spelling() {
    let db = TestDb::new();
    let function = |parameters: &str| {
        let file = new_file(&db, &format!("f <- function({parameters}) NULL"));
        require_named_function(&db, file)
    };
    let displayed = |text: &str| {
        Some(vec![DisplayFormal {
            name: "x".to_string(),
            default: Some(text.to_string()),
        }])
    };
    assert_eq!(FunctionId::agreed_formals(&db, &[]), None);
    for (first, other, expected) in [
        ("x = 1e3", "x = 1000", displayed("1e3")),
        ("x = 1000", "x = 1e3", displayed("1000")),
        ("x = 1", "x = 2", None),
        ("x = 1L", "x = 1", None),
        ("x = 1e3L", "x = 1000L", displayed("1e3L")),
        ("x = 1L", "x = 1.0L", displayed("1L")),
        (r#"x = "a""#, "x = 'a'", displayed(r#""a""#)),
        (r#"x = "\x41""#, r#"x = "A""#, displayed(r#""\x41""#)),
        ("x = TRUE", "x = T", None),
        ("x = -1", "x = - 1", displayed("-1")),
        ("x = 0", "x = -0", None),
        ("x = NaN", "x = -NaN", displayed("NaN")),
        ("x = NA_real_", "x = NaN", None),
        ("x = Inf", "x = 1e400", None),
        ("x = NULL", "x = NULL", displayed("NULL")),
        ("x = NULL", "x", None),
        ("x = NA", "x = NA_character_", None),
        ("x = 0x10", "x = 16", None),
        ("x = get(a)", "x = get(a)", displayed("get(a)")),
        ("x = get(a)", "x = get(b)", None),
        (
            "x = c(1,\n # note\n 2)",
            "x = c(1, 2)",
            displayed("c(1, 2)"),
        ),
        ("x = c(1, 2)", "x = c(1,2)", None),
        ("x = parent.frame()", "x = parent.frame(1)", None),
        ("x = 1", "y = 1", None),
        ("x, y", "y, x", None),
        ("x", "x, y", None),
        ("x, 1, y", "x", None),
        ("x = ", "x", None),
        ("x = , y", "x", None),
        ("x = 1, 2", "x = 1.0", None),
        ("x = , y", "x = , z", None),
        ("x", "x y", None),
    ] {
        let functions = [function(first), function(other)];
        assert_eq!(FunctionId::agreed_formals(&db, &functions), expected);
    }

    let first = function("x = 1e3");
    let second = function("x = 1000");
    for (last, expected) in [("x = 1000.0", displayed("1e3")), ("x = 2", None)] {
        assert_eq!(
            FunctionId::agreed_formals(&db, &[first, second, function(last)]),
            expected
        );
    }

    let missing_close = require_named_function(&db, new_file(&db, "f <- function(x"));
    assert_eq!(
        FunctionId::agreed_formals(&db, &[missing_close, function("x")]),
        None
    );
}

#[test]
fn display_reads_the_current_spelling_of_an_equal_default() {
    let mut db = TestDb::new();
    let file = new_file(&db, "");
    for spelling in ["1e3", "1000"] {
        file.set_source_text_override(&mut db)
            .to(Some(format!("f <- function(x = {spelling}) x")));
        let function = require_named_function(&db, file);
        assert_eq!(formal_count(&db, file), Some(1));
        assert_eq!(db.executions_of("formal_count"), 1);
        assert_eq!(
            function.formals(&db),
            Some(vec![DisplayFormal {
                name: "x".to_string(),
                default: Some(spelling.to_string()),
            }])
        );
    }
}

fn require_named_function(db: &dyn Db, file: File) -> FunctionId<'_> {
    match named_function(db, file) {
        Some(function) => function,
        None => panic!("Expected a function literal"),
    }
}

#[salsa::tracked(returns(copy))]
fn named_function(db: &dyn Db, file: File) -> Option<FunctionId<'_>> {
    let [definition] = file.resolve_export(db, Name::new(db, "f"))[..] else {
        panic!("Expected one definition of f");
    };
    definition.function(db)
}

#[salsa::tracked(returns(copy))]
fn formal_count(db: &dyn Db, file: File) -> Option<usize> {
    Some(named_function(db, file)?.signature(db).formals().len())
}

#[test]
fn identity_and_signature_stop_invalidation() {
    let mut db = TestDb::new();
    let file = new_file(&db, "f <- function(x) x");
    let id = require_named_function(&db, file).as_id();
    assert_eq!(formal_count(&db, file), Some(1));
    for (revision, source) in [
        (2, "f <- function(x) x\ng <- function() 1"),
        (3, "f <- function(x) { x + 1 }\ng <- function() 1"),
        (4, "# moved\nf <- function(x) { x + 1 }\ng <- function() 1"),
    ] {
        file.set_source_text_override(&mut db)
            .to(Some(source.to_string()));
        let function = require_named_function(&db, file);
        assert_eq!(function.as_id(), id);
        assert_eq!(formal_count(&db, file), Some(1));
        assert_eq!(db.executions_of("Definition < 'db >::function"), revision);
        assert_eq!(db.executions_of("named_function"), 1);
        assert_eq!(db.executions_of("FunctionId < 'db >::signature"), revision);
        assert_eq!(db.executions_of("formal_count"), 1);
    }

    file.set_source_text_override(&mut db)
        .to(Some("f <- function(x, y) x".to_string()));
    let function = require_named_function(&db, file);
    assert_eq!(function.as_id(), id);
    assert_eq!(formal_count(&db, file), Some(2));
    assert_eq!(db.executions_of("named_function"), 1);
    assert_eq!(db.executions_of("formal_count"), 2);

    // Inserting an earlier scope renumbers `f`. Its former ordinal now names `g`.
    file.set_source_text_override(&mut db)
        .to(Some("g <- function() 1\nf <- function(x, y) x".to_string()));
    let function = require_named_function(&db, file);
    assert_ne!(function.as_id(), id);
    assert_eq!(function.scope_id(&db), ScopeId::from(2));
    assert_eq!(db.executions_of("named_function"), 2);
}

#[test]
fn test_definition_requires_a_literal_scope() {
    let db = TestDb::new();
    let file = new_file(&db, "(function(x) x) -> f");
    assert_eq!(
        require_named_function(&db, file).signature(&db),
        &Signature::from_names(["x"])
    );
    assert_eq!(
        named_function(&db, new_file(&db, "f <- .Primitive('c')")),
        None
    );
}
