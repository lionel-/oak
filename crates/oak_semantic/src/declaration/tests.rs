use aether_parser::parse;
use aether_parser::RParserOptions;
use aether_syntax::RFunctionDefinition;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;

use super::*;
use crate::effects::DirWalk;
use crate::signature::FormalDefault;
use crate::value::Value;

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
    assert_eq!(parsed.diagnostics, Vec::new());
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

fn argument(index: usize, evaluation: Option<Evaluation>, ty: Option<TypeExpr>) -> ArgumentEntry {
    ArgumentEntry {
        formal: FormalRef(index),
        rule: evaluation.map(ArgumentRule::Evaluation),
        ty,
    }
}

fn eval_q(envir: Operand, timing: EvalTiming) -> Option<Evaluation> {
    Some(Evaluation::EvalQ {
        envir: Some(envir),
        enclos: None,
        timing,
    })
}

fn new_env(parent: EnvOperation) -> EnvOperation {
    EnvOperation::NewEnv {
        parent: Box::new(parent),
    }
}

/// Read `source`, write the declaration back, and read that text again.
fn assert_round_trip(source: &str) {
    let parsed = parse_clean(source);
    let text = parsed.to_string();
    let reparsed = parse_clean(&text);
    assert_eq!(reparsed, parsed);
    assert_eq!(reparsed.to_string(), text);
}

// Locating the declaration

#[test]
fn test_braced_directive_is_found() {
    let declaration = parse_clean("function(x) { declare(oak(x = Quote)) }");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::Quote),
        None
    )]);
    assert_eq!(declaration.effects(), &[]);
}

#[test]
fn test_unbraced_directive_is_found() {
    let declaration = parse_clean("function(x) declare(oak(x = Quote))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::Quote),
        None
    )]);
}

#[test]
fn test_tilde_declare_is_found() {
    let declaration = parse_clean("function(x) ~declare(oak(x = Quote))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::Quote),
        None
    )]);
}

/// R before 4.4 has no `declare()`, so a declaration may be written as the
/// formula `~declare(...)`. It is read wherever `declare(...)` is, with the
/// same result.
#[test]
fn test_tilde_declare_is_found_where_declare_is() {
    for (plain, tilde) in [
        (
            "function(x) { declare(oak(x = Quote)) }",
            "function(x) { ~declare(oak(x = Quote)) }",
        ),
        (
            "function(x) {\n  # comment\n  declare(oak(x = Quote))\n  x\n}",
            "function(x) {\n  # comment\n  ~declare(oak(x = Quote))\n  x\n}",
        ),
        (
            "function(x) declare(other(x), oak(x = Quote))",
            "function(x) ~declare(other(x), oak(x = Quote))",
        ),
        (
            "function(data, expr, ...) declare(oak(expr = EvalQ(.(data), enclos = .(parent.frame()))))",
            "function(data, expr, ...) ~declare(oak(expr = EvalQ(.(data), enclos = .(parent.frame()))))",
        ),
    ] {
        assert_eq!(parse_clean(tilde), parse_clean(plain));
    }
}

#[test]
fn test_tilde_declare_not_first_returns_none() {
    assert_eq!(
        parse_declaration(&function("function(x) { x; ~declare(oak(x = Quote)) }")),
        None
    );
}

#[test]
fn test_tilde_declare_reports_the_diagnostics_of_declare() {
    let plain = messages("function(x) declare(oak(x = Quote, Mutate(.(x))))");
    let tilde = messages("function(x) ~declare(oak(x = Quote, Mutate(.(x))))");
    assert_eq!(tilde.len(), 1);
    assert_eq!(tilde, plain);
}

#[test]
fn test_comment_before_declare_is_still_found() {
    let declaration = parse_clean("function(x) {\n  # comment\n  declare(oak(x = Quote))\n}");
    assert_eq!(declaration.arguments().len(), 1);
}

#[test]
fn test_no_directive_returns_none() {
    assert_eq!(parse_declaration(&function("function(x) { x + 1 }")), None);
}

#[test]
fn test_declare_not_first_returns_none() {
    assert_eq!(
        parse_declaration(&function("function(x) { x; declare(oak(x = Quote)) }")),
        None
    );
}

#[test]
fn test_declare_without_oak_returns_none() {
    assert_eq!(
        parse_declaration(&function("function(x) declare(other(x))")),
        None
    );
}

#[test]
fn test_other_declare_entries_are_ignored() {
    let declaration = parse_clean("function(x) declare(other(x), oak(x = Quote))");
    assert_eq!(declaration.arguments().len(), 1);
}

#[test]
fn test_second_oak_is_a_diagnostic() {
    let source = "function(x) declare(oak(x = Quote), oak(Combine))";
    let parsed = parse_source(source);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "oak(Combine)"),
        message: String::from("A `declare()` call holds at most one `oak()` entry."),
    }]);
    assert_eq!(parsed.declaration.effects(), &[]);
}

#[test]
fn test_declaration_compares_equal_across_moves() {
    let before = parse_clean("function(x, e = parent.frame()) declare(oak(x = EvalQ(.(e))))");
    let after = parse_clean(
        "\n\n  function(x,\n e = parent.frame() # frame\n) {\n  # declared\n  declare(oak(x = EvalQ( .(e) )))\n  x\n}",
    );
    assert_eq!(before, after);
}

// Signature and defaults

#[test]
fn test_signature_is_the_literal_signature() {
    let declaration = parse_clean(
        "function(x, flag = FALSE, opt = getOption(\"foo\"), ...) declare(oak(Combine))",
    );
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
        "function(a = parent.frame(), b = new.env(), c = globalenv(), d = parent.frame(1), e = parent.frame(2), f = new.env(parent = globalenv()), g = new.env(hash = TRUE), h = environment(), i = parent.frame(n = 1L)) declare(oak(Combine))",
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

/// The default of the formal at `index`.
fn default_of(declaration: &Declaration, index: usize) -> Option<&FormalDefault> {
    declaration.formal(formal(index)).default()
}

// Named entries

#[test]
fn test_multiple_entries() {
    let declaration = parse_clean(
        "function(x, y) declare(oak(x = Quote, y = EvalQ(.(parent.frame()), eager = FALSE)))",
    );
    assert_eq!(declaration.arguments(), &[
        argument(0, Some(Evaluation::Quote), None),
        argument(
            1,
            eval_q(environment(EnvOperation::ParentFrame), EvalTiming::Lazy),
            None
        ),
    ]);
}

#[test]
fn test_bare_quote_and_call_quote_are_equivalent() {
    assert_eq!(
        parse_clean("function(x) declare(oak(x = Quote))"),
        parse_clean("function(x) declare(oak(x = Quote()))")
    );
}

#[test]
fn test_quote_with_argument_is_invalid() {
    assert_eq!(messages("function(x) declare(oak(x = Quote(x)))"), vec![
        String::from("The arguments don't match `Quote()`.")
    ]);
}

#[test]
fn test_eval_q_operands_may_be_omitted() {
    let declaration = parse_clean("function(x) declare(oak(x = EvalQ))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::EvalQ {
            envir: None,
            enclos: None,
            timing: EvalTiming::Eager,
        }),
        None
    )]);
    assert_eq!(
        declaration,
        parse_clean("function(x) declare(oak(x = EvalQ()))")
    );

    let declaration = parse_clean("function(x) declare(oak(x = EvalQ(eager = FALSE)))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::EvalQ {
            envir: None,
            enclos: None,
            timing: EvalTiming::Lazy,
        }),
        None
    )]);
}

#[test]
fn test_eval_q_enclos() {
    let declaration = parse_clean(
        "function(data, expr) declare(oak(expr = EvalQ(.(data), enclos = .(parent.frame()))))",
    );
    assert_eq!(declaration.arguments(), &[argument(
        1,
        Some(Evaluation::EvalQ {
            envir: Some(force(0)),
            enclos: Some(environment(EnvOperation::ParentFrame)),
            timing: EvalTiming::Eager,
        }),
        None
    )]);

    // Word arguments go through R's matcher, so a partial name is accepted.
    assert_eq!(
        parse_clean(
            "function(data, expr) declare(oak(expr = EvalQ(enc = .(parent.frame()), .(data))))"
        ),
        declaration
    );

    let declaration = parse_clean(
        "function(expr, enclos) declare(oak(expr = EvalQ(enclos = .(enclos), eager = FALSE)))",
    );
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::EvalQ {
            envir: None,
            enclos: Some(force(1)),
            timing: EvalTiming::Lazy,
        }),
        None
    )]);
}

#[test]
fn test_eval_q_duplicate_operand_is_invalid() {
    assert_eq!(
        messages(
            "function(x, e) declare(oak(x = EvalQ(enclos = .(e), enclos = .(parent.frame()))))"
        ),
        vec![String::from(
            "The arguments don't match `EvalQ(envir, enclos, eager)`."
        )]
    );
    assert_eq!(
        messages("function(x, e) declare(oak(x = EvalQ(.(e), parent = .(e))))"),
        vec![String::from(
            "The arguments don't match `EvalQ(envir, enclos, eager)`."
        )]
    );
}

