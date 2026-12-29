use aether_parser::parse;
use aether_parser::RParserOptions;
use aether_syntax::RFunctionDefinition;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;

use super::*;
use crate::effects::source_dir_idiom;
use crate::effects::DirWalk;
use crate::effects::SOURCE_DIR_STUB;
use crate::signature::FormalDefault;
use crate::stubs::packages;
use crate::stubs::parse_stub;
use crate::stubs::text;
use crate::value::Value;

mod stub_enclos;

fn function(source: &str) -> RFunctionDefinition {
    let parsed = parse(source, RParserOptions::default());
    assert!(!parsed.has_errors());
    let Some(function) = parsed
        .tree()
        .syntax()
        .descendants()
        .find_map(RFunctionDefinition::cast)
    else {
        panic!("no function in `{source}`");
    };
    function
}

fn parse_source(source: &str) -> ParsedDeclaration {
    match parse_declaration(&function(source)) {
        Some(parsed) => parsed,
        None => panic!("no declaration in `{source}`"),
    }
}

/// The declaration of `source`, which must parse without diagnostics.
fn parse_clean(source: &str) -> Declaration {
    let parsed = parse_source(source);
    assert_eq!(parsed.diagnostics, Vec::new(), "{source}");
    parsed.declaration
}

fn messages(source: &str) -> Vec<String> {
    parse_source(source)
        .diagnostics
        .into_iter()
        .map(|diagnostic| diagnostic.message)
        .collect()
}

/// The range of the first occurrence of `needle` in `source`.
fn range_of(source: &str, needle: &str) -> TextRange {
    let Some(start) = source.find(needle) else {
        panic!("`{needle}` not in `{source}`");
    };
    let (Ok(start), Ok(len)) = (u32::try_from(start), u32::try_from(needle.len())) else {
        panic!("offset out of range");
    };
    TextRange::at(TextSize::from(start), TextSize::from(len))
}

fn formal(index: usize) -> FormalRef {
    FormalRef(index)
}

fn force(index: usize) -> Operand {
    Operand::Hole(Hole::Force(FormalRef(index)))
}

fn substitute(index: usize) -> Operand {
    Operand::Hole(Hole::Substitute(FormalRef(index)))
}

fn environment(operation: EnvOperation) -> Operand {
    Operand::Hole(Hole::Environment(EnvOperand::Operation(operation)))
}

fn if_operand(condition: usize, then: Operand, otherwise: Operand) -> Operand {
    Operand::If {
        condition: Condition::Force(FormalRef(condition)),
        then: Box::new(then),
        otherwise: Some(Box::new(otherwise)),
    }
}

fn if_missing(formal: usize, then: Operand, otherwise: Operand) -> Operand {
    Operand::If {
        condition: Condition::Missing(FormalRef(formal)),
        then: Box::new(then),
        otherwise: Some(Box::new(otherwise)),
    }
}

fn new_env(parent: EnvOperation) -> EnvOperation {
    EnvOperation::NewEnv {
        parent: Box::new(parent),
    }
}

/// The operations of the block, without whether they supply the result.
fn operations(declaration: &Declaration) -> Vec<&Operation> {
    declaration
        .statements
        .iter()
        .filter_map(|statement| match statement {
            Statement::Operation { operation, .. } => Some(operation),
            Statement::Returns(_) | Statement::ReturnEarly(_) => None,
        })
        .collect()
}

/// Each formal that isn't an ordinary argument, by name, with its visit.
fn visits(declaration: &Declaration) -> Vec<(&str, ArgumentVisit<'_>)> {
    declaration
        .visits()
        .map(|(formal, visit)| (declaration.formal(formal).name(), visit))
        .collect()
}

/// Read `source`, write the declaration back, and read that text again.
fn assert_round_trip(source: &str) {
    let parsed = parse_clean(source);
    let text = parsed.to_string();
    let reparsed = parse_clean(&text);
    assert_eq!(reparsed, parsed);
    assert_eq!(reparsed.to_string(), text);
}

/// `source` reads without diagnostics and writes back as itself.
fn assert_canonical(source: &str) {
    assert_eq!(parse_clean(source).to_string(), source);
    assert_round_trip(source);
}

// Locating the declaration

const QUOTE: &str = "oak({ Returns(.(substitute(x))) })";

#[test]
fn test_braced_directive_is_found() {
    let declaration = parse_clean(&format!("function(x) {{ declare({QUOTE}) }}"));
    assert_eq!(visits(&declaration), [("x", ArgumentVisit::Capture)]);
    assert_eq!(declaration.returns_quoted_formal(), Some("x"));
}

#[test]
fn test_unbraced_and_tilde_directives_are_found() {
    let braced = parse_clean(&format!("function(x) {{ declare({QUOTE}) }}"));
    assert_eq!(
        parse_clean(&format!("function(x) declare({QUOTE})")),
        braced
    );
    assert_eq!(
        parse_clean(&format!("function(x) ~declare({QUOTE})")),
        braced
    );
}

/// R before 4.4 has no `declare()`, so a declaration may be written as the
/// formula `~declare(...)`. It is read wherever `declare(...)` is, with the
/// same result.
#[test]
fn test_tilde_declare_is_found_where_declare_is() {
    for body in [
        format!("{{ declare({QUOTE}) }}"),
        format!("{{\n  # comment\n  declare({QUOTE})\n  x\n}}"),
        format!("declare(other(x), {QUOTE})"),
    ] {
        let tilde = body.replace("declare(", "~declare(");
        assert_eq!(
            parse_clean(&format!("function(x) {tilde}")),
            parse_clean(&format!("function(x) {body}"))
        );
    }
    let with = "declare(oak({ Returns(Eval(.(substitute(expr)), envir = .(data), enclos = .(parent.frame()))) }))";
    assert_eq!(
        parse_clean(&format!("function(data, expr, ...) ~{with}")),
        parse_clean(&format!("function(data, expr, ...) {with}"))
    );
}

#[test]
fn test_tilde_declare_not_first_returns_none() {
    assert_eq!(
        parse_declaration(&function(&format!(
            "function(x) {{ x; ~declare({QUOTE}) }}"
        ))),
        None
    );
}

#[test]
fn test_tilde_declare_reports_the_diagnostics_of_declare() {
    let plain = messages("function(x) declare(oak({ Mutate(.(x)) }))");
    let tilde = messages("function(x) ~declare(oak({ Mutate(.(x)) }))");
    assert_eq!(tilde.len(), 1);
    assert_eq!(tilde, plain);
}

#[test]
fn test_comment_before_declare_is_still_found() {
    let declaration = parse_clean(&format!(
        "function(x) {{\n  # comment\n  declare({QUOTE})\n}}"
    ));
    assert_eq!(declaration.statements.len(), 1);
}

#[test]
fn test_no_directive_returns_none() {
    assert_eq!(parse_declaration(&function("function(x) { x + 1 }")), None);
    assert_eq!(
        parse_declaration(&function(&format!("function(x) {{ x; declare({QUOTE}) }}"))),
        None
    );
    assert_eq!(
        parse_declaration(&function("function(x) declare(other(x))")),
        None
    );
}

#[test]
fn test_other_declare_entries_are_ignored() {
    let declaration = parse_clean(&format!("function(x) declare(other(x), {QUOTE})"));
    assert_eq!(declaration.statements.len(), 1);
}

#[test]
fn test_second_oak_is_a_diagnostic() {
    let source = format!("function(x) declare({QUOTE}, oak({{ Returns(Never) }}))");
    let parsed = parse_source(&source);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(&source, "oak({ Returns(Never) })"),
        message: String::from("A `declare()` call holds at most one `oak()` entry."),
    }]);
    assert_eq!(parsed.declaration.statements, [Statement::Returns(
        substitute(0)
    )]);
}

#[test]
fn test_declaration_compares_equal_across_moves() {
    let before = parse_clean(
        "function(x, e = parent.frame()) declare(oak({ Eval(.(substitute(x)), envir = .(e)) }))",
    );
    let after = parse_clean(
        "\n\n  function(x,\n e = parent.frame() # frame\n) {\n  # declared\n  declare(oak({\n    # in place\n    Eval( .(substitute(x)), envir = .(e) )\n  }))\n  x\n}",
    );
    assert_eq!(before, after);
}

// Signature and defaults

#[test]
fn test_signature_is_the_literal_signature() {
    let declaration =
        parse_clean("function(x, flag = FALSE, opt = getOption(\"foo\"), ...) declare(oak())");
    assert_eq!(declaration.signature().formals(), &[
        Formal::new(String::from("x"), None),
        Formal::new(
            String::from("flag"),
            Some(FormalDefault::Value(Value::Logical(vec![Some(false)])))
        ),
        Formal::new(String::from("opt"), Some(FormalDefault::Uninterpreted)),
        Formal::new(String::from("..."), None),
    ]);
}

#[test]
fn test_environment_defaults_are_interpreted() {
    let declaration = parse_clean(
        "function(a = parent.frame(), b = new.env(), c = globalenv(), d = parent.frame(1), e = parent.frame(2), f = new.env(parent = globalenv()), g = new.env(hash = TRUE), h = environment(), i = parent.frame(n = 1L)) declare(oak())",
    );
    let defaults: Vec<Option<&FormalDefault>> = declaration
        .signature()
        .formals()
        .iter()
        .map(Formal::default)
        .collect();
    assert_eq!(defaults, vec![
        Some(&FormalDefault::Environment(EnvOperation::ParentFrame)),
        Some(&FormalDefault::Environment(new_env(
            EnvOperation::Environment
        ))),
        Some(&FormalDefault::Environment(EnvOperation::GlobalEnv)),
        Some(&FormalDefault::Environment(EnvOperation::ParentFrame)),
        Some(&FormalDefault::Uninterpreted),
        Some(&FormalDefault::Environment(new_env(
            EnvOperation::GlobalEnv
        ))),
        Some(&FormalDefault::Uninterpreted),
        Some(&FormalDefault::Environment(EnvOperation::Environment)),
        Some(&FormalDefault::Environment(EnvOperation::ParentFrame)),
    ]);
}

// Named entries: tags and types

#[test]
fn test_tags_and_types() {
    let declaration = parse_clean(
        "function(package, n, f) declare(oak(package = PackageName, n = Integer, f = PackageName + Character))",
    );
    assert_eq!(declaration.package_formals().collect::<Vec<_>>(), [
        formal(0),
        formal(2)
    ]);
    assert_eq!(declaration.formal_type(0), None);
    assert_eq!(
        declaration.formal_type(1),
        Some(&TypeExpr::Atomic(AtomicKind::Integer))
    );
    assert_eq!(
        declaration.formal_type(2),
        Some(&TypeExpr::Atomic(AtomicKind::Character))
    );
    // A tag never installs a handler or a visit.
    assert!(!declaration.is_semantic());
    assert!(declaration.statements.is_empty());
    assert_eq!(visits(&declaration), []);
}

/// The formals whose completions insert a name alone.
fn bare_names(declaration: &Declaration) -> Vec<usize> {
    let formals = declaration.signature().formals().len();
    (0..formals)
        .filter(|index| declaration.prefers_bare_name(*index))
        .collect()
}

