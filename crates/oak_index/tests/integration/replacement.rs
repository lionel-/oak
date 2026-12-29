use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_index::semantic_index::DefinitionId;
use oak_index::semantic_index::DefinitionKind;
use oak_index::semantic_index::ScopeId;
use oak_index::semantic_index::ScopedUseId;
use oak_index::semantic_index::SemanticCallKind;
use oak_index::semantic_index::SemanticDiagnostic;
use oak_index::semantic_index::SemanticIndex;
use oak_index::semantic_index::SymbolFlags;

use crate::common::build_with;
use crate::common::index;
use crate::common::index_with_base;
use crate::common::semantic_call_kinds;
use crate::resolvers::TestImportsResolver;

/// `nth` is zero-based.
fn range_of(source: &str, needle: &str, nth: usize) -> TextRange {
    let start = source
        .match_indices(needle)
        .nth(nth)
        .map(|(start, _)| start)
        .unwrap();
    TextRange::at(
        TextSize::from(start as u32),
        TextSize::from(needle.len() as u32),
    )
}

fn reaching(index: &SemanticIndex, range: TextRange) -> Vec<(ScopeId, &'static str)> {
    let occurrence = index.occurrence_at(range.start()).unwrap();
    assert_eq!(occurrence.range(), range);
    let use_id = occurrence.expression().unwrap();
    use_reaching(index, ScopedUseId {
        scope: occurrence.scope(),
        use_id,
    })
}

fn kind_name(kind: &DefinitionKind) -> &'static str {
    match kind {
        DefinitionKind::Assignment(_) => "Assignment",
        DefinitionKind::SuperAssignment(_) => "SuperAssignment",
        DefinitionKind::Replacement { .. } => "Replacement",
        DefinitionKind::Parameter(_) => "Parameter",
        DefinitionKind::ForVariable(_) => "ForVariable",
        DefinitionKind::Import { .. } => "Import",
        DefinitionKind::Assign { .. } => "Assign",
    }
}

#[test]
fn test_each_target_form_defines_the_root() {
    let forms = [
        "x[i] <- v",
        "x[[i]] <- v",
        "x$a <- v",
        "x@a <- v",
        "names(x) <- v",
        "names(x)[2] <- v",
        "attr(x, \"a\")$b[[1]] <- v",
        "x[i] = v",
        "v -> x$a",
        "v -> names(x)[2]",
    ];
    let file = ScopeId::from(0);
    for source in forms {
        let index = index(source);
        let root = range_of(source, "x", 0);

        let definitions: Vec<_> = index.definitions(file).iter().collect();
        assert_eq!(definitions.len(), 1, "{source}");
        let (_, definition) = definitions[0];
        assert!(matches!(
            definition.kind(),
            DefinitionKind::Replacement { .. }
        ));
        assert_eq!(definition.range(), root);

        // The root is a use as well, reaching nothing in this file.
        assert_eq!(reaching(&index, root), vec![]);

        let x = index.symbols(file).get("x").unwrap();
        assert_eq!(x.flags(), SymbolFlags::IS_USED.union(SymbolFlags::IS_BOUND));
    }
}

#[test]
fn test_replacement_is_placed_in_flow_order() {
    let source = "x <- 1\nx\nx$a <- x\nx\n";
    let index = index(source);
    let file = ScopeId::from(0);

    assert_eq!(reaching(&index, range_of(source, "x", 1)), vec![(
        file,
        "Assignment"
    )]);
    // The value and the root both see the binding before the write.
    assert_eq!(reaching(&index, range_of(source, "x", 3)), vec![(
        file,
        "Assignment"
    )]);
    assert_eq!(reaching(&index, range_of(source, "x", 2)), vec![(
        file,
        "Assignment"
    )]);
    assert_eq!(reaching(&index, range_of(source, "x", 4)), vec![(
        file,
        "Replacement"
    )]);
}

#[test]
fn test_conditional_replacement_joins_the_previous_binding() {
    let source = "x <- 1\nif (c) x[1] <- 2\nx\n";
    let index = index(source);
    let file = ScopeId::from(0);

    assert_eq!(reaching(&index, range_of(source, "x", 2)), vec![
        (file, "Assignment"),
        (file, "Replacement"),
    ]);
}

#[test]
fn test_string_root_is_not_a_definition() {
    let index = index("\"x\"[1] <- 1");
    assert_eq!(index.definitions(ScopeId::from(0)).len(), 0);
}