#[test]
fn test_eval_q_parent_frame() {
    let declaration = parse_clean("function(x) declare(oak(x = EvalQ(.(parent.frame()))))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        eval_q(environment(EnvOperation::ParentFrame), EvalTiming::Eager),
        None
    )]);
}

#[test]
fn test_eval_q_reads_formal() {
    let declaration =
        parse_clean("function(x, envir = parent.frame()) declare(oak(x = EvalQ(.(envir))))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        eval_q(force(1), EvalTiming::Eager),
        None
    )]);
    assert_eq!(
        default_of(&declaration, 1),
        Some(&FormalDefault::Environment(EnvOperation::ParentFrame))
    );
}

#[test]
fn test_evalq_stub() {
    let declaration = parse_clean(
        "function(expr, envir = parent.frame(), enclos) declare(oak(expr = EvalQ(.(envir), enclos = if (.(missing(enclos))) .(parent.frame()) else .(enclos))))",
    );
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::EvalQ {
            envir: Some(force(1)),
            enclos: Some(if_missing(
                2,
                environment(EnvOperation::ParentFrame),
                force(2)
            )),
            timing: EvalTiming::Eager,
        }),
        None
    )]);
    assert_eq!(
        default_of(&declaration, 1),
        Some(&FormalDefault::Environment(EnvOperation::ParentFrame))
    );
    assert_eq!(default_of(&declaration, 2), None);
}

#[test]
fn test_local_stub() {
    let declaration = parse_clean(
        "function(expr, envir = new.env()) declare(oak(expr = EvalQ(if (.(missing(envir))) .(new.env(parent = parent.frame())) else .(envir))))",
    );
    assert_eq!(declaration.arguments(), &[argument(
        0,
        eval_q(
            if_missing(1, environment(new_env(EnvOperation::ParentFrame)), force(1)),
            EvalTiming::Eager
        ),
        None
    )]);
    assert_eq!(
        default_of(&declaration, 1),
        Some(&FormalDefault::Environment(new_env(
            EnvOperation::Environment
        )))
    );
}

#[test]
fn test_eval_q_new_env_with_parent() {
    let declaration =
        parse_clean("function(x) declare(oak(x = EvalQ(.(new.env(parent = globalenv())))))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        eval_q(
            environment(new_env(EnvOperation::GlobalEnv)),
            EvalTiming::Eager
        ),
        None
    )]);
}

#[test]
fn test_eval_q_reading_formal_is_not_a_contradiction() {
    parse_clean("function(expr, envir = parent.frame()) declare(oak(expr = EvalQ(.(envir))))");
}

#[test]
fn test_eval_q_invalid_envir_operand() {
    let source = "function(x) declare(oak(x = EvalQ(\"foo\")))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.arguments(), &[]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "\"foo\""),
        message: String::from("Expected a `.()` hole, or an `if` whose condition is a hole."),
    }]);
}

#[test]
fn test_invalid_entry_leaves_other_entries() {
    let parsed = parse_source("function(x, y) declare(oak(x = EvalQ(bar), y = Quote))");
    assert_eq!(parsed.declaration.arguments(), &[argument(
        1,
        Some(Evaluation::Quote),
        None
    )]);
    assert_eq!(parsed.diagnostics.len(), 1);
}

#[test]
fn test_eval_q_invalid_eager_value() {
    assert_eq!(
        messages("function(x) declare(oak(x = EvalQ(.(x), eager = 1)))"),
        vec![String::from("`eager` must be `TRUE` or `FALSE`.")]
    );
}

#[test]
fn test_unknown_formal_is_a_diagnostic() {
    let source = "function(x) declare(oak(z = Quote))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.arguments(), &[]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "z = Quote"),
        message: String::from("`z` is not a formal of this function."),
    }]);
}

#[test]
fn test_formal_named_attach_is_a_named_entry() {
    let declaration = parse_clean("function(Attach) declare(oak(Attach = Quote))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::Quote),
        None
    )]);
    assert_eq!(declaration.effects(), &[]);
}

#[test]
fn test_duplicate_entry_keeps_first() {
    let source = "function(x) declare(oak(x = Quote, x = Bquote))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.arguments(), &[argument(
        0,
        Some(Evaluation::Quote),
        None
    )]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "x = Bquote"),
        message: String::from("`x` has more than one entry."),
    }]);
}

#[test]
fn test_dots_entry() {
    let declaration = parse_clean("function(...) declare(oak(... = Quote))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::Quote),
        None
    )]);
}

#[test]
fn test_evaluation_and_type() {
    let declaration = parse_clean(
        "function(x, n, e, f) declare(oak(x = Quote + Character, n = Integer, e = EvalQ(.(f)) + Double, f = Never))",
    );
    assert_eq!(declaration.arguments(), &[
        argument(
            0,
            Some(Evaluation::Quote),
            Some(TypeExpr::Atomic(AtomicKind::Character))
        ),
        argument(1, None, Some(TypeExpr::Atomic(AtomicKind::Integer))),
        argument(
            2,
            eval_q(force(3), EvalTiming::Eager),
            Some(TypeExpr::Atomic(AtomicKind::Double))
        ),
        argument(3, None, Some(TypeExpr::Never)),
    ]);
}

#[test]
fn lookup_words_round_trip_without_changing_evaluation() {
    let source = "function(x, y, z, f) declare(oak(x = Get, y = GetFunction, z = MatchFun, f = MatchFun + Character))";
    let declaration = parse_clean(source);
    assert!(!declaration.is_semantic());
    assert!(declaration
        .arguments()
        .iter()
        .all(|entry| entry.evaluation().is_none()));
    assert_eq!(
        declaration
            .arguments()
            .iter()
            .map(ArgumentEntry::lookup)
            .collect::<Vec<_>>(),
        [
            Some(Lookup::Get),
            Some(Lookup::GetFunction),
            Some(Lookup::MatchFun),
            Some(Lookup::MatchFun),
        ]
    );
    assert_eq!(
        declaration.arguments()[3].ty(),
        Some(&TypeExpr::Atomic(AtomicKind::Character))
    );
    assert_eq!(declaration.to_string(), source);
    assert_round_trip(source);
}

#[test]
fn lookup_words_take_no_parentheses_or_operands() {
    for word in ["Get", "GetFunction", "MatchFun"] {
        for operand in ["", ".(x)"] {
            let source = format!("function(x) declare(oak(x = {word}({operand})))");
            assert_eq!(messages(&source), [format!(
                "Write `{word}` without parentheses."
            )]);
        }
    }
}

#[test]
fn lookup_words_need_a_single_formal() {
    let source = "function(...) declare(oak(... = MatchFun))";
    let parsed = parse_source(source);
    assert!(parsed.declaration.arguments().is_empty());
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "... = MatchFun"),
        message: String::from("A lookup word needs a single formal, not `...`."),
    }]);
}

#[test]
fn lookup_words_are_rejected_with_handlers_in_either_order() {
    for (entries, entry) in [
        ("f = MatchFun, x = Quote", "f = MatchFun"),
        ("Attach(.(x)), f = Get", "f = Get"),
        ("f = GetFunction, Combine", "f = GetFunction"),
        (
            "Returns(Environment(.(globalenv()))), f = MatchFun",
            "f = MatchFun",
        ),
        ("f = Get, Returns(.(substitute(x)))", "f = Get"),
    ] {
        let source = format!("function(x, f) declare(oak({entries}))");
        let parsed = parse_source(&source);
        assert!(parsed.declaration.is_semantic());
        assert!(parsed
            .declaration
            .arguments()
            .iter()
            .all(|entry| entry.lookup().is_none()));
        assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
            range: range_of(&source, entry),
            message: String::from("A lookup word can't be used in a declaration with handlers."),
        }]);
    }
    parse_clean("function(f) declare(oak(f = MatchFun, Returns(Never)))");
}

#[test]
fn misplaced_lookup_words_are_known_words() {
    assert_eq!(messages("function() declare(oak(MatchFun))"), [
        "`MatchFun` can't be used here. An unnamed entry takes `Attach()`, `Source()`, `Assign()`, `BindingOperator`, `Eval()`, `PackageName()`, `Combine` or `Returns()`.",
    ]);
    for word in ["Get", "GetFunction", "MatchFun"] {
        for entry in [format!("x = Quote + {word}"), format!("Returns({word})")] {
            assert_eq!(messages(&format!("function(x) declare(oak({entry}))")), [
                format!("`{word}` can't be used here. A type is `Never`, `Environment` or an atomic type name such as `Character`."),
            ]);
        }
    }
}

#[test]
fn test_every_atomic_word() {
    let declaration = parse_clean(
        "function(a, b, c, d, e, f) declare(oak(a = Raw, b = Logical, c = Integer, d = Double, e = Complex, f = Character))",
    );
    let types: Vec<Option<TypeExpr>> = declaration
        .arguments()
        .iter()
        .map(|entry| entry.ty().cloned())
        .collect();
    let expected: Vec<Option<TypeExpr>> = AtomicKind::ALL
        .iter()
        .map(|kind| Some(TypeExpr::Atomic(*kind)))
        .collect();
    assert_eq!(types, expected);
}