/// `BareName` affects function insertion without adding a lookup, effect,
/// visit or package domain.
#[test]
fn test_bare_name_tag() {
    let declaration = parse_clean(
        "function(package, n, f, g) declare(oak(package = PackageName, f = BareName, g = BareName + Character))",
    );
    assert_eq!(bare_names(&declaration), [2, 3]);
    assert_eq!(declaration.package_formals().collect::<Vec<_>>(), [formal(
        0
    )]);
    assert_eq!(
        declaration.formal_type(3),
        Some(&TypeExpr::Atomic(AtomicKind::Character))
    );

    let declaration = parse_clean("function(fun) declare(oak(fun = BareName))");
    assert_eq!(bare_names(&declaration), [0]);
    assert!(!declaration.has_domains());
    assert!(!declaration.has_argument_lookups());
    assert!(!declaration.is_semantic());
    assert!(declaration.statements.is_empty());
    assert_eq!(visits(&declaration), []);
}

/// `MatchFun()` reads a bare symbol as a function's name. The other lookups
/// read only strings, which says nothing about a bare name.
#[test]
fn test_match_fun_formals_prefer_a_bare_name() {
    let declaration = parse_clean(
        "function(x, y, z, f) declare(oak({ Get(.(x)); if (.(is.character(y))) GetFunction(.(y)); MatchFun(.(z)); Returns(MatchFun(.(f))) }))",
    );
    assert_eq!(bare_names(&declaration), [2, 3]);
}

#[test]
fn test_every_atomic_type() {
    let declaration = parse_clean(
        "function(a, b, c, d, e, f) declare(oak(a = Raw, b = Logical, c = Integer, d = Double, e = Complex, f = Character))",
    );
    let types: Vec<Option<&TypeExpr>> =
        (0..6).map(|index| declaration.formal_type(index)).collect();
    let expected: Vec<TypeExpr> = AtomicKind::ALL
        .iter()
        .map(|kind| TypeExpr::Atomic(*kind))
        .collect();
    assert_eq!(types, expected.iter().map(Some).collect::<Vec<_>>());
}

const EXPECTED_ENTRY: &str = "A named entry takes a tag (`PackageName` or `BareName`), a type such as `Character`, or a tag followed by `+` and a type.";

#[test]
fn test_invalid_named_entries() {
    for (entry, message) in [
        (
            "x = Character + PackageName",
            format!("`Character` can't be used here. {EXPECTED_ENTRY}"),
        ),
        (
            "x = PackageName + Character + Integer",
            String::from(EXPECTED_ENTRY),
        ),
        (
            "x = PackageName + vctrs::Vctr",
            String::from(
                "A type is `Never`, `Environment` or an atomic type name such as `Character`.",
            ),
        ),
        (
            "x = PackageName + List",
            String::from(
                "Unknown name `List`. A name outside Oak's core vocabulary is written with its package, as in `pkg::List`.",
            ),
        ),
        (
            "x = Nse",
            String::from(
                "Unknown name `Nse`. A name outside Oak's core vocabulary is written with its package, as in `pkg::Nse`.",
            ),
        ),
        (
            "x = x",
            String::from(
                "Unknown name `x`. A name outside Oak's core vocabulary is written with its package, as in `pkg::x`.",
            ),
        ),
        (
            "x = PackageName()",
            String::from("Write `PackageName` without parentheses."),
        ),
        (
            "x = BareName()",
            String::from("Write `BareName` without parentheses."),
        ),
        (
            "x = Character + BareName",
            format!("`Character` can't be used here. {EXPECTED_ENTRY}"),
        ),
        (
            "x = PackageName + BareName",
            String::from(
                "`BareName` can't be used here. A type is `Never`, `Environment` or an atomic type name such as `Character`.",
            ),
        ),
        ("x = .(x)", String::from(EXPECTED_ENTRY)),
        ("x = ", String::from("An entry needs a value.")),
    ] {
        assert_eq!(messages(&format!("function(x) declare(oak({entry}))")), [
            message
        ]);
    }
}

/// Operations belong in the block, so the old named spellings are errors.
#[test]
fn test_operations_in_named_entries_are_invalid() {
    let operation = "Operations go in the final block, as in `oak({ MatchFun(.(FUN)) })`, not in a named entry.";
    for entry in [
        "x = MatchFun",
        "x = GetFunction",
        "x = Get",
        "x = Eval(.(substitute(x)))",
        "x = Bquote",
        "x = Attach(.(x))",
        "x = MatchFun + Character",
    ] {
        assert_eq!(messages(&format!("function(x) declare(oak({entry}))")), [
            operation
        ]);
    }
    for word in ["Quote", "EvalQ"] {
        assert_eq!(messages(&format!("function(x) declare(oak(x = {word}))")), [
            format!(
                "Unknown name `{word}`. A name outside Oak's core vocabulary is written with its package, as in `pkg::{word}`."
            )
        ]);
    }
}

#[test]
fn test_entry_formals() {
    let source = "function(x) declare(oak(z = PackageName))";
    let parsed = parse_source(source);
    assert!(parsed.declaration.arguments.is_empty());
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "z = PackageName"),
        message: String::from("`z` is not a formal of this function."),
    }]);

    let source = "function(x) declare(oak(x = PackageName, x = Character))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.arguments, [ArgumentEntry {
        formal: formal(0),
        tag: Some(Tag::PackageName),
        ty: None,
    }]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "x = Character"),
        message: String::from("`x` has more than one entry."),
    }]);

    // A formal named like an operation is an entry.
    let declaration = parse_clean("function(Attach) declare(oak(Attach = PackageName))");
    assert_eq!(declaration.package_formals().collect::<Vec<_>>(), [formal(
        0
    )]);

    for tag in ["PackageName", "BareName"] {
        assert_eq!(
            messages(&format!("function(...) declare(oak(... = {tag}))")),
            ["A tag needs a single formal, not `...`."]
        );
        assert_eq!(messages(&format!("function(x) declare(oak(z = {tag}))")), [
            "`z` is not a formal of this function."
        ]);
    }
    parse_clean("function(...) declare(oak(... = Character))");
}

// The block

#[test]
fn test_operations_go_in_one_final_block() {
    let block = "Operations go in one final block, as in `oak({ Attach(.(package)) })`, even for one operation.";
    for entries in ["Returns(Never)", "MatchFun(.(x))", ".(x)"] {
        assert_eq!(messages(&format!("function(x) declare(oak({entries}))")), [
            block
        ]);
    }
    assert_eq!(
        messages("function(x) declare(oak({ Returns(Never) }, x = Character))"),
        ["The block comes last, after the named entries."]
    );
    assert_eq!(
        messages("function(x) declare(oak({ .(x) }, { Returns(Never) }))"),
        ["A declaration has one block."]
    );
    assert!(parse_clean("function(x) declare(oak({}))")
        .statements
        .is_empty());
}

#[test]
fn test_unknown_and_misplaced_statements() {
    let operation = "A statement is an operation such as `Attach()`, `Source()`, `Assign()`, `BindingOperator`, `Eval()`, `Bquote()`, `Substitute()`, `Get()`, `GetFunction()` or `MatchFun()`, a `.()` hole, `Returns()` or `ReturnEarly()`.";
    assert_eq!(messages("function(x) declare(oak({ Mutate(.(x)) }))"), [
        "Unknown name `Mutate`. A name outside Oak's core vocabulary is written with its package, as in `pkg::Mutate`."
    ]);
    for statement in ["Character", "PackageName", "BareName", "Never"] {
        assert_eq!(
            messages(&format!("function(x) declare(oak({{ {statement} }}))")),
            [format!("`{statement}` can't be used here. {operation}")]
        );
    }
    assert_eq!(messages("function(x) declare(oak({ x + 1 }))"), [operation]);
    assert_eq!(
        messages("function(x) declare(oak({ .(parent.frame()) }))"),
        ["A hole written as a statement holds a formal or `substitute()` of one."]
    );
}

// Evaluation of a value and of the written expression

#[test]
fn test_eval_of_the_written_expression_is_an_in_place_visit() {
    let declaration = parse_clean(
        "function(expr, envir = parent.frame(), enclos) declare(oak({ Returns(Eval(.(substitute(expr)), envir = .(envir), enclos = if (.(missing(enclos))) .(parent.frame()) else .(enclos))) }))",
    );
    let enclos = if_missing(2, environment(EnvOperation::ParentFrame), force(2));
    assert_eq!(visits(&declaration), [("expr", ArgumentVisit::InPlace {
        envir: Some(&force(1)),
        enclos: Some(&enclos),
        timing: EvalTiming::Eager,
    })]);
    // In place is not an evaluation of a value, and its result is opaque.
    assert!(!declaration.has_eval());
    assert!(declaration.is_semantic());
    assert_eq!(declaration.return_operand(), None);
    assert!(!declaration.has_value());

    let declaration =
        parse_clean("function(expr) declare(oak({ Eval(.(substitute(expr)), eager = FALSE) }))");
    assert_eq!(visits(&declaration), [("expr", ArgumentVisit::InPlace {
        envir: None,
        enclos: None,
        timing: EvalTiming::Lazy,
    })]);

    // Operation arguments go through R's matcher, so a partial name is
    // accepted.
    assert_eq!(
        parse_clean(
            "function(data, expr) declare(oak({ Eval(enc = .(parent.frame()), .(substitute(expr)), env = .(data)) }))"
        ),
        parse_clean(
            "function(data, expr) declare(oak({ Eval(.(substitute(expr)), envir = .(data), enclos = .(parent.frame())) }))"
        )
    );
}

#[test]
fn test_eval_of_a_value_is_indirect() {
    let declaration = parse_clean(
        "function(expr, envir = parent.frame()) declare(oak({ Returns(Eval(.(expr), envir = .(envir))) }))",
    );
    assert_eq!(visits(&declaration), []);
    assert!(declaration.has_eval());
    let Some(eval) = declaration.indirect_eval() else {
        panic!("Expected an indirect evaluation")
    };
    assert_eq!((eval.expr, eval.envir), (formal(0), Some(&force(1))));
}

#[test]
fn test_invalid_eval_operands() {
    assert_eq!(
        messages("function(expr) declare(oak({ Eval(.(expr), eager = FALSE) }))"),
        ["`eager = FALSE` takes the expression the caller wrote, `.(substitute(x))`: Oak can't delay evaluating a value."]
    );
    assert_eq!(
        messages("function(expr) declare(oak({ Eval(.(substitute(expr)), eager = 1) }))"),
        ["`eager` must be `TRUE` or `FALSE`."]
    );
    let expected = "`Eval()` takes `.(x)`, a value that is code, or `.(substitute(x))`, the expression the caller wrote.";
    for expr in [
        ".(parent.frame())",
        "if (.(missing(x))) .(x) else .(substitute(x))",
    ] {
        assert_eq!(
            messages(&format!("function(x) declare(oak({{ Eval({expr}) }}))")),
            [expected]
        );
    }
    assert_eq!(messages("function(x) declare(oak({ Eval(\"foo\") }))"), [
        "Expected a `.()` hole, or an `if` whose condition is a hole."
    ]);
    assert_eq!(
        messages("function(e) declare(oak({ Eval(envir = .(e)) }))"),
        ["`Eval` needs an argument for `expr`."]
    );
    assert_eq!(
        messages(
            "function(x, e) declare(oak({ Eval(.(substitute(x)), enclos = .(e), enclos = .(e)) }))"
        ),
        ["The arguments don't match `Eval(expr, envir, enclos, eager)`."]
    );
}