#[test]
fn test_replacement_in_function_defines_a_local() {
    // R copies the outer `x` into a local `x` in `f`.
    let source = "x <- 1\nf <- function() {\n  x$a <- 1\n  x\n}\n";
    let index = index(source);
    let file = ScopeId::from(0);
    let body = ScopeId::from(1);

    let definitions: Vec<_> = index
        .definitions(body)
        .iter()
        .map(|(_, def)| kind_name(def.kind()))
        .collect();
    assert_eq!(definitions, vec!["Replacement"]);

    // The root reads the outer binding. The later use reads the local replacement.
    assert_eq!(reaching(&index, range_of(source, "x", 1)), vec![(
        file,
        "Assignment"
    )]);
    assert_eq!(reaching(&index, range_of(source, "x", 2)), vec![(
        body,
        "Replacement"
    )]);
}

#[test]
fn test_super_replacement_root_is_a_plain_use() {
    let source = "x <- 1\nf <- function() x[1] <<- 2\nx\n";
    let index = index(source);
    let file = ScopeId::from(0);
    let body = ScopeId::from(1);

    assert_eq!(index.definitions(body).len(), 0);
    let x = index.symbols(body).get("x").unwrap();
    assert_eq!(x.flags(), SymbolFlags::IS_USED);

    let file_definitions: Vec<_> = index
        .definitions(file)
        .iter()
        .map(|(_, def)| (kind_name(def.kind()), def.range()))
        .collect();
    assert_eq!(file_definitions, vec![
        ("Assignment", range_of(source, "x", 0)),
        ("Assignment", range_of(source, "f", 0)),
    ]);

    assert_eq!(reaching(&index, range_of(source, "x", 1)), vec![(
        file,
        "Assignment"
    )]);
    assert_eq!(reaching(&index, range_of(source, "x", 2)), vec![(
        file,
        "Assignment"
    )]);
}

#[test]
#[ignore = "D6 owns the enclosing-scope lookup for `<<-` replacement forms"]
fn test_super_replacement_joins_the_enclosing_binding() {
    // R rebinds the file's `x` when `f()` runs, so a later use may read the write.
    let source = "x <- 1\nf <- function() x[1] <<- 2\nx\n";
    let index = index(source);
    let file = ScopeId::from(0);

    assert_eq!(reaching(&index, range_of(source, "x", 2)), vec![
        (file, "Assignment"),
        (file, "Replacement"),
    ]);
}

/// The definitions reaching the root use stored in each replacement of
/// `scope`, in definition order, read through the stored use itself. Checks
/// that each stored use sits at its definition's range.
fn root_use_reaching(index: &SemanticIndex, scope: ScopeId) -> Vec<Vec<(ScopeId, &'static str)>> {
    index
        .definitions(scope)
        .iter()
        .filter_map(|(_, def)| {
            let DefinitionKind::Replacement { root_use, .. } = def.kind() else {
                return None;
            };
            assert_eq!(
                index.uses(root_use.scope)[root_use.use_id].range(),
                def.range()
            );
            Some(use_reaching(index, *root_use))
        })
        .collect()
}

fn use_reaching(index: &SemanticIndex, site: ScopedUseId) -> Vec<(ScopeId, &'static str)> {
    index
        .reaching_bindings(site.scope, site.use_id)
        .flat_map(|(scope, bindings)| {
            bindings
                .definitions()
                .iter()
                .map(move |&def_id| (scope, kind_name(index.definitions(scope)[def_id].kind())))
        })
        .collect()
}

#[test]
fn test_replacement_root_use_reads_the_previous_write() {
    let source = "x <- 1\nx$a <- 2\nnames(x)[1] <- \"b\"\n";
    let index = index(source);
    let file = ScopeId::from(0);

    assert_eq!(root_use_reaching(&index, file), vec![
        vec![(file, "Assignment")],
        vec![(file, "Replacement")],
    ]);
}

#[test]
fn test_replacement_root_use_in_a_loop_reads_itself() {
    let source = "x <- 1\nfor (i in 1:2) x[i] <- i\n";
    let index = index(source);
    let file = ScopeId::from(0);

    assert_eq!(root_use_reaching(&index, file), vec![vec![
        (file, "Assignment"),
        (file, "Replacement"),
    ]]);
}

#[test]
fn test_replacement_root_use_without_local_binding() {
    let index = index("x$a <- 1");
    let file = ScopeId::from(0);
    assert_eq!(root_use_reaching(&index, file), vec![vec![]]);
}

#[test]
fn test_replacement_in_on_load_keeps_its_root_use_scope() {
    // The definition is routed to the file scope, while its root use stays in
    // the `on_load()` scope. The hook runs after the file, so the use reads
    // the file's final bindings, the write included.
    let source = "x <- 1\nrlang::on_load(x$a <- 2)\n";
    let index = index_with_base(source);
    let file = ScopeId::from(0);
    let hook = ScopeId::from(1);

    let DefinitionKind::Replacement { root_use, .. } =
        index.definitions(file)[DefinitionId::from(1)].kind()
    else {
        panic!("Expected a replacement");
    };
    assert_eq!(root_use.scope, hook);
    assert_eq!(root_use_reaching(&index, file), vec![vec![
        (file, "Assignment"),
        (file, "Replacement"),
    ]]);
}