#[test]
fn test_type_then_evaluation_is_invalid() {
    assert_eq!(messages("function(x) declare(oak(x = Character + Quote))"), vec![
        String::from(
            "`Character` can't be used here. A named entry takes `Quote`, `EvalQ()`, `Bquote`, `Substitute`, `Get`, `GetFunction`, `MatchFun`, a type word, or one of these words followed by `+` and a type word."
        )
    ]);
}

#[test]
fn test_three_terms_are_invalid() {
    assert_eq!(
        messages("function(x) declare(oak(x = Quote + Character + Integer))"),
        vec![String::from(
            "A named entry takes `Quote`, `EvalQ()`, `Bquote`, `Substitute`, `Get`, `GetFunction`, `MatchFun`, a type word, or one of these words followed by `+` and a type word."
        )]
    );
}

#[test]
fn test_qualified_type_is_invalid() {
    assert_eq!(
        messages("function(x) declare(oak(x = Quote + vctrs::Vctr))"),
        vec![String::from(
            "A type is `Never`, `Environment` or an atomic type name such as `Character`."
        )]
    );
}

#[test]
fn test_unknown_type_word_is_a_diagnostic() {
    assert_eq!(messages("function(x) declare(oak(x = Quote + List))"), vec![String::from(
        "Unknown word `List`. A word outside Oak's core vocabulary is written with its package, as in `pkg::List`."
    )]);
}

#[test]
fn test_one_argument_handler() {
    assert_eq!(
        messages("function(x, y) declare(oak(x = Bquote, y = Substitute))"),
        vec![String::from(
            "A declaration holds at most one `Bquote` or `Substitute` entry."
        )]
    );
}

// Unnamed entries

#[test]
fn test_attach_substitute_operand() {
    let declaration = parse_clean("function(pkg) declare(oak(Attach(.(substitute(pkg)))))");
    assert_eq!(declaration.effects(), &[EffectEntry::Attach {
        package: substitute(0),
    }]);
}

#[test]
fn test_attach_named_operand() {
    assert_eq!(
        parse_clean("function(pkg) declare(oak(Attach(package = .(pkg))))"),
        parse_clean("function(pkg) declare(oak(Attach(.(pkg))))")
    );
}

#[test]
fn test_attach_if_else_shape() {
    let declaration = parse_clean(
        "function(character.only, pkg) declare(oak(Attach(if (.(character.only)) .(pkg) else .(substitute(pkg)))))",
    );
    assert_eq!(declaration.effects(), &[EffectEntry::Attach {
        package: if_operand(0, force(1), substitute(1)),
    }]);
}

#[test]
fn test_source_envir_if_else_shape() {
    let declaration = parse_clean(
        "function(file, local) declare(oak(Source(.(file), envir = if (.(local)) .(parent.frame()) else .(globalenv()))))",
    );
    assert_eq!(declaration.effects(), &[EffectEntry::Source {
        path: force(0),
        envir: if_operand(
            1,
            environment(EnvOperation::ParentFrame),
            environment(EnvOperation::GlobalEnv)
        ),
        target: SourceTarget::File,
    }]);
}

#[test]
fn test_source_targets() {
    let declaration = parse_clean(
        "function(path) declare(oak(Source(.(path), envir = .(globalenv()), target = \"dir\")))",
    );
    assert_eq!(declaration.effects(), &[EffectEntry::Source {
        path: force(0),
        envir: environment(EnvOperation::GlobalEnv),
        target: SourceTarget::Dir(DirWalk::Shallow),
    }]);

    let declaration = parse_clean(
        "function(path) declare(oak(Source(.(path), envir = .(globalenv()), target = \"file_or_dir\", recursive = TRUE)))",
    );
    assert_eq!(declaration.effects(), &[EffectEntry::Source {
        path: force(0),
        envir: environment(EnvOperation::GlobalEnv),
        target: SourceTarget::FileOrDir(DirWalk::Recursive),
    }]);
}

#[test]
fn test_source_invalid_options() {
    assert_eq!(
        messages(
            "function(path) declare(oak(Source(.(path), envir = .(globalenv()), target = \"files\")))"
        ),
        vec![String::from(
            "`target` must be \"file\", \"dir\" or \"file_or_dir\"."
        )]
    );
    assert_eq!(
        messages(
            "function(path) declare(oak(Source(.(path), envir = .(globalenv()), recursive = TRUE)))"
        ),
        vec![String::from(
            "`recursive` applies only to a `target` of \"dir\" or \"file_or_dir\"."
        )]
    );
}

#[test]
fn test_source_missing_envir_is_invalid() {
    let source = "function(file) declare(oak(Source(.(file))))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.effects(), &[]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "Source(.(file))"),
        message: String::from("`Source` needs an argument for `envir`."),
    }]);
}

#[test]
fn test_unknown_word_argument_is_invalid() {
    assert_eq!(
        messages(
            "function(file) declare(oak(Source(.(file), envir = .(globalenv()), echo = TRUE)))"
        ),
        vec![String::from(
            "The arguments don't match `Source(path, envir, target, recursive)`."
        )]
    );
}

#[test]
fn test_environment_returns() {
    let source = "function(fun = NULL) declare(oak(Returns(if (.(missing(fun))) Environment(.(parent.frame())))))";
    assert_eq!(parse_clean(source).effects(), &[EffectEntry::Returns(
        Operand::If {
            condition: Condition::Missing(formal(0)),
            then: Box::new(Operand::Type(TypeExpr::Environment(Some(Box::new(
                environment(EnvOperation::ParentFrame)
            ))))),
            otherwise: None,
        }
    )]);
    let bare = parse_clean("function(...) declare(oak(Returns(Environment)))");
    assert!(!bare.is_semantic());
    for source in [
        source,
        "function() declare(oak(Returns(Environment(.(globalenv())))))",
        "function(n = 1) declare(oak(Returns(if (.(missing(n))) Environment(.(parent.frame(2))) else Environment)))",
        "function(parent = parent.frame()) declare(oak(Returns(Environment(.(new.env(parent = parent))))))",
    ] {
        assert_round_trip(source);
        let declaration = parse_clean(source);
        assert!(declaration.is_semantic());
        assert!(!declaration.has_value());
    }
    assert_round_trip("function(e) declare(oak(e = Environment, Returns(Environment)))");
    assert_round_trip("function(file, local = FALSE) declare(oak(Source(.(file), envir = if (.(is.environment(local))) .(local) else if (.(local)) .(parent.frame()) else .(globalenv()))))");
}

#[test]
fn test_environment_operand_is_only_a_return_type() {
    for entry in [
        "x = Environment(.(x))",
        "x = Quote + Environment(.(x))",
        "pkg::Word(Environment(.(x)))",
    ] {
        assert_eq!(messages(&format!("function(x) declare(oak({entry}))")), [
            "An environment operand is only allowed in `Returns(Environment(...))`."
        ]);
    }
    assert_eq!(
        messages("function(x) declare(oak(pkg::Word(if (.(x)) Environment)))"),
        ["An `if` operand needs an `else` branch."]
    );
    assert_eq!(
        messages("function() declare(oak(Returns(Environment(.(new.env(parent = e))))))"),
        ["`e` is not a formal of this function."]
    );
    let declaration =
        parse_clean("function(e, x = new.env(parent = e)) declare(oak(Returns(Environment)))");
    assert_eq!(
        declaration.signature().formals()[1].default(),
        Some(&FormalDefault::Uninterpreted)
    );
    for result in [
        "if (.(is.environment(x))) Environment",
        "Environment(.(new.env(parent = x)))",
    ] {
        assert_eq!(
            messages(&format!(
                "function(x) declare(oak(x = Quote, Returns({result})))"
            )),
            ["`.(x)` forces `x`, which its entry captures."]
        );
    }
}

#[test]
fn test_returns() {
    let declaration = parse_clean("function(...) declare(oak(Returns(Never)))");
    assert_eq!(declaration.effects(), &[EffectEntry::Returns(
        Operand::Type(TypeExpr::Never)
    )]);

    let declaration = parse_clean("function(x) declare(oak(Returns(.(x))))");
    assert_eq!(declaration.effects(), &[EffectEntry::Returns(force(0))]);

    let declaration =
        parse_clean("function(x, flag) declare(oak(Returns(if (.(flag)) Character else Never)))");
    assert_eq!(declaration.effects(), &[EffectEntry::Returns(if_operand(
        1,
        Operand::Type(TypeExpr::Atomic(AtomicKind::Character)),
        Operand::Type(TypeExpr::Never)
    ))]);
}