#[test]
fn test_bquote_and_substitute_read_the_written_expression() {
    let declaration = parse_clean(
        "function(expr, where = parent.frame(), splice = FALSE) declare(oak({ Returns(Bquote(.(substitute(expr)), where = .(where), splice = .(splice))) }))",
    );
    assert_eq!(visits(&declaration), [("expr", ArgumentVisit::Bquote {
        where_env: Some(&force(1)),
        splice: Some(&force(2)),
    })]);
    let declaration = parse_clean(
        "function(expr, env) declare(oak({ Returns(Substitute(.(substitute(expr)), env = if (.((missing(env)))) .(parent.frame()) else .(env))) }))",
    );
    let env = if_missing(1, environment(EnvOperation::ParentFrame), force(1));
    assert_eq!(visits(&declaration), [(
        "expr",
        ArgumentVisit::Substitute { env: Some(&env) }
    )]);
    let declaration =
        parse_clean("function(x, s) declare(oak({ Bquote(.(substitute(x)), spl = .(s)) }))");
    assert_eq!(visits(&declaration), [("x", ArgumentVisit::Bquote {
        where_env: None,
        splice: Some(&force(1)),
    })]);

    for operation in ["Bquote", "Substitute"] {
        assert_eq!(
            messages(&format!("function(x) declare(oak({{ {operation}(.(x)) }}))")),
            [format!(
                "`{operation}()` takes the expression the caller wrote, as in `{operation}(.(substitute(expr)))`."
            )]
        );
    }
    assert_eq!(
        messages(
            "function(x, w) declare(oak({ Bquote(.(substitute(x)), where = .(w), env = .(w)) }))"
        ),
        ["The arguments don't match `Bquote(expr, where, splice)`."]
    );
    assert_eq!(
        messages("function(x) declare(oak({ Bquote(.(substitute(x)), splice = TRUE) }))"),
        ["Expected a `.()` hole, or an `if` whose condition is a hole."]
    );
    assert_eq!(
        messages("function(x, w) declare(oak({ Bquote(.(substitute(x)), where = .(z)) }))"),
        ["`z` is not a formal of this function."]
    );
}

// Coherent visits

#[test]
fn test_a_retained_expression_is_captured_unless_its_value_is_read() {
    let quote = parse_clean("function(expr) declare(oak({ Returns(.(substitute(expr))) }))");
    assert_eq!(visits(&quote), [("expr", ArgumentVisit::Capture)]);
    assert_eq!(quote.returns_quoted_formal(), Some("expr"));
    assert!(quote.is_semantic());

    // `function(x) { force(x); substitute(x) }`: one ordinary visit, and the
    // result still denotes the written expression.
    for source in [
        "function(x) declare(oak({ .(x); Returns(.(substitute(x))) }))",
        "function(x) declare(oak({ Attach(.(x)); Returns(.(substitute(x))) }))",
    ] {
        let declaration = parse_clean(source);
        assert_eq!(visits(&declaration), [], "{source}");
        assert_eq!(declaration.returns_quoted_formal(), Some("x"));
    }

    // A standalone capture whose later use is unknown.
    let capture = parse_clean("function(x) declare(oak({ .(substitute(x)) }))");
    assert_eq!(visits(&capture), [("x", ArgumentVisit::Capture)]);

    // Retaining the expression alongside an evaluation in place takes no
    // second scope.
    let declaration = parse_clean(
        "function(x) declare(oak({ Eval(.(substitute(x))); Returns(.(substitute(x))) }))",
    );
    assert_eq!(visits(&declaration), [("x", ArgumentVisit::InPlace {
        envir: None,
        enclos: None,
        timing: EvalTiming::Eager,
    })]);
}

/// The range of the `nth` occurrence of `needle` in `source`, from 0.
fn nth_range(source: &str, needle: &str, nth: usize) -> TextRange {
    let Some((start, _)) = source.match_indices(needle).nth(nth) else {
        panic!("`{needle}` not {nth} times in `{source}`");
    };
    let (Ok(start), Ok(len)) = (u32::try_from(start), u32::try_from(needle.len())) else {
        panic!("offset out of range");
    };
    TextRange::at(TextSize::from(start), TextSize::from(len))
}

/// A conflict is reported at one statement and names the position of the
/// other, so that two identical statements can be told apart.
#[test]
fn test_a_written_expression_evaluated_twice_is_a_conflict() {
    let read = |operation: &str, other: TextRange| {
        format!(
            "`x` is read as a value here, but `{operation}()` at {other:?} evaluates its written expression."
        )
    };
    let twice = |operation: &str, first: &str, other: TextRange| {
        format!(
            "`x` is evaluated as written here by `{operation}()` and at {other:?} by `{first}()`."
        )
    };
    for (statements, site, other, message) in [
        (
            ".(x); Eval(.(substitute(x)))",
            (".(x)", 0),
            ("Eval(.(substitute(x)))", 0),
            read as fn(&str, TextRange) -> String,
        ),
        (
            "Eval(.(substitute(x))); .(x)",
            (".(x)", 0),
            ("Eval(.(substitute(x)))", 0),
            read,
        ),
        (
            "Eval(.(substitute(x)), envir = .(x))",
            ("Eval(.(substitute(x)), envir = .(x))", 0),
            ("Eval(.(substitute(x)), envir = .(x))", 0),
            read,
        ),
        (
            "Eval(.(substitute(x)), envir = if (.(is.environment(x))) .(globalenv()) else .(parent.frame()))",
            ("Eval(.(substitute(x)), envir = if (.(is.environment(x))) .(globalenv()) else .(parent.frame()))", 0),
            ("Eval(.(substitute(x)), envir = if (.(is.environment(x))) .(globalenv()) else .(parent.frame()))", 0),
            read,
        ),
    ] {
        let source = format!("function(x) declare(oak({{ {statements} }}))");
        let parsed = parse_source(&source);
        let expected = DeclarationDiagnostic {
            range: nth_range(&source, site.0, site.1),
            message: message("Eval", nth_range(&source, other.0, other.1)),
        };
        assert_eq!(parsed.diagnostics, [expected], "{source}");
        // The statements are kept, and the evaluation decides the visit.
        assert!(!visits(&parsed.declaration).is_empty());
    }

    let source = "function(x) declare(oak({ Bquote(.(substitute(x)), where = .(x)) }))";
    let statement = range_of(source, "Bquote(.(substitute(x)), where = .(x))");
    assert_eq!(parse_source(source).diagnostics, [DeclarationDiagnostic {
        range: statement,
        message: read("Bquote", statement),
    }]);

    for (statements, second, first, operations) in [
        (
            "Eval(.(substitute(x))); Eval(.(substitute(x)), eager = FALSE)",
            ("Eval(.(substitute(x)), eager = FALSE)", 0),
            ("Eval(.(substitute(x)))", 0),
            ("Eval", "Eval"),
        ),
        (
            "Eval(.(substitute(x))); Substitute(.(substitute(x)))",
            ("Substitute(.(substitute(x)))", 0),
            ("Eval(.(substitute(x)))", 0),
            ("Substitute", "Eval"),
        ),
        // Two identical evaluations in place are rejected too. The position
        // tells them apart.
        (
            "Eval(.(substitute(x))); Eval(.(substitute(x)))",
            ("Eval(.(substitute(x)))", 1),
            ("Eval(.(substitute(x)))", 0),
            ("Eval", "Eval"),
        ),
    ] {
        let source = format!("function(x) declare(oak({{ {statements} }}))");
        let parsed = parse_source(&source);
        assert_eq!(
            parsed.diagnostics,
            [DeclarationDiagnostic {
                range: nth_range(&source, second.0, second.1),
                message: twice(
                    operations.0,
                    operations.1,
                    nth_range(&source, first.0, first.1)
                ),
            }],
            "{source}"
        );
        assert!(!visits(&parsed.declaration).is_empty());
    }
}

/// `delayedAssign()` evaluates its captured value when the binding is
/// forced, so the declaration can't also read it now or evaluate it in
/// place. The value installs no visit of its own: the scan handles it.
#[test]
fn test_a_delayed_value_is_evaluated_once() {
    let delayed = "Assign(.(x), .(substitute(value)), envir = .(e), value_envir = .(e))";
    let declaration = parse_clean(&format!(
        "function(x, value, e) declare(oak({{ {delayed} }}))"
    ));
    assert_eq!(visits(&declaration), []);
    assert!(declaration.assign_operands().is_some());

    let source = format!("function(x, value, e) declare(oak({{ {delayed}; Returns(.(value)) }}))");
    assert_eq!(parse_source(&source).diagnostics, [DeclarationDiagnostic {
        range: range_of(&source, "Returns(.(value))"),
        message: format!(
            "`value` is read as a value here, but `Assign()` at {:?} evaluates its written expression.",
            range_of(&source, delayed)
        ),
    }]);
    let source =
        format!("function(x, value, e) declare(oak({{ Eval(.(substitute(value))); {delayed} }}))");
    assert_eq!(parse_source(&source).diagnostics, [DeclarationDiagnostic {
        range: range_of(&source, delayed),
        message: format!(
            "`value` is evaluated as written here by `Assign()` and at {:?} by `Eval()`.",
            range_of(&source, "Eval(.(substitute(value)))")
        ),
    }]);
    // Without `value_envir`, the captured value is bound as it is.
    parse_clean(
        "function(x, value, e) declare(oak({ Assign(.(x), .(substitute(value)), envir = .(e)); Returns(.(value)) }))",
    );
}

/// Retaining the written expression never replaces an evaluation of it,
/// whichever comes first: a delayed `Assign()` keeps its own handling, and
/// an evaluation in place keeps its visit.
#[test]
fn test_retained_syntax_never_overrides_an_evaluation() {
    let delayed = "Assign(.(x), .(substitute(value)), envir = .(e), value_envir = .(e))";
    for statements in [
        format!("{delayed}; Returns(.(substitute(value)))"),
        format!("{delayed}; .(substitute(value))"),
        format!(".(substitute(value)); {delayed}"),
    ] {
        let declaration = parse_clean(&format!(
            "function(x, value, e) declare(oak({{ {statements} }}))"
        ));
        assert_eq!(visits(&declaration), [], "{statements}");
    }
    for statements in [
        "Eval(.(substitute(x))); Returns(.(substitute(x)))",
        "Eval(.(substitute(x))); .(substitute(x))",
        ".(substitute(x)); Eval(.(substitute(x)))",
    ] {
        let declaration = parse_clean(&format!("function(x) declare(oak({{ {statements} }}))"));
        assert_eq!(
            visits(&declaration),
            [("x", ArgumentVisit::InPlace {
                envir: None,
                enclos: None,
                timing: EvalTiming::Eager,
            })],
            "{statements}"
        );
    }
}

/// Every branch of a result can retain the written expression. A branch
/// that reads the value makes the argument an ordinary one.
#[test]
fn test_retained_syntax_in_result_branches_is_captured() {
    let declaration = parse_clean(
        "function(x, flag = TRUE) declare(oak({ Returns(if (.(flag)) .(substitute(x)) else .(substitute(x))) }))",
    );
    assert_eq!(visits(&declaration), [("x", ArgumentVisit::Capture)]);
    let declaration = parse_clean(
        "function(x, flag = TRUE) declare(oak({ Returns(if (.(flag)) .(x) else .(substitute(x))) }))",
    );
    assert_eq!(visits(&declaration), []);
}

