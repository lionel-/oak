use std::borrow::Cow;
use std::ptr;

use biome_rowan::TextSize;
use oak_semantic::effects;
use oak_semantic::semantic_index::CalleeUsage;
use oak_semantic::FunctionHandlers;
use rustc_hash::FxHashSet;

use crate::diagnostic::Diagnostic;
use crate::diagnostic::DiagnosticKind;
use crate::file_imports::CollationView;
use crate::file_imports::ContextLookupsAt;
use crate::file_imports::ImportLayer;
use crate::file_resolve::resolve_import_layer;
use crate::imports::resolve_effect;
use crate::Db;
use crate::File;
use crate::Name;

/// Diagnostics for effect ambiguities produced by source inheritance.
///
/// ```r
/// # main.R                     # helpers.R
/// source <- identity           source("more.R")
/// base::source("helpers.R")
/// ```
///
/// `helpers.R` is analysed on its own, so its `source("more.R")` reads as base
/// `source` and we follow it. But `main.R` binds `source` to `identity` before
/// sourcing `helpers.R`, so at runtime that call might do nothing at all.
/// We report this ambiguity with a diagnostic.
///
/// A call is ambiguous when any sourcing context resolves it to an effect
/// different from the file's own context. Both are taken at the call's
/// position (see [`ContextLookupsAt`]), so a top-level call doesn't see
/// collation files that load after it, while a function body does. A callee
/// consulted for its value, such as `c()` in `source(c("helpers.R"))`, is
/// ambiguous when the contexts disagree on its value handler.
pub(crate) fn inherited_shadow_diagnostics(db: &dyn Db, file: File) -> Vec<Diagnostic> {
    if file
        .inherited_layers(db, CollationView::Deferred)
        .is_empty()
    {
        return Vec::new();
    }

    let mut lookups_at = ContextLookupsAt::new(file);
    let mut reported = FxHashSet::default();
    let mut diagnostics = Vec::new();

    for dependency in file.semantic_index(db).callee_dependencies() {
        // Report each site once, even when both attach and source effects
        // record it. A site is only marked once it conflicts: the `source` in
        // `assign(c(source("a.R")), 1)` is also a `Value` dependency of `c()`,
        // and its value usage can agree across contexts while its effect
        // usage doesn't.
        if reported.contains(&dependency.range()) {
            continue;
        }

        // No package registers handlers for this name, so no context can
        // resolve it to one.
        if !effects::annotates(dependency.name()) {
            continue;
        }

        let callee = dependency.name();
        let name = Name::new(db, callee);
        let usage = dependency.usage();

        // A binding of this file that wins at the call wins in every context,
        // so its effect cannot differ.
        let offset = dependency.range().start();
        if own_binding_wins_at(db, file, name, offset) {
            continue;
        }

        let lookups = lookups_at.at(db, offset);
        let standalone_effect = resolve_usage(db, &lookups.own, callee, usage);
        let clauses = sourcing_context_conflict_clauses(
            db,
            &lookups.sourcing,
            standalone_effect,
            name,
            usage,
        );
        if clauses.is_empty() {
            continue;
        }
        reported.insert(dependency.range());

        let summary = match usage {
            CalleeUsage::Effects => format!("This `{callee}` call has an ambiguous effect."),
            CalleeUsage::Value => format!(
                "This `{callee}()` call resolves differently depending on the sourcing context."
            ),
        };

        diagnostics.push(Diagnostic::new(
            DiagnosticKind::InheritedShadow,
            format!(
                "{summary}\nIt resolves through {alone} when the file is sourced on its own, \
                 {clauses}.",
                alone = describe_resolution(db, &lookups.own, name),
                clauses = join_clauses(&clauses),
            ),
            dependency.range(),
            Vec::new(),
        ));
    }

    diagnostics
}

/// Whether `file`'s own bindings decide the callee `name` of the call starting
/// at `offset` in every context, so no sourcing context can change its effect.
///
/// A call in a lazy scope, such as a function body, reads the file's top-level
/// bindings at the end of the file, so any export of `name` wins.
///
/// A call in an eager scope runs while the file loads, so only bindings that
/// definitely reach the callee win: in `source("a.R"); source <- 2`, the call
/// runs the inherited `source`. This needs the callee's use, which is indexed
/// at `offset` only when the callee is an identifier. A callee that isn't,
/// such as the string in `"source"("a.R")` or the parenthesized
/// `(source)("a.R")`, falls back to the export test of lazy scopes.
fn own_binding_wins_at(db: &dyn Db, file: File, name: Name, offset: TextSize) -> bool {
    let index = file.semantic_index(db);
    let (scope, _) = index.scope_at(offset);
    if index.scope_is_eager(scope) {
        if let Some((use_scope, use_id, _)) = index.use_at(offset) {
            return index.use_is_bound(use_scope, use_id);
        }
    }
    !file.resolve_export(db, name).is_empty()
}