#[test]
fn test_type_word_outside_type_position_is_invalid() {
    assert_eq!(
        messages("function(x, flag) declare(oak(Attach(if (.(flag)) Character else .(x))))"),
        vec![String::from(
            "Expected a `.()` hole, or an `if` whose condition is a hole."
        )]
    );
}

#[test]
fn test_bare_and_called_words_are_equivalent() {
    assert_eq!(
        parse_clean("function(...) declare(oak(Combine))"),
        parse_clean("function(...) declare(oak(Combine()))")
    );
    assert_eq!(
        parse_clean("function(...) declare(oak(Returns(Never)))"),
        parse_clean("function(...) declare(oak(Returns(Never())))")
    );
}

#[test]
fn test_duplicate_single_entries() {
    let source = "function(a, b) declare(oak(Attach(.(a)), Attach(.(b))))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.effects(), &[EffectEntry::Attach {
        package: force(0),
    }]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "Attach(.(b))"),
        message: String::from("A declaration holds at most one `Attach()` entry."),
    }]);

    assert_eq!(
        messages("function(x) declare(oak(Returns(Never), Returns(.(x))))"),
        vec![String::from(
            "A declaration holds at most one `Combine` or `Returns()` entry."
        )]
    );
    assert_eq!(
        messages(
            "function(x, v, e) declare(oak(Assign(.(x), .(v), envir = .(e)), BindingOperator))"
        ),
        vec![String::from(
            "A declaration holds at most one `Assign()` or `BindingOperator` entry."
        )]
    );
}

#[test]
fn combine_and_returns_conflict_in_either_order() {
    for (first, second) in [
        ("Combine(...)", "Returns(Never)"),
        ("Returns(Never)", "Combine(...)"),
    ] {
        let source = format!("function(...) declare(oak({first}, {second}))");
        let parsed = parse_source(&source);
        assert_eq!(
            parsed.declaration,
            parse_clean(&format!("function(...) declare(oak({first}))"))
        );
        assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
            range: range_of(&source, second),
            message: String::from(
                "A declaration holds at most one `Combine` or `Returns()` entry."
            ),
        }]);
    }
}

#[test]
fn test_package_names_may_repeat() {
    let declaration =
        parse_clean("function(a, b) declare(oak(PackageName(.(a)), PackageName(.(b))))");
    assert_eq!(declaration.effects().len(), 2);
}

// Holes

#[test]
fn test_second_generation_only_in_a_returned_environment() {
    for entry in [
        "Source(.(x), envir = .(parent.frame(2)))",
        "x = EvalQ(.(parent.frame(2)))",
        "Returns(.(parent.frame(2)))",
        "pkg::Word(.(parent.frame(n = 2L)))",
    ] {
        assert_eq!(messages(&format!("function(x) declare(oak({entry}))")), [
            "`.(parent.frame(2))` is only allowed inside `Returns(Environment(...))`."
        ]);
    }
}

#[test]
fn test_second_generation_spellings() {
    let canonical =
        parse_clean("function() declare(oak(Returns(Environment(.(parent.frame(2))))))");
    for depth in ["2L", "2.0", "n = 2", "n = 2L"] {
        let source =
            format!("function() declare(oak(Returns(Environment(.(parent.frame({depth}))))))");
        assert_eq!(parse_clean(&source), canonical);
        assert_round_trip(&source);
    }
}

#[test]
fn test_invalid_environment_return_and_predicate() {
    assert_eq!(
        messages("function() declare(oak(Returns(Environment())))"),
        ["`Environment` needs an argument for `envir`."]
    );
    assert_eq!(messages("function(x) declare(oak(Returns(.(is.environment(x)))))"), ["A `.()` hole holds a formal, `substitute()` of a formal, or one of `parent.frame()`, `globalenv()`, `environment()` and `new.env()`."]);
    for argument in ["", "...", "x, x"] {
        assert_eq!(messages(&format!("function(x, ...) declare(oak(Returns(if (.(is.environment({argument}))) Environment)))")), ["An `if` condition takes a formal in a hole, as in `.(x)`, `.(missing(x))` or `.(is.environment(x))`."]);
    }
}

#[test]
fn test_unsupported_parent_frame_depth_is_invalid() {
    let source = "function(file) declare(oak(Source(.(file), envir = .(parent.frame(3)))))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.effects(), &[]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, ".(parent.frame(3))"),
        message: String::from(
            "A `.()` hole holds a formal, `substitute()` of a formal, or one of `parent.frame()`, `globalenv()`, `environment()` and `new.env()`."
        ),
    }]);
}

#[test]
fn test_attach_without_hole_wrapper_is_invalid() {
    let parsed = parse_source("function(pkg) declare(oak(Attach(substitute(pkg))))");
    assert_eq!(parsed.declaration.effects(), &[]);
    assert_eq!(
        parsed
            .diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect::<Vec<_>>(),
        vec![String::from(
            "Expected a `.()` hole, or an `if` whose condition is a hole."
        )]
    );
}

#[test]
fn test_attach_unknown_formal_in_hole() {
    let source = "function(pkg) declare(oak(Attach(.(unknown))))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.effects(), &[]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, ".(unknown)"),
        message: String::from("`unknown` is not a formal of this function."),
    }]);
}

#[test]
fn test_malformed_holes() {
    let expected_one = vec![String::from(
        "A `.()` hole takes exactly one unnamed argument.",
    )];
    assert_eq!(
        messages("function(pkg) declare(oak(Attach(.())))"),
        expected_one
    );
    assert_eq!(
        messages("function(pkg) declare(oak(Attach(.(pkg, pkg))))"),
        expected_one
    );
    assert_eq!(
        messages("function(pkg) declare(oak(Attach(.(x = pkg))))"),
        expected_one
    );
    assert_eq!(messages("function(pkg) declare(oak(Attach(.(pkg + 1))))"), vec![
        String::from(
            "A `.()` hole holds a formal, `substitute()` of a formal, or one of `parent.frame()`, `globalenv()`, `environment()` and `new.env()`."
        )
    ]);
    assert_eq!(
        messages("function(pkg) declare(oak(Attach(.(substitute(\"pkg\")))))"),
        vec![String::from(
            "`substitute()` in a hole takes a formal, as in `.(substitute(x))`."
        )]
    );
    assert_eq!(
        messages("function(pkg) declare(oak(Attach(.(new.env(parent = baseenv())))))"),
        vec![String::from(
            "A `.()` hole holds a formal, `substitute()` of a formal, or one of `parent.frame()`, `globalenv()`, `environment()` and `new.env()`."
        )]
    );
}

#[test]
fn test_if_without_else_is_invalid_outside_returns() {
    let source =
        "function(character.only, pkg) declare(oak(Attach(if (.(character.only)) .(pkg))))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.effects(), &[]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "if (.(character.only)) .(pkg)"),
        message: String::from("An `if` operand needs an `else` branch."),
    }]);
}

#[test]
fn test_if_condition_needs_a_hole() {
    let expected = vec![String::from(
        "An `if` condition takes a formal in a hole, as in `.(x)`, `.(missing(x))` or `.(is.environment(x))`.",
    )];
    assert_eq!(
        messages("function(a, b) declare(oak(Attach(if (a) .(a) else .(b))))"),
        expected
    );
    assert_eq!(
        messages("function(a, b) declare(oak(Attach(if (.(substitute(a))) .(a) else .(b))))"),
        expected
    );
}

#[test]
fn test_nested_if_operand() {
    let declaration = parse_clean(
        "function(a, b, x) declare(oak(Attach(if (.(a)) (if (.(b)) .(x) else .(substitute(x))) else .(substitute(x)))))",
    );
    assert_eq!(declaration.effects(), &[EffectEntry::Attach {
        package: if_operand(0, if_operand(1, force(2), substitute(2)), substitute(2)),
    }]);
}

// `missing()` conditions

#[test]
fn test_missing_condition() {
    let declaration = parse_clean(
        "function(file, envir = getOption(\"e\")) declare(oak(Source(.(file), envir = if (.(missing(envir))) .(globalenv()) else .(envir))))",
    );
    assert_eq!(declaration.effects(), &[EffectEntry::Source {
        path: force(0),
        envir: if_missing(1, environment(EnvOperation::GlobalEnv), force(1)),
        target: SourceTarget::File,
    }]);
}

#[test]
fn test_missing_condition_reads_formals_without_default() {
    let declaration = parse_clean(
        "function(expr, env) declare(oak(expr = Substitute(env = if (.((missing(env)))) .(parent.frame()) else .(env))))",
    );
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::Substitute {
            env: Some(if_missing(
                1,
                environment(EnvOperation::ParentFrame),
                force(1)
            )),
        }),
        None
    )]);
}