/// The attach reads the package's written name, but the scan still visits
/// the argument as an ordinary one. That known gap is pinned by
/// `test_library_bare_package_is_still_a_value_read`; the operand installs
/// no visit here.
#[test]
fn test_attach_operand_installs_no_visit() {
    for operand in [
        ".(substitute(pkg))",
        "if (.(only)) .(pkg) else .(substitute(pkg))",
    ] {
        let declaration = parse_clean(&format!(
            "function(pkg, only = FALSE) declare(oak(pkg = PackageName, {{ Attach({operand}) }}))"
        ));
        assert_eq!(visits(&declaration), []);
        assert!(!declaration.has_argument_effects());
    }
}

#[test]
fn test_missing_does_not_read_its_formal() {
    let declaration = parse_clean(
        "function(expr, env) declare(oak({ Eval(.(substitute(expr)), envir = if (.(missing(expr))) .(env) else .(parent.frame())) }))",
    );
    assert_eq!(visits(&declaration).len(), 1);
}

// Lookups

#[test]
fn test_lookups_are_not_handlers() {
    let source = "function(x, y, z, f) declare(oak(f = Character, { Get(.(x)); if (.(is.character(y))) GetFunction(.(y)); MatchFun(.(z)); Returns(MatchFun(.(f))) }))";
    let declaration = parse_clean(source);
    assert_eq!(declaration.lookups().collect::<Vec<_>>(), [
        (formal(0), Lookup::Get),
        (formal(1), Lookup::GetFunction),
        (formal(2), Lookup::MatchFun),
        (formal(3), Lookup::MatchFun),
    ]);
    // A lookup that supplies the result is still not a handler.
    assert!(!declaration.is_semantic());
    assert!(declaration.only_lookups());
    assert_eq!(visits(&declaration), []);
    assert_eq!(declaration.return_operand(), None);
    assert_canonical(source);

    for result in ["Returns(Get(.(x)))", "Returns(MatchFun(.(x)))"] {
        let declaration = parse_clean(&format!("function(x) declare(oak({{ {result} }}))"));
        assert!(!declaration.is_semantic());
        assert!(!declaration.has_effects());
        assert!(declaration.only_lookups());
    }
    // A tag or a type result besides the lookup is more than a lookup.
    assert!(
        !parse_clean("function(x) declare(oak(x = PackageName, { MatchFun(.(x)) }))")
            .only_lookups()
    );
    assert!(
        !parse_clean("function(x) declare(oak({ MatchFun(.(x)); Returns(Character) }))")
            .only_lookups()
    );
}

/// `ForwardCallerArguments` tells rename about forwarding without giving
/// the scan an effect to apply or specifying a return value.
#[test]
fn test_forward_caller_arguments() {
    let source = "function(generic, object) declare(oak({ ForwardCallerArguments }))";
    let declaration = parse_clean(source);
    assert!(declaration.forwards_caller_arguments());
    assert!(!declaration.is_semantic());
    assert!(!declaration.has_effects());
    assert!(!declaration.has_argument_lookups());
    assert_eq!(visits(&declaration), []);
    assert_eq!(declaration.return_operand(), None);
    assert_canonical(source);

    // Using the function's own `...` doesn't imply that it forwards its
    // caller's arguments.
    let source = "function(...) declare(oak({ Returns(Combine(...)) }))";
    assert!(!parse_clean(source).forwards_caller_arguments());

    let forwarding: Vec<String> = packages()
        .flat_map(|package| {
            let Some(source) = text(package) else {
                panic!("no stub for `{package}`");
            };
            let stub = parse_stub(&parse(source, RParserOptions::default()).tree());
            let names: Vec<String> = stub
                .declarations()
                .filter(|(_, declaration)| declaration.forwards_caller_arguments())
                .map(|(name, _)| format!("{package}::{name}"))
                .collect();
            names
        })
        .collect();
    assert_eq!(forwarding, ["base::NextMethod", "base::UseMethod"]);
}

#[test]
fn test_forward_caller_arguments_rejections() {
    assert_eq!(
        messages("function(x) declare(oak({ ForwardCallerArguments(.(x)) }))"),
        ["The arguments don't match `ForwardCallerArguments()`."]
    );
    assert_eq!(
        messages("function(x) declare(oak(x = ForwardCallerArguments))"),
        ["Operations go in the final block, as in `oak({ MatchFun(.(FUN)) })`, not in a named entry."]
    );
}

#[test]
fn test_get_function_needs_its_character_guard() {
    let guard = "`GetFunction(.(what))` is written under `if (.(is.character(what)))`: R looks up a string as a function and uses a function as it is.";
    for statement in ["GetFunction(.(what))", "Returns(GetFunction(.(what)))"] {
        assert_eq!(
            messages(&format!(
                "function(what, x) declare(oak({{ {statement} }}))"
            )),
            [guard]
        );
    }
    for (statement, message) in [
        (
            "if (.(is.character(x))) GetFunction(.(what))",
            "The guard tests `x`, but `GetFunction()` looks up `what`.",
        ),
        (
            "if (.(is.character(what))) MatchFun(.(what))",
            "Only `GetFunction()` takes an `is.character()` guard.",
        ),
        (
            "if (.(is.character(what))) GetFunction(.(what)) else Get(.(what))",
            "A guarded statement has no `else`.",
        ),
        (
            "if (.(is.function(what))) GetFunction(.(what))",
            "A statement's `if` tests `.(is.character(x))` for the formal `x` that `GetFunction()` looks up, as in `if (.(is.character(what))) GetFunction(.(what))`.",
        ),
        (
            "if (.(what)) GetFunction(.(what))",
            "A statement's `if` tests `.(is.character(x))` for the formal `x` that `GetFunction()` looks up, as in `if (.(is.character(what))) GetFunction(.(what))`.",
        ),
    ] {
        assert_eq!(
            messages(&format!("function(what, x) declare(oak({{ {statement} }}))")),
            [message],
            "{statement}"
        );
    }
    // Braces around the guarded operation read the same.
    assert_eq!(
        parse_clean(
            "function(what) declare(oak({ if (.(is.character(what))) { GetFunction(.(what)) } }))"
        ),
        parse_clean(
            "function(what) declare(oak({ if (.(is.character(what))) GetFunction(.(what)) }))"
        )
    );
}

#[test]
fn test_lookup_operands() {
    for lookup in ["Get", "GetFunction", "MatchFun"] {
        assert_eq!(
            messages(&format!("function(x) declare(oak({{ {lookup} }}))")),
            [format!(
                "Write the formal `{lookup}()` looks up, as in `{lookup}(.(FUN))`."
            )]
        );
        assert_eq!(
            messages(&format!(
                "function(x) declare(oak({{ {lookup}(.(substitute(x))) }}))"
            )),
            [format!(
                "`{lookup}()` takes a formal's value, as in `{lookup}(.(FUN))`."
            )]
        );
    }
    assert_eq!(messages("function(...) declare(oak({ MatchFun(.(...)) }))"), [
        "A `.()` hole holds the value of one formal, and the dots are not one value. Write a bare `...` where an operation takes the dots, as in `Combine(...)`."
    ]);
}

#[test]
fn test_get_function_takes_an_environment() {
    let declaration = parse_clean(
        "function(FUN) declare(oak({ if (.(is.character(FUN))) GetFunction(.(FUN), envir = .(asNamespace(\"base\"))) }))",
    );
    assert_eq!(declaration.lookups().collect::<Vec<_>>(), [(
        formal(0),
        Lookup::GetFunction
    )]);
    let guarded = |operation: &str| {
        format!("function(x, e) declare(oak({{ if (.(is.character(x))) {operation} }}))")
    };
    for (source, message) in [
        (
            guarded("GetFunction(.(x), envir = .(asNamespace(e)))"),
            "`asNamespace()` in a hole takes a string literal, as in `.(asNamespace(\"base\"))`.",
        ),
        (
            guarded("GetFunction(.(x), envir = .(asNamespace()))"),
            "`asNamespace()` in a hole takes a string literal, as in `.(asNamespace(\"base\"))`.",
        ),
        (
            guarded("GetFunction(.(x), envir = .(substitute(e)))"),
            "`GetFunction()`'s `envir` takes a formal, an environment operation such as `.(globalenv())`, or `.(asNamespace(\"pkg\"))`.",
        ),
        (
            "function(x) declare(oak({ Eval(.(substitute(x)), envir = .(asNamespace(\"base\"))) }))".to_string(),
            "`.(asNamespace(\"pkg\"))` is only allowed as the `envir` of `GetFunction()`.",
        ),
        (
            "function(x) declare(oak({ Returns(.(asNamespace(\"base\"))) }))".to_string(),
            "`.(asNamespace(\"pkg\"))` is only allowed as the `envir` of `GetFunction()`.",
        ),
        (
            "function(x, e) declare(oak({ MatchFun(.(x), envir = .(e)) }))".to_string(),
            "Only `GetFunction()` takes an `envir`.",
        ),
        (
            "function(x, e) declare(oak({ Get(.(x), envir = .(e)) }))".to_string(),
            "Only `GetFunction()` takes an `envir`.",
        ),
    ] {
        assert_eq!(messages(&source), [message], "{source}");
    }
}

/// The bundled stubs whose `GetFunction()` takes an `envir` write back as
/// they read.
#[test]
fn test_lookup_environment_stubs_round_trip() {
    let declarations = crate::stubs::bundled_declarations();
    for function in ["do.call", "kronecker", "Vectorize"] {
        let Some(declaration) = declarations.lookup_declaration("base", function) else {
            panic!("Missing base::{function}")
        };
        let text = declaration.to_string();
        assert!(text.contains("envir = "), "{text}");
        let reparsed = parse_clean(&text);
        assert_eq!(&reparsed, declaration);
        assert_eq!(reparsed.to_string(), text);
    }
}

#[test]
fn test_lookups_are_rejected_with_handlers_in_either_order() {
    for (statements, lookup) in [
        (
            "MatchFun(.(f)); Returns(.(substitute(x)))",
            "MatchFun(.(f))",
        ),
        ("Attach(.(x)); Get(.(f))", "Get(.(f))"),
        ("Get(.(f)); Returns(Combine())", "Get(.(f))"),
        (
            "Eval(.(substitute(x))); Returns(MatchFun(.(f)))",
            "Returns(MatchFun(.(f)))",
        ),
        (
            "if (.(is.character(f))) GetFunction(.(f)); Source(.(x), envir = .(globalenv()))",
            "if (.(is.character(f))) GetFunction(.(f))",
        ),
    ] {
        let source = format!("function(x, f, ...) declare(oak({{ {statements} }}))");
        let parsed = parse_source(&source);
        assert!(parsed.declaration.is_semantic());
        assert_eq!(parsed.declaration.lookups().next(), None);
        assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
            range: range_of(&source, lookup),
            message: String::from(
                "A lookup operation can't be used in a declaration with handlers."
            ),
        }]);
    }
    parse_clean("function(f) declare(oak({ MatchFun(.(f)); Returns(Never) }))");
}

