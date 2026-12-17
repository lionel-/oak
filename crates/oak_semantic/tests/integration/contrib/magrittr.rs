use aether_parser::parse;
use aether_parser::RParserOptions;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use oak_semantic::build_index;
use oak_semantic::semantic_index::AmbiguityReason;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::SemanticDiagnostic;
use oak_semantic::semantic_index::SymbolFlags;
use oak_semantic::semantic_index::UseId;

use crate::common::index_with_attached;
use crate::common::index_with_base;
use crate::common::only_assign_def;
use crate::common::shadow_sites;
use crate::resolvers::TestImportsResolver;

#[test]
fn test_magrittr_compound_assignment_binds_lhs() {
    // `%<>%` expands to `x <- x %>% f()`, so it reads and rebinds `x`.
    let index = index_with_attached("x %<>% f()", &["magrittr"]);
    let file = ScopeId::from(0);

    assert!(matches!(
        only_assign_def(&index),
        Some(DefinitionKind::Assign { .. })
    ));

    assert_eq!(index.uses(file).len(), 2);
    let symbols = index.symbols(file);
    assert_eq!(
        symbols
            .symbol(index.uses(file)[UseId::from(0)].symbol())
            .name(),
        "x"
    );
    assert_eq!(
        symbols
            .symbol(index.uses(file)[UseId::from(1)].symbol())
            .name(),
        "f"
    );
}

#[test]
fn test_magrittr_compound_assignment_shadowed_in_nested_body() {
    // Only the inner function uses `%<>%`, which the file binds, so the
    // operator binds nothing there. The file binds enough other names that
    // `f`'s seed keeps only the names it uses rather than copying the file's.
    let bindings: String = (0..20).map(|i| format!("d{i} <- {i}\n")).collect();
    let index = index_with_attached(
        &format!(
            "{bindings}`%<>%` <- function(lhs, rhs) NULL\nf <- function() function() x %<>% g()\n"
        ),
        &["magrittr"],
    );
    let inner = ScopeId::from(3);
    assert_eq!(
        index.symbols(inner).get("x").unwrap().flags(),
        SymbolFlags::IS_USED
    );
    assert_eq!(index.diagnostics(), []);

    let index = index_with_attached("f <- function() function() x %<>% g()\n", &["magrittr"]);
    let inner = ScopeId::from(2);
    assert_eq!(
        index.symbols(inner).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND.union(SymbolFlags::IS_USED)
    );
}

#[test]
fn test_magrittr_compound_assignment_target_read_resolves_to_prior_binding() {
    // `%<>%` reads `x` before rebinding it, so this use reaches `x <- 1`.
    let index = index_with_attached("x <- 1\nx %<>% f()", &["magrittr"]);
    let file = ScopeId::from(0);

    let map = index.use_def_map(file);
    let bindings = map.bindings_at_use(UseId::from(0));
    assert_eq!(bindings.definitions().len(), 1);
    let def = &index.definitions(file)[bindings.definitions()[0]];
    assert_eq!(def.range(), biome_rowan::TextRange::new(0.into(), 1.into()));
}

#[test]
fn test_magrittr_compound_assignment_has_a_name_but_no_value_handle() {
    // The left operand anchors goto and rename. The assigned value is
    // the result of the pipe, not the right operand.
    let source = "x %<>% f()";
    let parsed = parse(source, RParserOptions::default());
    assert!(!parsed.has_errors());
    let root = parsed.tree().syntax().clone();
    let index = build_index(
        &parsed.tree(),
        TestImportsResolver::with_attached(&["magrittr"]),
    );

    let Some(DefinitionKind::Assign { name, value, .. }) = only_assign_def(&index) else {
        panic!("expected an assign definition");
    };
    assert_eq!(name.to_node(&root).syntax().text_trimmed().to_string(), "x");
    assert!(value.is_none());
}

#[test]
fn test_plain_operators_do_not_bind() {
    // A pipe and a plain infix operator are not assign effects, even with
    // magrittr attached: the match is on the exact operator text.
    assert!(only_assign_def(&index_with_attached("x %>% f()", &["magrittr"])).is_none());
    assert!(only_assign_def(&index_with_attached("x %in% y", &["magrittr"])).is_none());
}

#[test]
fn test_pipe_placement_is_uncertain() {
    // Both pipes splice the left-hand side in as the first argument, so
    // `x <- 1` is `with()`'s `expr`, evaluated in `d`, not its `data`.
    for code in ["d %>% with(x <- 1)", "d |> with(x <- 1)"] {
        let index = index_with_attached(code, &["magrittr"]);
        assert_eq!(index.export("x").count(), 1);
        assert!(!index.export_is_bound("x"));
    }
}

#[test]
fn test_compound_assignment_shadowed_by_local_binding_not_recognized() {
    // A user-defined `%<>%` shadows magrittr's, so the operator binds nothing.
    let index = index_with_attached("`%<>%` <- function(lhs, rhs) {}\nx %<>% f()", &["magrittr"]);
    assert!(only_assign_def(&index).is_none());
}