#[test]
fn test_nested_missing_conditions() {
    let declaration = parse_clean(
        "function(x, value, pos = -1, envir = as.environment(pos)) declare(oak(Assign(.(x), .(value), envir = if (.(missing(envir))) { if (.(missing(pos))) .(parent.frame()) else .(envir) } else { .(envir) })))",
    );
    assert_eq!(declaration.effects(), &[EffectEntry::Assign {
        name: force(0),
        value: force(1),
        envir: if_missing(
            3,
            if_missing(2, environment(EnvOperation::ParentFrame), force(3)),
            force(3)
        ),
        value_envir: None,
        inherits: None,
    }]);

    // Braces and parentheses around a branch read the same.
    assert_eq!(
        parse_clean(
            "function(x, value, pos = -1, envir = as.environment(pos)) declare(oak(Assign(.(x), .(value), envir = if (.(missing(envir))) (if (.(missing(pos))) .(parent.frame()) else .(envir)) else .(envir))))",
        ),
        declaration
    );
}

#[test]
fn test_missing_condition_mixes_with_value_condition() {
    let declaration = parse_clean(
        "function(file, local = FALSE, envir) declare(oak(Source(.(file), envir = if (.(local)) (if (.(missing(envir))) .(parent.frame()) else .(envir)) else .(globalenv()))))",
    );
    assert_eq!(declaration.effects(), &[EffectEntry::Source {
        path: force(0),
        envir: if_operand(
            1,
            if_missing(2, environment(EnvOperation::ParentFrame), force(2)),
            environment(EnvOperation::GlobalEnv)
        ),
        target: SourceTarget::File,
    }]);
}

#[test]
fn test_missing_of_dots() {
    let declaration = parse_clean(
        "function(...) declare(oak(Returns(if (.(missing(...))) Never else Character)))",
    );
    assert_eq!(declaration.effects(), &[EffectEntry::Returns(if_missing(
        0,
        Operand::Type(TypeExpr::Never),
        Operand::Type(TypeExpr::Atomic(AtomicKind::Character))
    ))]);

    assert_eq!(
        messages("function(x) declare(oak(Returns(if (.(missing(...))) Never else Character)))"),
        vec![String::from("`...` is not a formal of this function.")]
    );
}

#[test]
fn test_missing_does_not_force_its_formal() {
    parse_clean(
        "function(expr, env) declare(oak(expr = Quote, Returns(if (.(missing(expr))) Never else .(substitute(expr)))))",
    );
}

#[test]
fn test_malformed_missing_conditions() {
    let expected = vec![String::from(
        "`missing()` in a hole takes one formal, as in `.(missing(envir))`.",
    )];
    for source in [
        "function(e) declare(oak(Attach(if (.(missing())) .(e) else .(e))))",
        "function(e, f) declare(oak(Attach(if (.(missing(e, f))) .(e) else .(e))))",
        "function(e) declare(oak(Attach(if (.(missing(x = e))) .(e) else .(e))))",
        "function(e) declare(oak(Attach(if (.(missing(\"e\"))) .(e) else .(e))))",
        "function(e) declare(oak(Attach(if (.(missing(e + 1))) .(e) else .(e))))",
    ] {
        assert_eq!(messages(source), expected);
    }

    let source = "function(e) declare(oak(Attach(if (.(missing(z))) .(e) else .(e))))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.effects(), &[]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, ".(missing(z))"),
        message: String::from("`z` is not a formal of this function."),
    }]);
}

#[test]
fn test_missing_outside_a_condition_is_invalid() {
    let source = "function(e) declare(oak(Attach(.(missing(e)))))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.effects(), &[]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, ".(missing(e))"),
        message: String::from(
            "`.(missing())` is only an `if` condition, as in `if (.(missing(envir))) .(parent.frame()) else .(envir)`."
        ),
    }]);
}

#[test]
fn test_missing_without_hole_is_invalid() {
    assert_eq!(
        messages("function(e) declare(oak(Attach(if (missing(e)) .(e) else .(e))))"),
        vec![String::from(
            "An `if` condition takes a formal in a hole, as in `.(x)`, `.(missing(x))` or `.(is.environment(x))`."
        )]
    );
}

#[test]
fn test_braced_operand_with_several_expressions_is_invalid() {
    assert_eq!(
        messages("function(e) declare(oak(Attach(if (.(e)) { .(e); .(e) } else .(e))))"),
        vec![String::from(
            "A braced operand holds exactly one expression."
        )]
    );
    assert_eq!(messages("function(e) declare(oak(Attach({})))"), vec![
        String::from("A braced operand holds exactly one expression.")
    ]);
}

// Dots

#[test]
fn test_dots_in_a_hole_is_invalid() {
    let source = "function(...) declare(oak(Returns(.(...))))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.effects(), &[]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, ".(...)"),
        message: String::from(
            "A `.()` hole holds the value of one formal, and the dots are not one value. Write a bare `...` where a word takes the dots, as in `Combine(...)`."
        ),
    }]);
}

#[test]
fn test_backticked_dots_in_a_hole_is_invalid() {
    let expected = vec![String::from(
        "A `.()` hole holds the value of one formal, and the dots are not one value. Write a bare `...` where a word takes the dots, as in `Combine(...)`.",
    )];
    assert_eq!(
        messages("function(...) declare(oak(Returns(.(`...`))))"),
        expected
    );
    assert_eq!(
        messages("function(...) declare(oak(Returns(.(substitute(`...`)))))"),
        expected
    );
    // `missing(...)` is valid R, so the backticked spelling reads the same.
    assert_eq!(
        parse_clean(
            "function(...) declare(oak(Returns(if (.(missing(`...`))) Never else Character)))"
        ),
        parse_clean(
            "function(...) declare(oak(Returns(if (.(missing(...))) Never else Character)))"
        )
    );
}

#[test]
fn test_dot_dot_n_formal_round_trips() {
    let source = "function(`..1`, x) declare(oak(x = Quote, Returns(if (.(missing(`..1`))) .(`..1`) else .(substitute(`..1`)))))";
    let declaration = parse_clean(source);
    assert_eq!(declaration.effects(), &[EffectEntry::Returns(if_missing(
        0,
        force(0),
        substitute(0)
    ))]);
    assert_eq!(declaration.to_string(), source);
    assert_round_trip(source);
}

#[test]
fn test_parenthesized_missing_argument_is_invalid() {
    assert_eq!(
        messages("function(x) declare(oak(Returns(if (.(missing((x)))) Never else Character)))"),
        vec![String::from(
            "`missing()` in a hole takes one formal, as in `.(missing(envir))`."
        )]
    );
    // Parentheses around the call itself are read through, as for
    // `substitute()`.
    parse_clean("function(x) declare(oak(Returns(if (.((missing(x)))) Never else Character)))");
}

#[test]
fn test_contradiction_between_captured_dots_and_combine() {
    let source = "function(...) declare(oak(... = Quote, Combine(...)))";
    let parsed = parse_source(source);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, "Combine(...)"),
        message: String::from("`Combine(...)` forces `...`, which its entry captures."),
    }]);
    assert_eq!(
        messages("function(...) declare(oak(Combine(...), ... = EvalQ))"),
        vec![String::from(
            "`Combine(...)` forces `...`, which its entry captures."
        )]
    );
    parse_clean("function(...) declare(oak(... = Character, Combine(...)))");
}

#[test]
fn test_bare_dots_outside_combine_is_invalid() {
    assert_eq!(
        messages("function(...) declare(oak(Attach(...)))"),
        vec![String::from(
            "The dots are not one value. Only a word that takes the dots, such as `Combine(...)`, accepts a bare `...`."
        )]
    );
}

#[test]
fn test_contradiction_between_quote_and_forcing_hole() {
    let source = "function(x) declare(oak(x = Quote, Attach(.(x))))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.arguments().len(), 1);
    assert_eq!(parsed.declaration.effects().len(), 1);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, ".(x)"),
        message: String::from("`.(x)` forces `x`, which its entry captures."),
    }]);
}

#[test]
fn test_contradiction_in_either_order() {
    assert_eq!(
        messages("function(x) declare(oak(Attach(.(x)), x = Quote))"),
        vec![String::from("`.(x)` forces `x`, which its entry captures.")]
    );
}

#[test]
fn test_substitute_of_quoted_formal_is_not_a_contradiction() {
    parse_clean("function(expr) declare(oak(expr = Quote, Returns(.(substitute(expr)))))");
}

// Words

#[test]
fn test_unknown_bare_words_are_diagnostics() {
    assert_eq!(messages("function(x) declare(oak(Mutate(.(x))))"), vec![String::from(
        "Unknown word `Mutate`. A word outside Oak's core vocabulary is written with its package, as in `pkg::Mutate`."
    )]);
    assert_eq!(messages("function(x) declare(oak(x = Nse))"), vec![String::from(
        "Unknown word `Nse`. A word outside Oak's core vocabulary is written with its package, as in `pkg::Nse`."
    )]);
    assert_eq!(messages("function(x) declare(oak(x = x))"), vec![String::from(
        "Unknown word `x`. A word outside Oak's core vocabulary is written with its package, as in `pkg::x`."
    )]);
}