// Order of the statements

const ORDER: &str = "Oak applies a call's evaluations of written arguments first, then `Assign()` or `BindingOperator`, then `Attach()`, then `Source()`.";

#[test]
fn test_statements_follow_the_order_the_scan_applies() {
    assert_canonical(
        "function(pkg, file) declare(oak({ Attach(.(substitute(pkg))); Source(.(file), envir = .(globalenv())) }))",
    );
    assert_canonical(
        "function(x, value, expr) declare(oak({ Eval(.(substitute(expr))); Assign(.(x), .(value), envir = .(parent.frame())) }))",
    );
    for (statements, later, earlier) in [
        (
            "Source(.(file), envir = .(globalenv())); Attach(.(pkg))",
            "Attach()",
            "Source()",
        ),
        (
            "Assign(.(x), .(value), envir = .(parent.frame())); Eval(.(substitute(expr)))",
            "Eval(.(substitute()))",
            "Assign()",
        ),
        (
            "Attach(.(pkg)); BindingOperator",
            "BindingOperator",
            "Attach()",
        ),
        (
            "Source(.(file), envir = .(globalenv())); Bquote(.(substitute(expr)))",
            "Bquote()",
            "Source()",
        ),
    ] {
        let source =
            format!("function(pkg, file, x, value, expr) declare(oak({{ {statements} }}))");
        let parsed = parse_source(&source);
        assert_eq!(
            parsed
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.message.as_str())
                .collect::<Vec<_>>(),
            [format!("`{later}` can't come after `{earlier}`. {ORDER}")]
        );
        // The statement out of order is left out.
        assert_eq!(parsed.declaration.statements.len(), 1);
    }
}

/// When `Eval(.(x))` recovers the code to scan, the scan follows that code
/// and returns before it applies the call's other operations or visits its
/// arguments, so none of them can be declared beside it, wherever written.
#[test]
fn test_an_eval_of_a_value_takes_no_sibling_effects() {
    for other in [
        "Attach(.(pkg))",
        "Source(.(pkg), envir = .(globalenv()))",
        "Assign(.(pkg), .(value), envir = .(parent.frame()))",
        "BindingOperator",
        "Eval(.(substitute(value)))",
        "Bquote(.(substitute(value)))",
        ".(substitute(value))",
        "Returns(.(substitute(value)))",
        "ReturnEarly(.(value))",
    ] {
        let mut orders = vec![format!("Eval(.(expr)); {other}")];
        // Reversing the order would test the requirement that `Returns()`
        // and `ReturnEarly()` come last, not the restriction on `Eval()`.
        if !other.starts_with("Return") {
            orders.push(format!("{other}; Eval(.(expr))"));
        }
        for statements in orders {
            let source = format!("function(expr, pkg, value) declare(oak({{ {statements} }}))");
            let messages = messages(&source);
            let [message] = messages.as_slice() else {
                panic!("Expected one diagnostic for `{source}`: {messages:?}")
            };
            assert!(
                message.starts_with("An `Eval()` of a value can't be combined with ") &&
                    message.ends_with(": when Oak follows the evaluated code, it applies none of the call's other operations."),
                "{source}: {message}"
            );
        }
    }
    // Lookups and types don't interact with the scan of the code.
    parse_clean("function(expr) declare(oak({ Returns(Eval(.(expr))) }))");
}

#[test]
fn test_returns_comes_last_and_once() {
    let source = "function(x) declare(oak({ Returns(Never); .(x) }))";
    let parsed = parse_source(source);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, ".(x)"),
        message: String::from("`Returns()` comes last in the block."),
    }]);
    assert_eq!(parsed.declaration.statements, [Statement::Returns(
        Operand::Type(TypeExpr::Never)
    )]);

    for statements in [
        "Returns(Never); Returns(.(x))",
        "Returns(Combine(...)); Returns(Never)",
        "Returns(Never); Returns(Combine(...))",
    ] {
        assert_eq!(
            messages(&format!(
                "function(x, ...) declare(oak({{ {statements} }}))"
            )),
            ["`Returns()` comes last in the block."]
        );
    }
}

#[test]
fn test_return_early_round_trips() {
    let source = "function(value = NULL) declare(oak({ ReturnEarly(.(value)) }))";
    let declaration = parse_clean(source);
    assert_eq!(declaration.statements, [Statement::ReturnEarly(force(0))]);
    assert_eq!(declaration.return_early(), Some(&force(0)));
    assert_eq!(declaration.return_operand(), None);
    assert!(declaration.has_effects());
    assert!(declaration.is_semantic());
    // Forcing `value` needs no special argument visit.
    assert_eq!(visits(&declaration), []);
    assert_round_trip(source);

    let table = crate::stubs::bundled_declarations();
    let Some(stub) = table.lookup_declaration("base", "return") else {
        panic!("no declaration for `base::return`");
    };
    assert_eq!(*stub, declaration);
}

#[test]
fn test_return_early_rejections() {
    for (statements, message) in [
        (
            "ReturnEarly(.(value)); Returns(Never)",
            "`Returns()` and `ReturnEarly()` can't be combined: a call that returns early supplies no value to its caller.",
        ),
        (
            "Returns(Never); ReturnEarly(.(value))",
            "`Returns()` and `ReturnEarly()` can't be combined: a call that returns early supplies no value to its caller.",
        ),
        (
            "ReturnEarly(.(value)); .(value)",
            "`ReturnEarly()` comes last in the block.",
        ),
        (
            "ReturnEarly(.(value)); ReturnEarly(.(value))",
            "A declaration holds at most one `ReturnEarly()`.",
        ),
        (
            "ReturnEarly(Never)",
            "Expected a `.()` hole, or an `if` whose condition is a hole.",
        ),
        (
            "ReturnEarly(.(substitute(value)))",
            "`ReturnEarly()` takes a formal's value, as in `ReturnEarly(.(value))`.",
        ),
        (
            "ReturnEarly(.(parent.frame()))",
            "`ReturnEarly()` takes a formal's value, as in `ReturnEarly(.(value))`.",
        ),
        (
            "Returns(ReturnEarly(.(value)))",
            "`ReturnEarly` can't be used here. A statement is an operation such as `Attach()`, `Source()`, `Assign()`, `BindingOperator`, `Eval()`, `Bquote()`, `Substitute()`, `Get()`, `GetFunction()` or `MatchFun()`, a `.()` hole, `Returns()` or `ReturnEarly()`.",
        ),
    ] {
        let source = format!("function(value = NULL) declare(oak({{ {statements} }}))");
        assert_eq!(messages(&source), [message], "{source}");
    }
}

/// An operation inside `Returns()` is held once with the same operation
/// written as a statement.
#[test]
fn test_an_operation_inside_returns_is_held_once_too() {
    for (plain, returned, message) in [
        (
            "Eval(.(x))",
            "Eval(.(v))",
            "A declaration holds at most one `Eval()` of a value.",
        ),
        (
            "Source(.(x), envir = .(e))",
            "Source(.(v), envir = .(e))",
            "A declaration holds at most one `Source()`.",
        ),
        (
            "Attach(.(x))",
            "Attach(.(v))",
            "A declaration holds at most one `Attach()`.",
        ),
        (
            "Assign(.(x), .(v), envir = .(e))",
            "Assign(.(v), .(x), envir = .(e))",
            "A declaration holds at most one `Assign()` or `BindingOperator`.",
        ),
        (
            "BindingOperator",
            "BindingOperator(read = TRUE)",
            "A declaration holds at most one `Assign()` or `BindingOperator`.",
        ),
        (
            "Bquote(.(substitute(x)))",
            "Bquote(.(substitute(v)))",
            "A declaration holds at most one `Bquote()` or `Substitute()`.",
        ),
        (
            "Substitute(.(substitute(x)))",
            "Substitute(.(substitute(v)))",
            "A declaration holds at most one `Bquote()` or `Substitute()`.",
        ),
    ] {
        let source = format!("function(x, v, e) declare(oak({{ {plain}; Returns({returned}) }}))");
        let parsed = parse_source(&source);
        assert_eq!(
            parsed.diagnostics,
            [DeclarationDiagnostic {
                range: range_of(&source, &format!("Returns({returned})")),
                message: String::from(message),
            }],
            "{source}"
        );
        assert_eq!(parsed.declaration.statements.len(), 1, "{source}");
    }
}

#[test]
fn test_operations_held_once() {
    let source = "function(a, b) declare(oak({ Attach(.(a)); Attach(.(b)) }))";
    let parsed = parse_source(source);
    assert_eq!(operations(&parsed.declaration), [&Operation::Attach {
        package: force(0)
    }]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "Attach(.(b))"),
        message: String::from("A declaration holds at most one `Attach()`."),
    }]);
    for (statements, message) in [
        (
            "Assign(.(x), .(v), envir = .(e)); BindingOperator",
            "A declaration holds at most one `Assign()` or `BindingOperator`.",
        ),
        (
            "Bquote(.(substitute(x))); Substitute(.(substitute(v)))",
            "A declaration holds at most one `Bquote()` or `Substitute()`.",
        ),
        (
            "Eval(.(x)); Eval(.(v))",
            "A declaration holds at most one `Eval()` of a value.",
        ),
        (
            "Source(.(x), envir = .(e)); Source(.(v), envir = .(e))",
            "A declaration holds at most one `Source()`.",
        ),
    ] {
        assert_eq!(
            messages(&format!(
                "function(x, v, e) declare(oak({{ {statements} }}))"
            )),
            [message],
            "{statements}"
        );
    }
    // Evaluations in place of different formals each have a visit.
    let declaration = parse_clean(
        "function(x, y) declare(oak({ Eval(.(substitute(x))); Eval(.(substitute(y)), eager = FALSE) }))",
    );
    assert_eq!(visits(&declaration).len(), 2);
}

// Results

#[test]
fn test_results() {
    let declaration = parse_clean("function(...) declare(oak({ Returns(Never) }))");
    assert_eq!(
        declaration.return_operand(),
        Some(&Operand::Type(TypeExpr::Never))
    );
    assert!(!declaration.is_semantic());

    let declaration = parse_clean("function(x) declare(oak({ Returns(.(x)) }))");
    assert_eq!(declaration.return_operand(), Some(&force(0)));
    assert_eq!(
        declaration.display_return_type().map(|ty| ty.to_string()),
        Some(String::from(".(x)"))
    );

    let declaration = parse_clean(
        "function(x, flag) declare(oak({ Returns(if (.(flag)) Character else Never) }))",
    );
    assert_eq!(
        declaration.return_operand(),
        Some(&if_operand(
            1,
            Operand::Type(TypeExpr::Atomic(AtomicKind::Character)),
            Operand::Type(TypeExpr::Never)
        ))
    );
    let quote = parse_clean("function(expr) declare(oak({ Returns(.(substitute(expr))) }))");
    assert_eq!(
        quote.display_return_type().map(|ty| ty.to_string()),
        Some(String::from(".(substitute(expr))"))
    );
    assert_eq!(
        parse_clean("function(...) declare(oak({ Returns(Never) }))"),
        parse_clean("function(...) declare(oak({ Returns(Never()) }))")
    );
}