#[test]
fn test_compound_assignment_complex_lhs_not_recorded() {
    // A complex target binds no name, matching `<-` on `x$y <- v`.
    let index = index_with_attached("x$y %<>% f()", &["magrittr"]);
    assert!(only_assign_def(&index).is_none());
}

#[test]
fn test_compound_assignment_not_recognized_without_magrittr() {
    // Package-aware: without magrittr attached, `%<>%` doesn't resolve, so it
    // stays a plain operator and binds nothing.
    let index = index_with_base("x %<>% f()");
    assert!(only_assign_def(&index).is_none());
}

#[test]
fn test_compound_assignment_use_resolves_to_binding() {
    // A later use resolves to the operator's binding, the same as `assign()`.
    let index = index_with_attached("y %<>% f()\ny", &["magrittr"]);
    let file = ScopeId::from(0);

    // The trailing `y` is use 2 because `%<>%` first reads its target and `f`.
    let map = index.use_def_map(file);
    let bindings = map.bindings_at_use(UseId::from(2));
    assert_eq!(bindings.definitions().len(), 1);
    let def = &index.definitions(file)[bindings.definitions()[0]];
    assert!(matches!(def.kind(), DefinitionKind::Assign { .. }));
}

#[test]
fn test_compound_assignment_definition_range_is_name() {
    // The def's range is the left operand, so `definition_at` locates it when the
    // cursor is on the name at the definition site (not an empty span).
    let index = index_with_attached("value %<>% f()", &["magrittr"]);
    let (scope, _id, def) = index
        .definition_at(biome_rowan::TextSize::from(0))
        .expect("assign def at the name offset");
    assert_eq!(scope, ScopeId::from(0));
    assert!(matches!(def.kind(), DefinitionKind::Assign { .. }));
}

#[test]
fn test_compound_assignment_binding_masks_later_callee() {
    // `local %<>% f()` binds `local`, so the later `local({ ... })` is shadowed
    // and not treated as NSE (no nested scope pushed). The correctness win,
    // parallel to `assign("local", identity)` masking base `local`.
    let index = index_with_attached("local %<>% f()\nlocal({ x <- 1 })", &["magrittr"]);
    assert_eq!(index.scope_ids().count(), 1);
}

#[test]
fn test_binding_operator_mask() {
    for (binding, definite) in [
        ("`%<>%` <- 1", true),
        ("if (k) `%<>%` <- 1 else `%<>%` <- identity", false),
    ] {
        let index = index_with_attached(&format!("{binding}; x %<>% f()"), &["magrittr"]);
        assert_eq!(index.export("x").count(), 1);
        assert_eq!(index.export_is_bound("x"), definite);
    }
}

#[test]
fn test_operator_conditional_and_mixed() {
    for (code, sites) in [
        ("if (k) `%<>%` <- identity; x %<>% f()", vec![(
            27..37,
            7..13,
        )]),
        (
            "if (k) `%<>%` <- 1 else `%<>%` <- identity; x %<>% f()",
            vec![(44..54, 24..30)],
        ),
        ("for (i in xs) { x %<>% f(); `%<>%` <- identity }", vec![(
            16..26,
            28..34,
        )]),
        (
            "for (i in xs) { x %<>% f(); `%<>%` <- identity; break }",
            vec![],
        ),
    ] {
        let index = index_with_attached(code, &["magrittr"]);
        assert_eq!(shadow_sites(&index), sites);
        assert_eq!(index.export("x").count(), 1);
        assert!(!index.export_is_bound("x"));
    }
}

#[test]
fn test_disputed_operator_without_named_target() {
    let index = index_with_attached("if (k) `%<>%` <- identity; x$y %<>% f()", &["magrittr"]);
    assert_eq!(index.export("x").count(), 0);
    assert_eq!(index.diagnostics(), []);
}

#[test]
fn test_disputed_operator_with_conditional_attach() {
    let index = index_with_base("if (a) library(magrittr); if (k) `%<>%` <- identity; x %<>% f()");
    assert_eq!(index.export("x").count(), 0);
    assert_eq!(index.diagnostics(), [
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name: "%<>%".into(),
            call_range: TextRange::new(53.into(), 63.into()),
            reason: AmbiguityReason::ConditionalAttach {
                package: "magrittr".into(),
                attach_range: TextRange::new(7.into(), 24.into())
            },
        }
    ]);
}

#[test]
fn test_operator_lazy_shadow_wins_over_local_competitor() {
    let index = index_with_attached(
        "if (k) `%<>%` <- identity; f <- function() { if (b) `%<>%` <- identity; x %<>% f() }",
        &["magrittr"],
    );
    assert!(index.symbols(ScopeId::from(1)).get("x").is_some());
    assert_eq!(index.diagnostics(), [
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name: "%<>%".into(),
            call_range: TextRange::new(72.into(), 82.into()),
            reason: AmbiguityReason::LazyShadow {
                overwrite_range: TextRange::new(7.into(), 13.into())
            },
        }
    ]);
}