#[test]
fn test_word_in_wrong_position_is_a_diagnostic() {
    assert_eq!(messages("function(x) declare(oak(x = Attach(.(x))))"), vec![
        String::from(
            "`Attach` can't be used here. A named entry takes `Quote`, `EvalQ()`, `Bquote`, `Substitute`, `Get`, `GetFunction`, `MatchFun`, a type word, or one of these words followed by `+` and a type word."
        )
    ]);
    assert_eq!(messages("function(x) declare(oak(Quote))"), vec![String::from(
        "`Quote` can't be used here. An unnamed entry takes `Attach()`, `Source()`, `Assign()`, `BindingOperator`, `Eval()`, `PackageName()`, `Combine` or `Returns()`."
    )]);
}

#[test]
fn test_unnamed_entry_that_is_not_a_word() {
    assert_eq!(messages("function(x) declare(oak(.(x)))"), vec![String::from(
        "An unnamed entry takes `Attach()`, `Source()`, `Assign()`, `BindingOperator`, `Eval()`, `PackageName()`, `Combine` or `Returns()`."
    )]);
}

#[test]
fn test_qualified_words() {
    let declaration = parse_clean(
        "function(data, expr) declare(oak(expr = rlang::EvalTidy(.(data)), dplyr::Mutate(.data = .(data), Character)))",
    );
    assert_eq!(declaration.arguments(), &[argument(
        1,
        Some(Evaluation::Qualified(QualifiedWord {
            package: String::from("rlang"),
            name: String::from("EvalTidy"),
            arguments: vec![WordArgument {
                name: None,
                value: force(0),
            }],
        })),
        None
    )]);
    assert_eq!(declaration.effects(), &[EffectEntry::Qualified(
        QualifiedWord {
            package: String::from("dplyr"),
            name: String::from("Mutate"),
            arguments: vec![
                WordArgument {
                    name: Some(String::from(".data")),
                    value: force(0),
                },
                WordArgument {
                    name: None,
                    value: Operand::Type(TypeExpr::Atomic(AtomicKind::Character)),
                },
            ],
        }
    )]);
}

#[test]
fn test_bare_qualified_word() {
    let declaration = parse_clean("function(x) declare(oak(x = rlang::Enquo, pkg::Effect()))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::Qualified(QualifiedWord {
            package: String::from("rlang"),
            name: String::from("Enquo"),
            arguments: Vec::new(),
        })),
        None
    )]);
    assert_eq!(declaration.effects(), &[EffectEntry::Qualified(
        QualifiedWord {
            package: String::from("pkg"),
            name: String::from("Effect"),
            arguments: Vec::new(),
        }
    )]);
}

#[test]
fn test_triple_colon_is_a_diagnostic() {
    assert_eq!(
        messages("function(x) declare(oak(x = rlang:::EvalTidy))"),
        vec![String::from(
            "A package's word is written with `::`, not `:::`."
        )]
    );
}

#[test]
fn test_empty_entry_is_a_diagnostic() {
    assert_eq!(messages("function(x) declare(oak(x = ))"), vec![
        String::from("An entry needs a value.")
    ]);
}

// Today's handler table, one declaration per operator

#[test]
fn test_inventory_evaluate_quoted_argument() {
    let evalq = parse_clean(
        "function(expr, envir = parent.frame(), enclos = if (is.list(envir) || is.pairlist(envir)) parent.frame() else baseenv()) declare(oak(expr = EvalQ(.(envir))))",
    );
    assert_eq!(evalq.arguments(), &[argument(
        0,
        eval_q(force(1), EvalTiming::Eager),
        None
    )]);

    let on_exit = parse_clean(
        "function(expr = NULL, add = FALSE, after = TRUE) declare(oak(expr = EvalQ(.(parent.frame()), eager = FALSE)))",
    );
    assert_eq!(on_exit.arguments(), &[argument(
        0,
        eval_q(environment(EnvOperation::ParentFrame), EvalTiming::Lazy),
        None
    )]);

    let with = parse_clean("function(data, expr, ...) declare(oak(expr = EvalQ(.(data))))");
    assert_eq!(with.arguments(), &[argument(
        1,
        eval_q(force(0), EvalTiming::Eager),
        None
    )]);

    let reactive = parse_clean(
        "function(x, env = parent.frame(), quoted = FALSE, ..., label = NULL) declare(oak(x = EvalQ(.(new.env(parent = parent.frame())), eager = FALSE)))",
    );
    assert_eq!(reactive.arguments(), &[argument(
        0,
        eval_q(
            environment(new_env(EnvOperation::ParentFrame)),
            EvalTiming::Lazy
        ),
        None
    )]);
}

#[test]
fn test_inventory_quote() {
    let quote =
        parse_clean("function(expr) declare(oak(expr = Quote, Returns(.(substitute(expr)))))");
    assert_eq!(quote.arguments(), &[argument(
        0,
        Some(Evaluation::Quote),
        None
    )]);
    assert_eq!(quote.effects(), &[EffectEntry::Returns(substitute(0))]);
}

#[test]
fn test_inventory_eval() {
    let eval = parse_clean(
        "function(expr, envir = parent.frame(), enclos = if (is.list(envir) || is.pairlist(envir)) parent.frame() else baseenv()) declare(oak(Eval(.(expr), envir = .(envir), enclos = if (.(missing(enclos))) .(parent.frame()) else .(enclos))))",
    );
    assert_eq!(eval.effects(), &[EffectEntry::Eval {
        expr: force(0),
        envir: Some(force(1)),
        enclos: Some(if_missing(
            2,
            environment(EnvOperation::ParentFrame),
            force(2)
        )),
    }]);
}

#[test]
fn test_eval_operands() {
    let eval = parse_clean("function(expr) declare(oak(Eval(.(expr))))");
    assert_eq!(eval.effects(), &[EffectEntry::Eval {
        expr: force(0),
        envir: None,
        enclos: None,
    }]);

    assert_eq!(
        messages("function(e) declare(oak(Eval(envir = .(e))))"),
        vec![String::from("`Eval` needs an argument for `expr`.")]
    );
}

#[test]
fn test_inventory_source() {
    let source = parse_clean(
        "function(file, local = FALSE, echo = verbose, print.eval = echo, exprs, spaced = use_srcref, verbose = getOption(\"verbose\"), prompt.echo = getOption(\"prompt\"), max.deparse.length = 150, width.cutoff = 60L, deparseCtrl = \"showAttributes\", chdir = FALSE, catch.aborts = FALSE, encoding = getOption(\"encoding\"), continue.echo = getOption(\"continue\"), skip.echo = 0, keep.source = getOption(\"keep.source\")) {
  declare(oak(Source(.(file), envir = if (.(local)) .(parent.frame()) else .(globalenv()))))
}",
    );
    assert_eq!(source.effects(), &[EffectEntry::Source {
        path: force(0),
        envir: if_operand(
            1,
            environment(EnvOperation::ParentFrame),
            environment(EnvOperation::GlobalEnv)
        ),
        target: SourceTarget::File,
    }]);

    let tar_source = parse_clean(
        "function(files = \"R\", envir = targets::tar_option_get(\"envir\"), change_directory = FALSE) declare(oak(Source(.(files), envir = .(envir), target = \"file_or_dir\", recursive = TRUE)))",
    );
    assert_eq!(tar_source.effects(), &[EffectEntry::Source {
        path: force(0),
        envir: force(1),
        target: SourceTarget::FileOrDir(DirWalk::Recursive),
    }]);
    assert_eq!(
        tar_source.signature().formals()[0].default(),
        Some(&FormalDefault::Value(Value::Character(vec![Some(
            String::from("R")
        )])))
    );
}

#[test]
fn test_inventory_assign() {
    let assign = parse_clean(
        "function(x, value, pos = -1, envir = as.environment(pos), inherits = FALSE, immediate = TRUE) declare(oak(Assign(.(x), .(value), envir = .(envir), inherits = .(inherits))))",
    );
    assert_eq!(assign.effects(), &[EffectEntry::Assign {
        name: force(0),
        value: force(1),
        envir: force(3),
        value_envir: None,
        inherits: Some(force(4)),
    }]);

    let delayed_assign = parse_clean(
        "function(x, value, eval.env = parent.frame(1), assign.env = parent.frame(1)) declare(oak(Assign(.(x), .(substitute(value)), envir = .(assign.env), value_envir = .(eval.env))))",
    );
    assert_eq!(delayed_assign.effects(), &[EffectEntry::Assign {
        name: force(0),
        value: substitute(1),
        envir: force(3),
        value_envir: Some(force(2)),
        inherits: None,
    }]);
}

#[test]
fn test_inventory_binding_operator() {
    let compound = parse_clean("function(lhs, rhs) declare(oak(BindingOperator(read = TRUE)))");
    assert_eq!(compound.effects(), &[EffectEntry::BindingOperator {
        access: TargetAccess::ReadWrite,
    }]);
    let plain = parse_clean("function(lhs, rhs) declare(oak(BindingOperator))");
    assert_eq!(plain.effects(), &[EffectEntry::BindingOperator {
        access: TargetAccess::Write,
    }]);
}