#[test]
fn test_environment_results() {
    let source = "function(fun = NULL) declare(oak({ Returns(if (.(missing(fun))) Environment(.(parent.frame()))) }))";
    assert_eq!(
        parse_clean(source).return_operand(),
        Some(&Operand::If {
            condition: Condition::Missing(formal(0)),
            then: Box::new(Operand::Type(TypeExpr::Environment(Some(Box::new(
                environment(EnvOperation::ParentFrame)
            ))))),
            otherwise: None,
        })
    );
    let bare = parse_clean("function(...) declare(oak({ Returns(Environment) }))");
    assert!(!bare.is_semantic());
    for source in [
        source,
        "function() declare(oak({ Returns(Environment(.(globalenv()))) }))",
        "function(n = 1) declare(oak({ Returns(if (.(missing(n))) Environment(.(parent.frame(2))) else Environment) }))",
        "function(parent = parent.frame()) declare(oak({ Returns(Environment(.(new.env(parent = parent)))) }))",
    ] {
        assert_round_trip(source);
        let declaration = parse_clean(source);
        assert!(declaration.is_semantic());
        assert!(!declaration.has_value());
    }
    assert_round_trip("function(e) declare(oak(e = Environment, { Returns(Environment) }))");
}

#[test]
fn test_environment_operand_is_only_a_result_type() {
    for entry in [
        "x = Environment(.(x))",
        "x = PackageName + Environment(.(x))",
        "{ pkg::Op(Environment(.(x))) }",
    ] {
        assert_eq!(messages(&format!("function(x) declare(oak({entry}))")), [
            "An environment operand is only allowed in `Returns(Environment(...))`."
        ]);
    }
    assert_eq!(
        messages("function(x) declare(oak({ pkg::Op(if (.(x)) Environment) }))"),
        ["An `if` operand needs an `else` branch."]
    );
    assert_eq!(
        messages("function() declare(oak({ Returns(Environment(.(new.env(parent = e)))) }))"),
        ["`e` is not a formal of this function."]
    );
    let declaration =
        parse_clean("function(e, x = new.env(parent = e)) declare(oak({ Returns(Environment) }))");
    assert_eq!(
        declaration.signature().formals()[1].default(),
        Some(&FormalDefault::Uninterpreted)
    );
}

#[test]
fn test_combine_is_a_result() {
    let declaration = parse_clean(
        "function(..., recursive = FALSE, use.names = TRUE) declare(oak({ Returns(Combine(..., recursive = .(recursive), use.names = .(use.names))) }))",
    );
    assert!(declaration.has_value());
    assert!(declaration.is_semantic());
    assert!(!declaration.has_effects());
    let Some(combine) = declaration.combine() else {
        panic!("Expected a combination")
    };
    assert_eq!(
        (combine.dots, combine.recursive, combine.use_names),
        (true, Some(&force(1)), Some(&force(2)))
    );
    assert_eq!(declaration.return_operand(), None);

    // The options follow the dots, so only their exact names match, as in
    // `c()`.
    let declaration =
        parse_clean("function(r, ...) declare(oak({ Returns(Combine(recursive = .(r), ...)) }))");
    assert_eq!(operations(&declaration), [&Operation::Combine {
        dots: Some(formal(1)),
        recursive: Some(force(0)),
        use_names: None,
    }]);
    assert_eq!(
        parse_clean("function(x) declare(oak({ Returns(Combine) }))"),
        parse_clean("function(x) declare(oak({ Returns(Combine()) }))")
    );
    assert_eq!(messages("function(...) declare(oak({ Combine(...) }))"), [
        "`Combine()` only describes a result: write `Returns(Combine(...))`."
    ]);
}

#[test]
fn test_combine_invalid_dots() {
    let dots_in_hole = "A `.()` hole holds the value of one formal, and the dots are not one value. Write a bare `...` where an operation takes the dots, as in `Combine(...)`.";
    let bare = "`Combine` takes the function's dots as a bare `...`, as in `Combine(...)`.";
    for (arguments, message) in [
        (".(...)", dots_in_hole),
        (".(x)", bare),
        ("..., ...", "`Combine` takes `...` once."),
        ("x = ...", bare),
        // A partial name doesn't reach an option after the dots, so the
        // argument goes to the dots.
        ("..., rec = .(x)", bare),
        (
            "..., recursive = .(x), recursive = .(x)",
            "The arguments don't match `Combine(..., recursive, use.names)`.",
        ),
    ] {
        assert_eq!(
            messages(&format!(
                "function(x, ...) declare(oak({{ Returns(Combine({arguments})) }}))"
            )),
            [message],
            "{arguments}"
        );
    }
    assert_eq!(
        messages("function(x) declare(oak({ Returns(Combine(...)) }))"),
        ["`...` is not a formal of this function."]
    );
}

// Operands

#[test]
fn test_attach_and_source_operands() {
    let declaration = parse_clean(
        "function(only, pkg) declare(oak({ Attach(if (.(only)) .(pkg) else .(substitute(pkg))) }))",
    );
    assert_eq!(
        declaration.attach_operand(),
        Some(&if_operand(0, force(1), substitute(1)))
    );
    assert_eq!(
        parse_clean("function(pkg) declare(oak({ Attach(package = .(pkg)) }))"),
        parse_clean("function(pkg) declare(oak({ Attach(.(pkg)) }))")
    );

    let declaration = parse_clean(
        "function(path) declare(oak({ Source(.(path), envir = .(globalenv()), target = \"file_or_dir\", recursive = TRUE) }))",
    );
    assert_eq!(
        declaration.source_operands(),
        Some((
            &force(0),
            &environment(EnvOperation::GlobalEnv),
            SourceTarget::FileOrDir(DirWalk::Recursive)
        ))
    );
    for (arguments, message) in [
        (
            "target = \"files\"",
            "`target` must be \"file\", \"dir\" or \"file_or_dir\".",
        ),
        (
            "recursive = TRUE",
            "`recursive` applies only to a `target` of \"dir\" or \"file_or_dir\".",
        ),
        (
            "echo = TRUE",
            "The arguments don't match `Source(path, envir, target, recursive)`.",
        ),
    ] {
        assert_eq!(
            messages(&format!("function(path) declare(oak({{ Source(.(path), envir = .(globalenv()), {arguments}) }}))")),
            [message]
        );
    }
    let source = "function(file) declare(oak({ Source(.(file)) }))";
    let parsed = parse_source(source);
    assert!(parsed.declaration.statements.is_empty());
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "Source(.(file))"),
        message: String::from("`Source` needs an argument for `envir`."),
    }]);
}

#[test]
fn test_assign_operands() {
    let declaration = parse_clean(
        "function(x, value, pos = -1, envir = as.environment(pos)) declare(oak({ Assign(.(x), .(value), envir = if (.(missing(envir))) { if (.(missing(pos))) .(parent.frame()) else .(envir) } else { .(envir) }) }))",
    );
    let Some(assign) = declaration.assign_operands() else {
        panic!("Expected an assignment")
    };
    assert_eq!(
        (assign.name, assign.value, assign.envir),
        (
            &force(0),
            &force(1),
            &if_missing(
                3,
                if_missing(2, environment(EnvOperation::ParentFrame), force(3)),
                force(3)
            )
        )
    );
    // Braces and parentheses around a branch read the same.
    assert_eq!(
        parse_clean(
            "function(x, value, pos = -1, envir = as.environment(pos)) declare(oak({ Assign(.(x), .(value), envir = if (.(missing(envir))) (if (.(missing(pos))) .(parent.frame()) else .(envir)) else .(envir)) }))",
        ),
        declaration
    );
    assert_eq!(
        parse_clean("function(lhs, rhs) declare(oak({ BindingOperator(read = TRUE) }))")
            .binding_operator(),
        Some(TargetAccess::ReadWrite)
    );
    assert_eq!(
        parse_clean("function(lhs, rhs) declare(oak({ BindingOperator() }))"),
        parse_clean("function(lhs, rhs) declare(oak({ BindingOperator }))")
    );
}

#[test]
fn test_type_outside_type_position_is_invalid() {
    assert_eq!(
        messages("function(x, flag) declare(oak({ Attach(if (.(flag)) Character else .(x)) }))"),
        ["Expected a `.()` hole, or an `if` whose condition is a hole."]
    );
}

// Holes and conditions

#[test]
fn test_second_generation_only_in_a_returned_environment() {
    for statement in [
        "Source(.(x), envir = .(parent.frame(2)))",
        "Eval(.(substitute(x)), envir = .(parent.frame(2)))",
        "Returns(.(parent.frame(2)))",
        "pkg::Op(.(parent.frame(n = 2L)))",
    ] {
        assert_eq!(
            messages(&format!("function(x) declare(oak({{ {statement} }}))")),
            ["`.(parent.frame(2))` is only allowed inside `Returns(Environment(...))`."]
        );
    }
    let canonical =
        parse_clean("function() declare(oak({ Returns(Environment(.(parent.frame(2)))) }))");
    for depth in ["2L", "2.0", "n = 2", "n = 2L"] {
        let source = format!(
            "function() declare(oak({{ Returns(Environment(.(parent.frame({depth})))) }}))"
        );
        assert_eq!(parse_clean(&source), canonical);
        assert_round_trip(&source);
    }
}

const HOLE_CONTENT: &str = "A `.()` hole holds a formal, `substitute()` of a formal, or one of `parent.frame()`, `globalenv()`, `environment()` and `new.env()`.";
const CONDITION: &str = "An `if` condition takes a formal in a hole, as in `.(x)`, `.(missing(x))` or `.(is.environment(x))`.";

#[test]
fn test_malformed_holes() {
    for (operand, message) in [
        (".()", "A `.()` hole takes exactly one unnamed argument."),
        (".(pkg, pkg)", "A `.()` hole takes exactly one unnamed argument."),
        (".(x = pkg)", "A `.()` hole takes exactly one unnamed argument."),
        (".(pkg + 1)", HOLE_CONTENT),
        (
            ".(substitute(\"pkg\"))",
            "`substitute()` in a hole takes a formal, as in `.(substitute(x))`.",
        ),
        (".(new.env(parent = baseenv()))", HOLE_CONTENT),
        (".(parent.frame(3))", HOLE_CONTENT),
        (".(unknown)", "`unknown` is not a formal of this function."),
        ("substitute(pkg)", "Expected a `.()` hole, or an `if` whose condition is a hole."),
        (
            "if (.(only)) .(pkg)",
            "An `if` operand needs an `else` branch.",
        ),
        ("if (pkg) .(pkg) else .(pkg)", CONDITION),
        ("if (.(substitute(pkg))) .(pkg) else .(pkg)", CONDITION),
        ("if (missing(pkg)) .(pkg) else .(pkg)", CONDITION),
        (
            "if (.(pkg)) { .(pkg); .(pkg) } else .(pkg)",
            "A braced operand holds exactly one expression.",
        ),
        ("{}", "A braced operand holds exactly one expression."),
        (
            ".(missing(pkg))",
            "`.(missing())` is only an `if` condition, as in `if (.(missing(envir))) .(parent.frame()) else .(envir)`.",
        ),
        (
            "...",
            "The dots are not one value. Only an operation that takes the dots, such as `Combine(...)`, accepts a bare `...`.",
        ),
        (
            "`...`",
            "The dots are not one value. Only an operation that takes the dots, such as `Combine(...)`, accepts a bare `...`.",
        ),
    ] {
        let source = format!("function(pkg, only, ...) declare(oak({{ Attach({operand}) }}))");
        let parsed = parse_source(&source);
        assert!(parsed.declaration.statements.is_empty(), "{operand}");
        assert_eq!(
            parsed
                .diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.message)
                .collect::<Vec<_>>(),
            [message],
            "{operand}"
        );
    }
    let source = "function(pkg) declare(oak({ Attach(.(unknown)) }))";
    assert_eq!(parse_source(source).diagnostics, vec![
        DeclarationDiagnostic {
            range: range_of(source, ".(unknown)"),
            message: String::from("`unknown` is not a formal of this function."),
        }
    ]);
}