/// Treat entries without a value handler as `None` for value lookups.
/// Contexts that both lack a value handler agree for static evaluation,
/// even if their effect handlers differ.
fn resolve_usage(
    db: &dyn Db,
    layers: &[ImportLayer],
    name: &str,
    usage: CalleeUsage,
) -> Option<&'static FunctionHandlers> {
    let entry = resolve_effect(db, layers, name);
    match usage {
        CalleeUsage::Effects => entry,
        CalleeUsage::Value => entry.filter(|handlers| handlers.has_value()),
    }
}

/// Builds one message clause for each sourcing context whose effect differs from
/// `standalone_effect`.
///
/// Sourcing contexts are alternative runtimes, not lookup-priority bands.
/// Combining them could let a matching context hide a differing one.
fn sourcing_context_conflict_clauses<'db>(
    db: &'db dyn Db,
    contexts: &[(File, Vec<ImportLayer>)],
    standalone_effect: Option<&'static FunctionHandlers>,
    name: Name<'db>,
    usage: CalleeUsage,
) -> Vec<String> {
    let callee_text = name.text(db);
    let mut clauses: Vec<String> = Vec::new();
    let differing = contexts.iter().filter(|(_, layers)| {
        !same_effect(
            resolve_usage(db, layers, callee_text.as_str(), usage),
            standalone_effect,
        )
    });
    for (sourcing, layers) in differing {
        let clause = format!(
            "to {resolution} when sourced by `{sourcing}`",
            resolution = describe_resolution(db, layers, name),
            sourcing = file_name(db, *sourcing),
        );
        // A sourcing file run under several search-path tails contributes one
        // context per tail. Contexts that differ only in a tail the callee
        // doesn't reach describe the same resolution.
        if !clauses.contains(&clause) {
            clauses.push(clause);
        }
    }
    clauses
}

fn join_clauses(clauses: &[String]) -> String {
    let mut joined = String::new();
    for (position, clause) in clauses.iter().enumerate() {
        if position > 0 {
            joined.push_str(", ");
        }
        if position + 1 == clauses.len() {
            joined.push_str("and ");
        }
        joined.push_str(clause);
    }
    joined
}

/// Whether two layer chains resolve a bare call to the same effect.
///
/// The effect registry provides one static [`FunctionHandlers`] per
/// `(package, function)`, so pointer identity is sufficient.
///
/// TODO(declarations) Add coverage for comparing distinct registry entries
/// for the same callee when local effect declarations are supported. The
/// registry has no duplicate callee names across packages, so attach, source,
/// and nested value lookups cannot exercise that comparison.
fn same_effect(
    left: Option<&'static FunctionHandlers>,
    right: Option<&'static FunctionHandlers>,
) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => ptr::eq(left, right),
        (None, None) => true,
        _ => false,
    }
}

/// The first layer that binds `name`, i.e. the one a lookup would settle on.
fn resolve_layer<'db>(
    db: &'db dyn Db,
    layers: &[ImportLayer],
    name: Name<'db>,
) -> Option<ImportLayer> {
    layers
        .iter()
        .find(|layer| !resolve_import_layer(db, layer, name).is_empty())
        .cloned()
}

/// Describes the binding reached by looking up `name` in `layers`.
///
/// If no layer binds `name`, the lookup falls through to base builtins, which
/// resolve by name without a scanned base root.
fn describe_resolution<'db>(db: &'db dyn Db, layers: &[ImportLayer], name: Name<'db>) -> String {
    match resolve_layer(db, layers, name) {
        Some(layer) => describe_source(db, &layer),
        None => "package `base`".to_string(),
    }
}

fn describe_source(db: &dyn Db, layer: &ImportLayer) -> String {
    match layer {
        ImportLayer::File(file) => format!("a binding in `{}`", file_name(db, *file)),
        ImportLayer::SourcingFile(view) => {
            format!("a binding in `{}`", file_name(db, view.file()))
        },
        ImportLayer::Import(package) | ImportLayer::Package(package) => {
            format!("package `{}`", package.name(db))
        },
        ImportLayer::From(importer) => format!("an import of `{}`", importer.name(db)),
    }
}

fn file_name(db: &dyn Db, file: File) -> Cow<'_, str> {
    file.path(db).file_name().unwrap_or_default()
}