#[test]
fn test_inventory_attach_and_package_name() {
    let library = parse_clean(
        "function(package, help, pos = 2, lib.loc = NULL, character.only = FALSE, logical.return = FALSE, warn.conflicts, quietly = FALSE, verbose = getOption(\"verbose\"), mask.ok, exclude, include.only, attach.required = missing(include.only)) {
  declare(oak(
    Attach(if (.(character.only)) .(package) else .(substitute(package))),
    PackageName(if (.(character.only)) .(package) else .(substitute(package)))
  ))
}",
    );
    let package = if_operand(4, force(0), substitute(0));
    assert_eq!(library.effects(), &[
        EffectEntry::Attach {
            package: package.clone(),
        },
        EffectEntry::PackageName { package },
    ]);

    let require_namespace =
        parse_clean("function(package, ..., quietly = TRUE) declare(oak(PackageName(.(package))))");
    assert_eq!(require_namespace.effects(), &[EffectEntry::PackageName {
        package: force(0),
    }]);
}

#[test]
fn test_inventory_never_returns() {
    let stop =
        parse_clean("function(..., call. = TRUE, domain = NULL) declare(oak(Returns(Never)))");
    assert_eq!(stop.effects(), &[EffectEntry::Returns(Operand::Type(
        TypeExpr::Never
    ))]);
}

#[test]
fn test_inventory_bquote_substitute_combine() {
    let bquote = parse_clean(
        "function(expr, where = parent.frame(), splice = FALSE) declare(oak(expr = Bquote(where = .(where), splice = .(splice))))",
    );
    assert_eq!(bquote.arguments(), &[argument(
        0,
        Some(Evaluation::Bquote {
            where_env: Some(force(1)),
            splice: Some(force(2)),
        }),
        None
    )]);

    let substitute = parse_clean(
        "function(expr, env) declare(oak(expr = Substitute(env = if (.(missing(env))) .(parent.frame()) else .(env))))",
    );
    assert_eq!(substitute.arguments(), &[argument(
        0,
        Some(Evaluation::Substitute {
            env: Some(if_missing(
                1,
                environment(EnvOperation::ParentFrame),
                force(1)
            )),
        }),
        None
    )]);

    let c = parse_clean(
        "function(..., recursive = FALSE, use.names = TRUE) declare(oak(Combine(..., recursive = .(recursive), use.names = .(use.names))))",
    );
    assert_eq!(c.effects(), &[EffectEntry::Combine {
        dots: Some(formal(0)),
        recursive: Some(force(1)),
        use_names: Some(force(2)),
    }]);
}

#[test]
fn test_bquote_and_substitute_operands_may_be_omitted() {
    let declaration = parse_clean("function(x) declare(oak(x = Bquote))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::Bquote {
            where_env: None,
            splice: None,
        }),
        None
    )]);
    assert_eq!(
        declaration,
        parse_clean("function(x) declare(oak(x = Bquote()))")
    );

    let declaration = parse_clean("function(x, s) declare(oak(x = Bquote(spl = .(s))))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::Bquote {
            where_env: None,
            splice: Some(force(1)),
        }),
        None
    )]);

    let declaration = parse_clean("function(x, e) declare(oak(x = Substitute(.(e))))");
    assert_eq!(declaration.arguments(), &[argument(
        0,
        Some(Evaluation::Substitute {
            env: Some(force(1)),
        }),
        None
    )]);
    assert_eq!(
        parse_clean("function(x) declare(oak(x = Substitute))"),
        parse_clean("function(x) declare(oak(x = Substitute()))")
    );
}

#[test]
fn test_bquote_and_substitute_invalid_operands() {
    assert_eq!(
        messages("function(x, w) declare(oak(x = Bquote(where = .(w), env = .(w))))"),
        vec![String::from(
            "The arguments don't match `Bquote(where, splice)`."
        )]
    );
    assert_eq!(
        messages("function(x, w) declare(oak(x = Bquote(where = .(w), where = .(w))))"),
        vec![String::from(
            "The arguments don't match `Bquote(where, splice)`."
        )]
    );
    assert_eq!(
        messages("function(x) declare(oak(x = Bquote(splice = TRUE)))"),
        vec![String::from(
            "Expected a `.()` hole, or an `if` whose condition is a hole."
        )]
    );
    assert_eq!(
        messages("function(x, e) declare(oak(x = Substitute(env = .(e), .(e))))"),
        vec![String::from("The arguments don't match `Substitute(env)`.")]
    );
    assert_eq!(
        messages("function(x, w) declare(oak(x = Bquote(where = .(z))))"),
        vec![String::from("`z` is not a formal of this function.")]
    );
}

#[test]
fn test_bquote_operand_forcing_its_captured_formal_is_a_contradiction() {
    assert_eq!(
        messages("function(x) declare(oak(x = Bquote(where = .(x))))"),
        vec![String::from("`.(x)` forces `x`, which its entry captures.")]
    );
}

#[test]
fn test_combine_operands() {
    let declaration = parse_clean("function(...) declare(oak(Combine(...)))");
    assert_eq!(declaration.effects(), &[EffectEntry::Combine {
        dots: Some(formal(0)),
        recursive: None,
        use_names: None,
    }]);

    // The options follow the dots, so only their exact names match, as in
    // `c()`.
    let declaration = parse_clean("function(r, ...) declare(oak(Combine(recursive = .(r), ...)))");
    assert_eq!(declaration.effects(), &[EffectEntry::Combine {
        dots: Some(formal(1)),
        recursive: Some(force(0)),
        use_names: None,
    }]);

    let declaration = parse_clean("function(x) declare(oak(Combine))");
    assert_eq!(declaration.effects(), &[EffectEntry::Combine {
        dots: None,
        recursive: None,
        use_names: None,
    }]);
}

#[test]
fn test_combine_invalid_dots() {
    let source = "function(...) declare(oak(Combine(.(...))))";
    let parsed = parse_source(source);
    assert_eq!(parsed.declaration.effects(), &[]);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, ".(...)"),
        message: String::from(
            "A `.()` hole holds the value of one formal, and the dots are not one value. Write a bare `...` where a word takes the dots, as in `Combine(...)`."
        ),
    }]);

    let source = "function(x, ...) declare(oak(Combine(.(x))))";
    let parsed = parse_source(source);
    assert_eq!(parsed.diagnostics, vec![DeclarationDiagnostic {
        range: range_of(source, ".(x)"),
        message: String::from(
            "`Combine` takes the function's dots as a bare `...`, as in `Combine(...)`."
        ),
    }]);

    assert_eq!(
        messages("function(...) declare(oak(Combine(..., ...)))"),
        vec![String::from("`Combine` takes `...` once.")]
    );
    assert_eq!(
        messages("function(...) declare(oak(Combine(x = ...)))"),
        vec![String::from(
            "`Combine` takes the function's dots as a bare `...`, as in `Combine(...)`."
        )]
    );
    assert_eq!(messages("function(x) declare(oak(Combine(...)))"), vec![
        String::from("`...` is not a formal of this function.")
    ]);
    // A partial name doesn't reach an option after the dots, so the argument
    // goes to the dots.
    assert_eq!(
        messages("function(r, ...) declare(oak(Combine(..., rec = .(r))))"),
        vec![String::from(
            "`Combine` takes the function's dots as a bare `...`, as in `Combine(...)`."
        )]
    );
    // The dots don't excuse an option supplied twice.
    assert_eq!(
        messages(
            "function(..., x, y) declare(oak(Combine(..., recursive = .(x), recursive = .(y))))"
        ),
        vec![String::from(
            "The arguments don't match `Combine(..., recursive, use.names)`."
        )]
    );
}

// Printing

#[test]
fn test_print_source_stub() {
    let declaration = parse_clean(
        "function(file, local = FALSE, echo = verbose) {\n  declare(oak(Source(.(file), envir = if (.(local)) .(parent.frame()) else .(globalenv()))))\n}",
    );
    assert_eq!(
        declaration.to_string(),
        "function(file, local = FALSE, echo = uninterpreted()) declare(oak(Source(.(file), envir = if (.(local)) .(parent.frame()) else .(globalenv()))))"
    );
}

#[test]
fn test_print_omitted_operands_and_missing_conditions() {
    let declaration = parse_clean(
        "function(x, value, pos = -1, envir = as.environment(pos)) declare(oak(Assign(.(x), .(value), envir = if (.(missing(envir))) { if (.(missing(pos))) .(parent.frame()) else .(envir) } else { .(envir) })))",
    );
    assert_eq!(
        declaration.to_string(),
        "function(x, value, pos = -1, envir = uninterpreted()) declare(oak(Assign(.(x), .(value), envir = if (.(missing(envir))) (if (.(missing(pos))) .(parent.frame()) else .(envir)) else .(envir))))"
    );

    let declaration = parse_clean(
        "function(x, e, ...) declare(oak(x = EvalQ(eager = FALSE, enclos = .(e)), Combine(use.names = .(e), ...)))",
    );
    assert_eq!(
        declaration.to_string(),
        "function(x, e, ...) declare(oak(x = EvalQ(enclos = .(e), eager = FALSE), Combine(..., use.names = .(e))))"
    );

    let declaration = parse_clean("function(x) declare(oak(x = EvalQ(), Combine()))");
    assert_eq!(
        declaration.to_string(),
        "function(x) declare(oak(x = EvalQ, Combine))"
    );
}