#[test]
fn test_invalid_environment_result_and_predicate() {
    assert_eq!(
        messages("function() declare(oak({ Returns(Environment()) }))"),
        ["`Environment` needs an argument for `envir`."]
    );
    assert_eq!(
        messages("function(x) declare(oak({ Returns(.(is.environment(x))) }))"),
        [HOLE_CONTENT]
    );
    for argument in ["", "...", "x, x"] {
        assert_eq!(
            messages(&format!(
                "function(x, ...) declare(oak({{ Returns(if (.(is.environment({argument}))) Environment) }}))"
            )),
            [CONDITION]
        );
    }
}

#[test]
fn test_nested_if_and_missing_conditions() {
    let declaration = parse_clean(
        "function(a, b, x) declare(oak({ Attach(if (.(a)) (if (.(b)) .(x) else .(substitute(x))) else .(substitute(x))) }))",
    );
    assert_eq!(
        declaration.attach_operand(),
        Some(&if_operand(
            0,
            if_operand(1, force(2), substitute(2)),
            substitute(2)
        ))
    );
    let declaration = parse_clean(
        "function(file, local = FALSE, envir) declare(oak({ Source(.(file), envir = if (.(local)) (if (.(missing(envir))) .(parent.frame()) else .(envir)) else .(globalenv())) }))",
    );
    assert_eq!(
        declaration.source_operands().map(|(_, envir, _)| envir),
        Some(&if_operand(
            1,
            if_missing(2, environment(EnvOperation::ParentFrame), force(2)),
            environment(EnvOperation::GlobalEnv)
        ))
    );
}

#[test]
fn test_malformed_missing_conditions() {
    for condition in [
        "missing()",
        "missing(e, f)",
        "missing(x = e)",
        "missing(\"e\")",
        "missing(e + 1)",
        "missing((e))",
    ] {
        assert_eq!(
            messages(&format!(
                "function(e, f) declare(oak({{ Attach(if (.({condition})) .(e) else .(e)) }}))"
            )),
            ["`missing()` in a hole takes one formal, as in `.(missing(envir))`."],
            "{condition}"
        );
    }
    let source = "function(e) declare(oak({ Attach(if (.(missing(z))) .(e) else .(e)) }))";
    assert_eq!(parse_source(source).diagnostics, vec![
        DeclarationDiagnostic {
            range: range_of(source, ".(missing(z))"),
            message: String::from("`z` is not a formal of this function."),
        }
    ]);
    // Parentheses around the call itself are read through, as for
    // `substitute()`.
    parse_clean("function(x) declare(oak({ Returns(if (.((missing(x)))) Never else Character) }))");
}

#[test]
fn test_missing_of_dots() {
    let declaration = parse_clean(
        "function(...) declare(oak({ Returns(if (.(missing(...))) Never else Character) }))",
    );
    assert_eq!(
        declaration.return_operand(),
        Some(&if_missing(
            0,
            Operand::Type(TypeExpr::Never),
            Operand::Type(TypeExpr::Atomic(AtomicKind::Character))
        ))
    );
    // `missing(...)` is valid R, so the backticked spelling reads the same.
    assert_eq!(
        parse_clean(
            "function(...) declare(oak({ Returns(if (.(missing(`...`))) Never else Character) }))"
        ),
        declaration
    );
    assert_eq!(
        messages(
            "function(x) declare(oak({ Returns(if (.(missing(...))) Never else Character) }))"
        ),
        ["`...` is not a formal of this function."]
    );
}

/// Capturing the dots is not expressible: a hole holds one formal. The
/// spelling an author would try first gets the message for `substitute()`.
#[test]
fn test_dots_capture_is_rejected() {
    for statement in [".(substitute(...))", "Returns(.(substitute(...)))"] {
        let source = format!("function(...) declare(oak({{ {statement} }}))");
        let parsed = parse_source(&source);
        assert!(parsed.declaration.statements.is_empty());
        assert_eq!(parsed.diagnostics, [DeclarationDiagnostic {
            range: range_of(&source, ".(substitute(...))"),
            message: String::from(
                "`substitute()` in a hole takes a formal, as in `.(substitute(x))`."
            ),
        }]);
    }
}

#[test]
fn test_dots_in_a_hole_are_invalid() {
    let expected = "A `.()` hole holds the value of one formal, and the dots are not one value. Write a bare `...` where an operation takes the dots, as in `Combine(...)`.";
    for hole in [".(...)", ".(`...`)", ".(substitute(`...`))"] {
        let source = format!("function(...) declare(oak({{ Returns({hole}) }}))");
        let parsed = parse_source(&source);
        assert!(parsed.declaration.statements.is_empty());
        assert_eq!(
            parsed
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.message.as_str())
                .collect::<Vec<_>>(),
            [expected],
            "{hole}"
        );
    }
}

#[test]
fn test_dot_dot_n_formal_round_trips() {
    for name in ["..1", "..+1", ".. 1"] {
        let source = format!("function(`{name}`, x) declare(oak({{ Returns(if (.(missing(`{name}`))) .(`{name}`) else .(substitute(`{name}`))) }}))");
        assert_canonical(&source);
    }
}

// Package operations

#[test]
fn test_qualified_operations() {
    let declaration = parse_clean(
        "function(data, expr) declare(oak({ rlang::EvalTidy(.(substitute(expr)), .(data)); dplyr::Mutate(.data = .(data), Character); pkg::Effect; Returns(pkg::Result(.(data))) }))",
    );
    let qualified = |package: &str, name: &str, arguments: Vec<QualifiedArgument>| {
        Operation::Qualified(QualifiedOperation {
            package: String::from(package),
            name: String::from(name),
            arguments,
        })
    };
    let argument = |name: Option<&str>, value: Operand| QualifiedArgument {
        name: name.map(String::from),
        value,
    };
    assert_eq!(operations(&declaration), [
        &qualified("rlang", "EvalTidy", vec![
            argument(None, substitute(1)),
            argument(None, force(0)),
        ]),
        &qualified("dplyr", "Mutate", vec![
            argument(Some(".data"), force(0)),
            argument(None, Operand::Type(TypeExpr::Atomic(AtomicKind::Character))),
        ]),
        &qualified("pkg", "Effect", Vec::new()),
        &qualified("pkg", "Result", vec![argument(None, force(0))]),
    ]);
    // Oak stores them without interpreting them.
    assert!(!declaration.is_semantic());
    assert_eq!(visits(&declaration), []);
    assert_round_trip(
        "function(data, expr) declare(oak({ rlang::EvalTidy(.(substitute(expr)), .(data)); pkg::Effect; Returns(pkg::Result(.(data))) }))",
    );
}

/// A pipe declaration must return `magrittr::Pipe()` with both operands
/// captured in order. The scan doesn't treat it as an effect.
#[test]
fn test_magrittr_pipe_operation() {
    let failures: Vec<&str> = [
        (
            "function(lhs, rhs) declare(oak({ Returns(magrittr::Pipe(.(substitute(lhs)), .(substitute(rhs)))) }))",
            true,
        ),
        // Formals match an infix call by position, whatever their names.
        (
            "function(e1, e2) declare(oak({ Returns(magrittr::Pipe(.(substitute(e1)), .(substitute(e2)))) }))",
            true,
        ),
        // The operands are swapped, forced, named or missing.
        (
            "function(lhs, rhs) declare(oak({ Returns(magrittr::Pipe(.(substitute(rhs)), .(substitute(lhs)))) }))",
            false,
        ),
        (
            "function(lhs, rhs) declare(oak({ Returns(magrittr::Pipe(.(lhs), .(substitute(rhs)))) }))",
            false,
        ),
        (
            "function(lhs, rhs) declare(oak({ Returns(magrittr::Pipe(.(substitute(lhs)), .(rhs))) }))",
            false,
        ),
        (
            "function(lhs, rhs) declare(oak({ Returns(magrittr::Pipe(lhs = .(substitute(lhs)), .(substitute(rhs)))) }))",
            false,
        ),
        (
            "function(lhs, rhs) declare(oak({ Returns(magrittr::Pipe(.(substitute(lhs)))) }))",
            false,
        ),
        // The formals aren't the two operands.
        (
            "function(lhs, rhs, more) declare(oak({ Returns(magrittr::Pipe(.(substitute(lhs)), .(substitute(rhs)))) }))",
            false,
        ),
        // Another operation, or more than one.
        (
            "function(lhs, rhs) declare(oak({ Returns(magrittr::Tee(.(substitute(lhs)), .(substitute(rhs)))) }))",
            false,
        ),
        (
            "function(lhs, rhs) declare(oak({ Returns(pkg::Pipe(.(substitute(lhs)), .(substitute(rhs)))) }))",
            false,
        ),
        (
            "function(lhs, rhs) declare(oak({ magrittr::Pipe(.(substitute(lhs)), .(substitute(rhs))) }))",
            false,
        ),
        (
            "function(lhs, rhs) declare(oak({ pkg::Effect; Returns(magrittr::Pipe(.(substitute(lhs)), .(substitute(rhs)))) }))",
            false,
        ),
    ]
    .into_iter()
    .filter_map(|(source, expected)| {
        let declaration = parse_clean(source);
        // Whatever the arguments, the scan doesn't interpret the operation.
        let answer = (declaration.is_magrittr_pipe(), declaration.is_semantic());
        (answer != (expected, false)).then_some(source)
    })
    .collect();
    assert_eq!(failures, Vec::<&str>::new());
}