#[test]
fn test_replacement_in_on_exit_keeps_its_root_use_scope() {
    let source = "f <- function() {\n  x <- 1\n  on.exit(x$a <- 2)\n}\n";
    let index = index_with_base(source);
    let body = ScopeId::from(1);
    let hook = ScopeId::from(2);

    let DefinitionKind::Replacement { root_use, .. } =
        index.definitions(body)[DefinitionId::from(1)].kind()
    else {
        panic!("Expected a replacement");
    };
    assert_eq!(root_use.scope, hook);
    assert_eq!(root_use_reaching(&index, body), vec![vec![
        (body, "Assignment"),
        (body, "Replacement"),
    ]]);
}

#[test]
fn test_closure_before_replacement_sees_it() {
    let source = "f <- function() x\nx[1] <- \"b\"\n";
    let index = index(source);
    let file = ScopeId::from(0);

    assert_eq!(reaching(&index, range_of(source, "x", 0)), vec![(
        file,
        "Replacement"
    )]);
}

#[test]
fn test_closure_before_replacement_in_enclosing_function_sees_it() {
    let source =
        "x <- \"a\"\nouter <- function() {\n  g <- function() x\n  x[1] <- \"b\"\n  g()\n}\n";
    let index = index(source);
    let outer = ScopeId::from(1);

    // `g()` may run before the write, so the file binding also reaches.
    assert_eq!(reaching(&index, range_of(source, "x", 1)), vec![
        (outer, "Replacement"),
        (ScopeId::from(0), "Assignment"),
    ]);
}

#[test]
fn test_super_assignment_targets_a_later_replacement_binding() {
    let source =
        "x <- 1\nouter <- function() {\n  g <- function() x <<- 2\n  x$a <- 3\n  g()\n  x\n}\n";
    let index = index(source);
    let file = ScopeId::from(0);
    let outer = ScopeId::from(1);

    let kinds = |scope| -> Vec<_> {
        index
            .definitions(scope)
            .iter()
            .map(|(_, def)| kind_name(def.kind()))
            .collect()
    };
    assert_eq!(kinds(file), vec!["Assignment", "Assignment"]);
    assert_eq!(kinds(outer), vec![
        "SuperAssignment",
        "Assignment",
        "Replacement"
    ]);
    // As for a plain binding, the target depends on when `g()` runs.
    assert!(matches!(
        index.diagnostics(),
        [SemanticDiagnostic::AmbiguousSuperAssignment { name, binding_range, .. }]
            if name == "x" && *binding_range == range_of(source, "x", 2)
    ));
}

#[test]
#[ignore = "D6 owns the enclosing-scope lookup for `<<-` replacement forms, including locked targets"]
fn test_super_replacement_of_locked_package_binding() {
    let resolver = TestImportsResolver::with_base().with_exports("base", &["pi"]);
    let index = build_with("f <- function() pi[1] <<- 2\n", resolver);
    let file = ScopeId::from(0);
    let body = ScopeId::from(1);

    assert!(index.symbols(file).get("pi").is_none());
    assert_eq!(index.definitions(body).len(), 0);
    assert_eq!(index.diagnostics().len(), 1);
    assert!(matches!(
        &index.diagnostics()[0],
        SemanticDiagnostic::LockedSuperAssignment { name, package, .. }
            if name == "pi" && package == "base"
    ));
}

#[test]
fn test_replacement_shadows_a_source_callee() {
    let index = index_with_base("source$a <- 1\nsource(\"a.R\")\n");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

/// The assignment reads `x`, not `quote()`. Oak records the replacement
/// definition even when no binding reaches that read.
#[test]
fn test_quoted_root_is_a_definition() {
    let source = "quote(x)[1] <- 1\n";
    let index = index_with_base(source);
    let definitions: Vec<_> = index
        .definitions(ScopeId::from(0))
        .iter()
        .map(|(_, def)| (kind_name(def.kind()), def.range()))
        .collect();
    assert_eq!(definitions, vec![("Replacement", range_of(source, "x", 0))]);
}

#[test]
fn test_root_in_child_scope_is_not_a_definition() {
    let index = index_with_base("local(x)[1] <- 1\n");
    assert_eq!(index.definitions(ScopeId::from(0)).len(), 0);
}

#[test]
fn test_root_evaluated_in_current_frame_is_a_definition() {
    let source = "evalq(x)[1] <- 1\n";
    let index = index_with_base(source);
    let definitions: Vec<_> = index
        .definitions(ScopeId::from(0))
        .iter()
        .map(|(_, def)| (kind_name(def.kind()), def.range()))
        .collect();
    assert_eq!(definitions, vec![("Replacement", range_of(source, "x", 0))]);
}