#[test]
fn test_round_trip_every_construct() {
    let sources = [
        // Evaluation words, timing and types
        "function(x) declare(oak(x = Quote))",
        "function(x, e = parent.frame()) declare(oak(x = EvalQ(.(e))))",
        "function(x) declare(oak(x = EvalQ(.(parent.frame()), eager = FALSE)))",
        "function(x) declare(oak(x = EvalQ(.(new.env(parent = globalenv())))))",
        "function(x) declare(oak(x = EvalQ(.(new.env(parent = new.env(parent = parent.frame()))))))",
        "function(x) declare(oak(x = EvalQ(.(environment()))))",
        "function(x) declare(oak(x = Bquote))",
        "function(x) declare(oak(x = Substitute))",
        "function(x, n, e, f) declare(oak(x = Quote + Character, n = Integer, e = EvalQ(.(f)) + Double, f = Never))",
        "function(a, b, c) declare(oak(a = Raw, b = Logical, c = Complex))",
        "function(...) declare(oak(... = Quote))",
        "function(`my arg`, `if`) declare(oak(`my arg` = Quote, `if` = Integer))",
        // Effect words
        "function(pkg, only = FALSE) declare(oak(Attach(if (.(only)) .(pkg) else .(substitute(pkg))), PackageName(.(pkg))))",
        "function(file, local = FALSE) declare(oak(Source(.(file), envir = if (.(local)) .(parent.frame()) else .(globalenv()))))",
        "function(files = \"R\", envir) declare(oak(Source(.(files), envir = .(envir), target = \"dir\")))",
        "function(files, envir) declare(oak(Source(.(files), envir = .(envir), target = \"file_or_dir\", recursive = TRUE)))",
        "function(x, value, envir, inherits = FALSE) declare(oak(Assign(.(x), .(value), envir = .(envir), inherits = .(inherits))))",
        "function(x, value, e = parent.frame(1), a = parent.frame(1)) declare(oak(Assign(.(x), .(substitute(value)), envir = .(a), value_envir = .(e))))",
        "function(lhs, rhs) declare(oak(BindingOperator))",
        "function(lhs, rhs) declare(oak(BindingOperator(read = TRUE)))",
        "function(expr, envir = parent.frame()) declare(oak(Eval(.(expr), envir = .(envir))))",
        "function(...) declare(oak(Combine))",
        "function(...) declare(oak(Returns(Never)))",
        "function(x) declare(oak(Returns(.(x))))",
        "function(x, flag) declare(oak(Returns(if (.(flag)) Character else Never)))",
        "function(a, b, x) declare(oak(Attach(if (.(a)) (if (.(b)) .(x) else .(substitute(x))) else if (.(b)) .(x) else .(substitute(x)))))",
        // Omitted and supplied operands, `missing()` conditions and dots
        "function(x) declare(oak(x = EvalQ))",
        "function(x) declare(oak(x = EvalQ(eager = FALSE)))",
        "function(x, e) declare(oak(x = EvalQ(enclos = .(e), eager = FALSE)))",
        "function(x, e = parent.frame(), enclos) declare(oak(x = EvalQ(.(e), enclos = if (.(missing(enclos))) .(parent.frame()) else .(enclos))))",
        "function(expr, envir = new.env()) declare(oak(expr = EvalQ(if (.(missing(envir))) .(new.env(parent = parent.frame())) else .(envir))))",
        "function(expr, where = parent.frame(), splice = FALSE) declare(oak(expr = Bquote(where = .(where), splice = .(splice))))",
        "function(x, e, f) declare(oak(x = EvalQ(if (.(missing(e))) .(parent.frame()) else .(e), enclos = if (.(missing(f))) .(globalenv()) else .(f), eager = FALSE)))",
        "function(x, s) declare(oak(x = Bquote(splice = .(s))))",
        "function(expr, env) declare(oak(expr = Substitute(env = if (.(missing(env))) .(parent.frame()) else .(env))))",
        "function(..., recursive = FALSE, use.names = TRUE) declare(oak(Combine(..., recursive = .(recursive), use.names = .(use.names))))",
        "function(r, ...) declare(oak(Combine(recursive = .(r))))",
        "function(...) declare(oak(Combine(...)))",
        "function(expr) declare(oak(Eval(.(expr))))",
        "function(expr, envir, enclos) declare(oak(Eval(.(expr), envir = .(envir), enclos = if (.(missing(enclos))) .(parent.frame()) else .(enclos))))",
        "function(x, value, pos = -1, envir = as.environment(pos)) declare(oak(Assign(.(x), .(value), envir = if (.(missing(envir))) { if (.(missing(pos))) .(parent.frame()) else .(envir) } else { .(envir) })))",
        "function(x, value, pos = -1, envir) declare(oak(Assign(.(x), .(value), envir = if (.(missing(envir))) .(parent.frame()) else if (.(missing(pos))) .(envir) else .(globalenv()))))",
        "function(...) declare(oak(Returns(if (.(missing(...))) Never else Character)))",
        "function(`my env`) declare(oak(Returns(if (.(missing(`my env`))) Never else Character)))",
        // Package words
        "function(data, expr) declare(oak(expr = rlang::EvalTidy(.(data)), dplyr::Mutate(.data = .(data), Character), pkg::Effect))",
        // Defaults of every literal kind
        "function(a = NULL, b = NA, c = TRUE, d = -1L, e = NA_integer_, f = 1.5, g = -0.25, h = 1e-10, i = Inf, j = -Inf, k = NaN, l = NA_real_, m = \"a\\\"b\\\\c\\nd\\te\", n = NA_character_, o = 'single', p = getOption(\"x\")) declare(oak(Combine))",
    ];
    for source in sources {
        assert_round_trip(source);
    }
}

#[test]
fn test_round_trip_literal_defaults_at_their_limits() {
    let source = r#"function(a = 10e22, b = -10e22, c = 1e22, d = 123456789012345, e = 0.000000000000000000001, f = 1e-22, g = 999999999999999e7, h = 0.1, i = -0.25, j = 1.5e10, k = 0, l = -0, m = 3e9L, n = -1L, o = 2147483647L, p = -2147483647L, q = "say \"hi\"", r = "back\\slash", s = "\001", t = "été 文字 😀", u = "tab\tnew\nline") declare(oak(Combine))"#;
    let declaration = parse_clean(source);
    for formal in declaration.signature().formals() {
        assert!(matches!(formal.default(), Some(FormalDefault::Value(_))));
    }
    assert_round_trip(source);
    assert_eq!(
        declaration.to_string(),
        r#"function(a = 10e22, b = -10e22, c = 1e22, d = 123456789012345, e = 1e-21, f = 1e-22, g = 999999999999999e7, h = 0.1, i = -0.25, j = 15e9, k = 0, l = -0, m = 3e9, n = -1L, o = 2147483647L, p = -2147483647L, q = "say \"hi\"", r = "back\\slash", s = "\u{1}", t = "été 文字 😀", u = "tab\tnew\nline") declare(oak(Combine))"#
    );
}

#[test]
fn test_string_written_package_words_are_decoded() {
    let declaration =
        parse_clean(r#"function(x) declare(oak(pkg::"\x57ord"(.(x)), "my pkg"::"my word"))"#);
    assert_eq!(declaration.effects(), &[
        EffectEntry::Qualified(QualifiedWord {
            package: String::from("pkg"),
            name: String::from("Word"),
            arguments: vec![WordArgument {
                name: None,
                value: force(0),
            }],
        }),
        EffectEntry::Qualified(QualifiedWord {
            package: String::from("my pkg"),
            name: String::from("my word"),
            arguments: Vec::new(),
        }),
    ]);
    assert_eq!(
        declaration.to_string(),
        r#"function(x) declare(oak(pkg::Word(.(x)), "my pkg"::"my word"))"#
    );
    assert_round_trip(r#"function(x) declare(oak(pkg::"\x57ord"(.(x)), "my pkg"::"a\\b`c"))"#);
}

#[test]
fn test_undecodable_package_word_is_a_diagnostic() {
    assert_eq!(
        messages(r#"function(x) declare(oak(pkg::"\q"))"#),
        vec![String::from(
        "A package's word is written `pkg::Word`, each name an identifier or a string that decodes."
    )]
    );
}

#[test]
fn test_round_trip_backticked_formal_with_escapes() {
    let source = r"function(`a\x62`, `b\\c`) declare(oak(`a\x62` = Quote, Attach(.(`b\\c`))))";
    let declaration = parse_clean(source);
    assert_eq!(declaration.formal(formal(0)).name(), r"a\x62");
    assert_eq!(declaration.to_string(), source);
    assert_round_trip(source);
}