#[test]
fn test_package_operation_names() {
    assert_eq!(
        messages("function(x) declare(oak({ rlang:::EvalTidy(.(x)) }))"),
        ["A package's operation is written with `::`, not `:::`."]
    );
    assert_eq!(
        messages(r#"function(x) declare(oak({ pkg::"\q" }))"#),
        ["A package's operation is written `pkg::Operation`, each name an identifier or a string that decodes."]
    );
    let declaration =
        parse_clean(r#"function(x) declare(oak({ pkg::"\x45val"(.(x)); "my pkg"::"my op" }))"#);
    assert_eq!(
        declaration.to_string(),
        r#"function(x) declare(oak({ pkg::Eval(.(x)); "my pkg"::"my op" }))"#
    );
    assert_round_trip(r#"function(x) declare(oak({ pkg::"\x45val"(.(x)); "my pkg"::"a\\b`c" }))"#);
}

// Printing

#[test]
fn test_print_canonical_forms() {
    let declaration = parse_clean(
        "function(file, local = FALSE, echo = verbose) {\n  declare(oak({\n    Source(.(file), envir = if (.(local)) .(parent.frame()) else .(globalenv()))\n  }))\n}",
    );
    assert_eq!(
        declaration.to_string(),
        "function(file, local = FALSE, echo = uninterpreted()) declare(oak({ Source(.(file), envir = if (.(local)) .(parent.frame()) else .(globalenv())) }))"
    );

    let declaration = parse_clean(
        "function(x, value, pos = -1, envir = as.environment(pos)) declare(oak({ Assign(.(x), .(value), envir = if (.(missing(envir))) { if (.(missing(pos))) .(parent.frame()) else .(envir) } else { .(envir) }) }))",
    );
    assert_eq!(
        declaration.to_string(),
        "function(x, value, pos = -1, envir = uninterpreted()) declare(oak({ Assign(.(x), .(value), envir = if (.(missing(envir))) (if (.(missing(pos))) .(parent.frame()) else .(envir)) else .(envir)) }))"
    );

    let declaration = parse_clean(
        "function(x, e, ...) declare(oak({ Eval(eager = FALSE, enclos = .(e), .(substitute(x))); Returns(Combine(use.names = .(e), ...)) }))",
    );
    assert_eq!(
        declaration.to_string(),
        "function(x, e, ...) declare(oak({ Eval(.(substitute(x)), enclos = .(e), eager = FALSE); Returns(Combine(..., use.names = .(e))) }))"
    );

    let declaration = parse_clean("function(x) declare(oak({ Returns(Combine()) }))");
    assert_eq!(
        declaration.to_string(),
        "function(x) declare(oak({ Returns(Combine) }))"
    );
}

#[test]
fn test_round_trip_every_construct() {
    let sources = [
        // Tags and types
        "function(package, n, f) declare(oak(package = PackageName, n = Integer, f = PackageName + Character))",
        "function(what, at, exit) declare(oak(what = BareName, at = Integer, exit = BareName + Character))",
        "function(a, b, c) declare(oak(a = Raw, b = Logical, c = Complex))",
        "function(`my arg`, `if`) declare(oak(`my arg` = PackageName, `if` = Integer))",
        "function(e) declare(oak(e = Never, { Returns(Environment) }))",
        // Evaluation in place, timing and environments
        "function(x, e = parent.frame()) declare(oak({ Eval(.(substitute(x)), envir = .(e)) }))",
        "function(x) declare(oak({ Eval(.(substitute(x)), envir = .(parent.frame()), eager = FALSE) }))",
        "function(x) declare(oak({ Eval(.(substitute(x)), envir = .(new.env(parent = globalenv()))) }))",
        "function(x) declare(oak({ Eval(.(substitute(x)), envir = .(new.env(parent = new.env(parent = parent.frame())))) }))",
        "function(x) declare(oak({ Eval(.(substitute(x)), envir = .(environment())) }))",
        "function(x, e, f) declare(oak({ Eval(.(substitute(x)), envir = if (.(missing(e))) .(parent.frame()) else .(e), enclos = if (.(missing(f))) .(globalenv()) else .(f), eager = FALSE) }))",
        "function(expr, envir = new.env()) declare(oak({ Returns(Eval(.(substitute(expr)), envir = if (.(missing(envir))) .(new.env(parent = parent.frame())) else .(envir))) }))",
        // Captures
        "function(x) declare(oak({ Returns(.(substitute(x))) }))",
        "function(x) declare(oak({ .(x); Returns(.(substitute(x))) }))",
        "function(x) declare(oak({ .(substitute(x)) }))",
        "function(expr, where = parent.frame(), splice = FALSE) declare(oak({ Returns(Bquote(.(substitute(expr)), where = .(where), splice = .(splice))) }))",
        "function(x, s) declare(oak({ Bquote(.(substitute(x)), splice = .(s)) }))",
        "function(expr, env) declare(oak({ Returns(Substitute(.(substitute(expr)), env = if (.(missing(env))) .(parent.frame()) else .(env))) }))",
        // Effects
        "function(pkg, only = FALSE) declare(oak(pkg = PackageName, { Attach(if (.(only)) .(pkg) else .(substitute(pkg))) }))",
        "function(file, local = FALSE) declare(oak({ Source(.(file), envir = if (.(local)) .(parent.frame()) else .(globalenv())) }))",
        "function(files = \"R\", envir) declare(oak({ Source(.(files), envir = .(envir), target = \"dir\") }))",
        "function(files, envir) declare(oak({ Source(.(files), envir = .(envir), target = \"file_or_dir\", recursive = TRUE) }))",
        "function(x, value, envir, inherits = FALSE) declare(oak({ Assign(.(x), .(value), envir = .(envir), inherits = .(inherits)); Returns(.(value)) }))",
        "function(x, value, e = parent.frame(1), a = parent.frame(1)) declare(oak({ Assign(.(x), .(substitute(value)), envir = .(a), value_envir = .(e)) }))",
        "function(lhs, rhs) declare(oak({ BindingOperator }))",
        "function(lhs, rhs) declare(oak({ BindingOperator(read = TRUE) }))",
        "function(expr, envir, enclos) declare(oak({ Returns(Eval(.(expr), envir = .(envir), enclos = if (.(missing(enclos))) .(parent.frame()) else .(enclos))) }))",
        "function(expr) declare(oak({ Eval(.(expr)) }))",
        "function(pkg, file) declare(oak({ Attach(.(substitute(pkg))); Source(.(file), envir = .(globalenv())) }))",
        // Lookups
        "function(x, what, f) declare(oak({ Get(.(x)); if (.(is.character(what))) GetFunction(.(what)); MatchFun(.(f)) }))",
        "function(FUN) declare(oak({ Returns(MatchFun(.(FUN))) }))",
        "function(what, envir = parent.frame()) declare(oak({ if (.(is.character(what))) GetFunction(.(what), envir = .(envir)) }))",
        "function(what) declare(oak({ if (.(is.character(what))) GetFunction(.(what), envir = .(globalenv())) }))",
        "function(what) declare(oak({ if (.(is.character(what))) GetFunction(.(what), envir = .(environment())) }))",
        "function(FUN) declare(oak({ if (.(is.character(FUN))) GetFunction(.(FUN), envir = .(asNamespace(\"base\"))) }))",
        "function(FUN) declare(oak({ if (.(is.character(FUN))) GetFunction(.(FUN), envir = .(asNamespace(\"my \\\"pkg\\\"\"))) }))",
        "function(generic, object) declare(oak({ ForwardCallerArguments }))",
        // Results
        "function(...) declare(oak({ Returns(Never) }))",
        "function(x) declare(oak({ Returns(.(x)) }))",
        "function(x, flag) declare(oak({ Returns(if (.(flag)) Character else Never) }))",
        "function(..., recursive = FALSE, use.names = TRUE) declare(oak({ Returns(Combine(..., recursive = .(recursive), use.names = .(use.names))) }))",
        "function(r, ...) declare(oak({ Returns(Combine(recursive = .(r))) }))",
        "function(...) declare(oak({ Returns(if (.(missing(...))) Never else Character) }))",
        "function(`my env`) declare(oak({ Returns(if (.(missing(`my env`))) Never else Character) }))",
        "function(a, b, x) declare(oak({ Attach(if (.(a)) (if (.(b)) .(x) else .(substitute(x))) else if (.(b)) .(x) else .(substitute(x))) }))",
        "function(x, value, pos = -1, envir) declare(oak({ Assign(.(x), .(value), envir = if (.(missing(envir))) .(parent.frame()) else if (.(missing(pos))) .(envir) else .(globalenv())) }))",
        // Package operations
        "function(data, expr) declare(oak({ rlang::EvalTidy(.(substitute(expr)), .(data)); dplyr::Mutate(.data = .(data), Character); pkg::Effect }))",
        // Defaults of every literal kind
        "function(a = NULL, b = NA, c = TRUE, d = -1L, e = NA_integer_, f = 1.5, g = -0.25, h = 1e-10, i = Inf, j = -Inf, k = NaN, l = NA_real_, m = \"a\\\"b\\\\c\\nd\\te\", n = NA_character_, o = 'single', p = getOption(\"x\")) declare(oak())",
    ];
    for source in sources {
        assert_round_trip(source);
    }
}

/// Every shipped declaration reads back from its printed form.
#[test]
fn test_round_trip_every_stub() {
    let mut count = 0;
    for package in packages() {
        let Some(source) = text(package) else {
            panic!("no stub for `{package}`");
        };
        let stub = parse_stub(&parse(source, RParserOptions::default()).tree());
        assert_eq!(stub.diagnostics(), &[]);
        for (_, declaration) in stub.declarations() {
            let text = declaration.to_string();
            let reparsed = parse_clean(&text);
            assert_eq!(&reparsed, &**declaration, "{text}");
            assert_eq!(reparsed.to_string(), text);
            count += 1;
        }
    }
    assert_eq!(count, 75);
}

/// The `sourceDir()` idiom is shipped too, outside the stubs.
#[test]
fn test_round_trip_source_dir_idiom() {
    let stub = parse_stub(&parse(SOURCE_DIR_STUB, RParserOptions::default()).tree());
    assert_eq!(stub.diagnostics(), &[]);
    let Some(declaration) = stub.declaration("sourceDir") else {
        panic!("no `sourceDir` declaration");
    };
    let text = declaration.to_string();
    let reparsed = parse_clean(&text);
    assert_eq!(&reparsed, &**declaration);
    assert_eq!(reparsed.to_string(), text);
    let Some(idiom) = source_dir_idiom("sourceDir") else {
        panic!("no `sourceDir` idiom");
    };
    assert_eq!(
        *idiom,
        Declaration::clone(declaration).with_signature_prefix()
    );
}

#[test]
fn test_round_trip_literal_defaults_at_their_limits() {
    let source = r#"function(a = 10e22, b = -10e22, c = 1e22, d = 123456789012345, e = 0.000000000000000000001, f = 1e-22, g = 999999999999999e7, h = 0.1, i = -0.25, j = 1.5e10, k = 0, l = -0, m = 3e9L, n = -1L, o = 2147483647L, p = -2147483647L, q = "say \"hi\"", r = "back\\slash", s = "\001", t = "été 文字 😀", u = "tab\tnew\nline") declare(oak())"#;
    let declaration = parse_clean(source);
    for formal in declaration.signature().formals() {
        assert!(matches!(formal.default(), Some(FormalDefault::Value(_))));
    }
    assert_round_trip(source);
    assert_eq!(
        declaration.to_string(),
        r#"function(a = 10e22, b = -10e22, c = 1e22, d = 123456789012345, e = 1e-21, f = 1e-22, g = 999999999999999e7, h = 0.1, i = -0.25, j = 15e9, k = 0, l = -0, m = 3e9, n = -1L, o = 2147483647L, p = -2147483647L, q = "say \"hi\"", r = "back\\slash", s = "\u{1}", t = "été 文字 😀", u = "tab\tnew\nline") declare(oak())"#
    );
}

#[test]
fn test_round_trip_backticked_formal_with_escapes() {
    let source =
        r"function(`a\x62`, `b\\c`) declare(oak(`a\x62` = PackageName, { Attach(.(`b\\c`)) }))";
    let declaration = parse_clean(source);
    assert_eq!(declaration.formal(formal(0)).name(), r"a\x62");
    assert_canonical(source);
}
