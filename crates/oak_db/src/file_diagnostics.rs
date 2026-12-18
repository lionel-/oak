use std::borrow::Cow;
use std::sync::Arc;

use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::NodeOrToken;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_semantic::effects::FrameReads;
use oak_semantic::effects::JoinedUses;
use oak_semantic::effects::LookupFrames;
use oak_semantic::semantic_index::CalleeDependency;
use oak_semantic::semantic_index::CalleeSite;
use oak_semantic::semantic_index::CalleeUsage;
use oak_semantic::semantic_index::FrameCoverage;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::ScopeKind;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::semantic_index::SymbolFlags;
use oak_semantic::semantic_index::UseKind;
use oak_semantic::Declaration;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use crate::diagnostic::Diagnostic;
use crate::diagnostic::DiagnosticKind;
use crate::file_imports::CollationView;
use crate::file_imports::ContextLookups;
use crate::file_imports::ContextLookupsAt;
use crate::file_imports::ImportLayer;
use crate::file_imports::LookupFrame;
use crate::file_imports::LookupLayer;
use crate::file_imports::PossibleSupplier;
use crate::file_imports::ResolutionLayer;
use crate::imports::resolve_usage_effect;
use crate::stubs::stub_declaration_table;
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
/// ambiguous when the contexts disagree on its value.
pub(crate) fn inherited_shadow_diagnostics(db: &dyn Db, file: File) -> Vec<Diagnostic> {
    if file.listed_layers(db, CollationView::Deferred).is_empty() {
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

        let callee = dependency.name();
        let usage = dependency.usage();
        let Some(point) = CalleePoint::new(db, file, dependency) else {
            continue;
        };
        let lookups = lookups_at.at(db, point.scope, point.offset);
        let Some(standalone) = point.standalone(lookups) else {
            continue;
        };
        let clauses = point.conflicts(lookups, &standalone);
        if clauses.is_empty() {
            continue;
        }
        reported.insert(dependency.range());

        let summary = match usage {
            CalleeUsage::Effects => format!("This `{callee}` call has an ambiguous effect."),
            CalleeUsage::Value => format!(
                "This `{callee}()` call resolves differently depending on the sourcing context."
            ),
            CalleeUsage::Lookups => format!(
                "This `{callee}()` call looks up its arguments differently depending on the \
                 sourcing context."
            ),
        };

        diagnostics.push(Diagnostic::new(
            DiagnosticKind::InheritedShadow,
            format!(
                "{summary}\nIt resolves through {alone} when the file is sourced on its own, \
                 {clauses}.",
                alone = describe_resolution(db, &standalone),
                clauses = join_clauses(&clauses),
            ),
            dependency.range(),
            Vec::new(),
        ));
    }

    diagnostics
}

/// A consumed lookup, before the loader and sourcing alternatives fork.
struct CalleePoint<'db> {
    db: &'db dyn Db,
    file: File,
    name: Name<'db>,
    usage: CalleeUsage,
    scope: ScopeId,
    offset: TextSize,
    kind: UseKind,
    shared: FrameCoverage,
    /// For a `Lookups` dependency, the call whose arguments the lookups are
    /// matched against.
    call: Option<RCall>,
    /// For a `Lookups` dependency, the environment arguments the scan read
    /// at the call. The comparison reads them as the scan did.
    frame_reads: FrameReads,
}

/// The ordinary treatment supplied by a file, or the relevant part of a
/// package declaration. Keep the deciding layer for the diagnostic.
struct Treatment {
    declaration: Option<Arc<Declaration>>,
    layer: Option<ResolutionLayer>,
}

impl<'db> CalleePoint<'db> {
    fn new(db: &'db dyn Db, file: File, dependency: &CalleeDependency) -> Option<Self> {
        let index = file.semantic_index(db);
        let (scope, offset, kind) = match dependency.site() {
            CalleeSite::Indexed(id) => {
                let site = match index.uses(id.scope).get(id.use_id) {
                    Some(site) => site,
                    None => panic!("Missing indexed callee use {id:?}"),
                };
                (id.scope, site.range().start(), site.kind())
            },
            CalleeSite::ScanOnly { head, kind } => {
                (index.scope_at(head.start()).0, head.start(), kind)
            },
        };
        let name = dependency.name();
        let mut shared = dependency.continuation().shared();
        if let Some(lazy) = index.enclosing_lazy_scope(scope) {
            // A lazy body can see later enclosing bindings. Do not give the
            // scan's entry seed precedence over the finished file.
            if let CalleeSite::Indexed(id) = dependency.site() {
                for (owner, bindings) in index.binding_snapshots(scope, id.use_id) {
                    // The scan already used any local proof in the body,
                    // including one obtained from a consumed import.
                    if owner != ScopeId::from(0) &&
                        index
                            .ancestor_scope_ids(lazy)
                            .skip(1)
                            .any(|ancestor| ancestor == owner) &&
                        !bindings.may_be_unbound() &&
                        !index.binding_kind(owner, bindings).skips(kind)
                    {
                        return None;
                    }
                }
            } else if index.ancestor_scope_ids(lazy).skip(1).any(|owner| {
                owner != ScopeId::from(0) &&
                    index
                        .symbols(owner)
                        .get(name)
                        .is_some_and(|symbol| symbol.flags().contains(SymbolFlags::IS_BOUND))
            }) {
                // No use means no enclosing snapshots to rule out a local mask.
                return None;
            }
            shared = FrameCoverage::default().advance(
                index.export_is_bound(name),
                index.export_callee(name).skips(kind),
            );
        }
        let call = match dependency.usage() {
            CalleeUsage::Lookups => Some(call_at(db, file, dependency.range())?),
            CalleeUsage::Effects | CalleeUsage::Value => None,
        };
        Some(Self {
            db,
            file,
            name: Name::new(db, name),
            usage: dependency.usage(),
            scope,
            offset,
            kind,
            shared,
            call,
            frame_reads: dependency.frame_reads().clone(),
        })
    }

    /// Whether two treatments agree on what this dependency relies on. For
    /// lookups, that is what each declaration looks up at this call's
    /// matched arguments, not the whole declaration.
    fn same_treatment(&self, left: &Treatment, right: &Treatment) -> bool {
        match &self.call {
            Some(call) => {
                let is_global = runs_at_file_scope(self.file.semantic_index(self.db), self.scope);
                let lookups = |treatment| {
                    published_lookups(self.db, call, treatment, &self.frame_reads, is_global)
                };
                lookups(left) == lookups(right)
            },
            None => same_effect(left.declaration.as_ref(), right.declaration.as_ref()),
        }
    }

    /// Compare the finished standalone view on paths left open by the
    /// file. Later loader siblings can win in lazy bodies only.
    fn standalone(&self, lookups: &ContextLookups<'db>) -> Option<Treatment> {
        let answers = self.resolve_layers(&lookups.own, FrameCoverage::default());
        let mut answers = answers.into_iter();
        let first = answers.next()?;
        // No single baseline if both an ordinary binding and a different
        // package treatment are reachable in the standalone view.
        answers
            .all(|other| self.same_treatment(&other, &first))
            .then_some(first)
    }

    fn conflicts(&self, lookups: &ContextLookups<'db>, standalone: &Treatment) -> Vec<String> {
        let mut clauses = Vec::new();
        for (sourcing, layers) in &lookups.sourcing {
            for resolved in self.resolve_layers(layers, self.shared) {
                if self.same_treatment(&resolved, standalone) {
                    continue;
                }
                let clause = format!(
                    "to {resolution} when sourced by `{sourcing}`",
                    resolution = describe_resolution(self.db, &resolved),
                    sourcing = file_name(self.db, *sourcing)
                );
                if !clauses.contains(&clause) {
                    clauses.push(clause);
                }
            }
        }
        clauses
    }

    fn add_file(
        &self,
        answers: &mut Vec<Treatment>,
        coverage: &mut FrameCoverage,
        layer: &ImportLayer,
        certain: bool,
    ) {
        let db = self.db;
        let name = self.name.text(db);
        let (definite, evidence) = match layer {
            ImportLayer::File(file) if *file == self.file => {
                *coverage = coverage.combine(self.shared);
                return;
            },
            ImportLayer::File(file) => {
                let Some(binding) = file.exports(db).callee(name) else {
                    return;
                };
                binding
            },
            ImportLayer::SourcingFile(view) => {
                let Some(binding) = view.callee(db, name) else {
                    return;
                };
                binding
            },
            _ => return,
        };
        if evidence.competes(self.kind) && answers.is_empty() {
            answers.push(Treatment {
                declaration: None,
                layer: Some(ResolutionLayer::Import(layer.clone())),
            });
        }
        *coverage = coverage.advance(certain && definite, evidence.skips(self.kind));
    }

    /// A namespace layer from one caller can precede a shared-frame write
    /// from another. Track coverage by frame, not by contiguous runs, and
    /// leave only independent layers for package lookup.
    fn resolve_layers(
        &self,
        layers: &[LookupLayer<'db>],
        mut shared: FrameCoverage,
    ) -> Vec<Treatment> {
        // A later loader sibling can mask the file's own binding in the
        // standalone lazy view. A sourcing path begins with the file itself.
        if shared.ends_path() {
            return vec![Treatment {
                declaration: None,
                layer: Some(ResolutionLayer::Import(ImportLayer::File(self.file))),
            }];
        }
        let mut answers = Vec::new();
        let mut parents = FxHashMap::default();
        for layer in layers {
            let LookupLayer::Import {
                layer,
                certain,
                frame,
            } = layer
            else {
                continue;
            };
            let coverage = match frame {
                LookupFrame::Shared => &mut shared,
                LookupFrame::Parent(owner) => parents.entry(*owner).or_default(),
                LookupFrame::Independent => continue,
            };
            if coverage.covered() {
                continue;
            }
            self.add_file(&mut answers, coverage, layer, *certain);
            if coverage.ends_path() {
                return answers;
            }
        }
        self.package_treatments(layers, &mut answers);
        answers
    }

    /// An opaque supplier is not a witness. A settled supplier ahead of it
    /// can still decide the call, so resolve the prefix up to the first gap.
    fn package_treatments(&self, layers: &[LookupLayer<'db>], answers: &mut Vec<Treatment>) {
        let mut packages = Vec::new();
        let complete = layers.iter().all(|layer| {
            if let LookupLayer::Replay(context) = layer {
                let replay = self.file.attach_layers_at(
                    self.db,
                    self.scope,
                    self.offset,
                    self.name,
                    self.kind,
                    *context,
                );
                replay
                    .iter()
                    .all(|supplier| self.add_package(&mut packages, supplier, answers))
            } else {
                self.add_package(&mut packages, layer, answers)
            }
        });
        answers.extend(self.package_treatment(&packages, complete));
    }

    fn package_treatment(&self, packages: &[ResolutionLayer], complete: bool) -> Option<Treatment> {
        let resolved = resolve_usage_effect(self.db, packages, self.name.text(self.db), self.kind)?;
        if !complete && resolved.layer.is_none() {
            return None;
        }
        let declaration = resolved.declaration.filter(|declaration| match self.usage {
            CalleeUsage::Value => declaration.has_value(),
            CalleeUsage::Effects => declaration.has_source() || declaration.has_attach(),
            CalleeUsage::Lookups => declaration.publishes_argument_lookups(),
        });
        Some(Treatment {
            declaration,
            layer: resolved.layer.cloned(),
        })
    }

    fn add_package(
        &self,
        packages: &mut Vec<ResolutionLayer>,
        layer: &LookupLayer<'db>,
        answers: &mut Vec<Treatment>,
    ) -> bool {
        match layer {
            LookupLayer::Import {
                frame: LookupFrame::Shared | LookupFrame::Parent(_),
                ..
            } => {},
            LookupLayer::Import {
                layer,
                certain,
                frame: LookupFrame::Independent,
            } => {
                packages.push(ResolutionLayer::Import(layer.clone()));
                // A whole-file caller can supply this package, but cannot
                // hide the remaining search path on every invocation.
                if !certain {
                    answers.extend(self.package_treatment(packages, false));
                    packages.pop();
                }
            },
            LookupLayer::MissingBase { certain: true } => {
                packages.push(ResolutionLayer::Base(None))
            },
            LookupLayer::Consulted(_) => {},
            LookupLayer::PossibleAttach(PossibleSupplier::Dropped(supplier))
                if !supplier.binds(self.db) => {},
            _ => return false,
        }
        true
    }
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
/// Declarations compare by value: two packages whose stubs declare the same
/// signature and entries have the same effect at any call.
///
/// TODO(declarations) Add coverage for comparing distinct declarations for
/// the same callee when local effect declarations are supported. The stubs
/// have no duplicate callee names across packages, so attach, source, and
/// nested value lookups cannot exercise that comparison.
fn same_effect(left: Option<&Arc<Declaration>>, right: Option<&Arc<Declaration>>) -> bool {
    left == right
}

/// The function lookups `treatment`'s declaration adds at `call`'s matched
/// arguments, as the index would record them for that callee alone. Where it
/// looks up is read from the call's spelling.
fn published_lookups(
    db: &dyn Db,
    call: &RCall,
    treatment: &Treatment,
    frame_reads: &FrameReads,
    is_global: bool,
) -> Vec<(TextRange, UseKind)> {
    let mut frames = LookupFrames::compared(stub_declaration_table(db), frame_reads, is_global);
    JoinedUses::new(call, [treatment.declaration.as_deref()], &mut frames)
        .published()
        .map(|(usage, _)| (usage.site.syntax().text_trimmed_range(), usage.kind))
        .collect()
}

/// Whether code in `scope` runs in the file's top-level frame, as the scan
/// decides it: the nearest enclosing scope that owns bindings is the file's.
fn runs_at_file_scope(index: &SemanticIndex, scope: ScopeId) -> bool {
    index
        .ancestor_scope_ids(scope)
        .map(|ancestor| index.scope(ancestor).kind())
        .find(|kind| kind.owns_bindings())
        .is_some_and(|kind| matches!(kind, ScopeKind::File))
}

/// The call whose whole range is `range`.
fn call_at(db: &dyn Db, file: File, range: TextRange) -> Option<RCall> {
    let root = file.parse(db).syntax();
    let element = root.covering_element(range);
    let node = match element {
        NodeOrToken::Node(node) => node,
        NodeOrToken::Token(token) => token.parent()?,
    };
    node.ancestors()
        .filter_map(RCall::cast)
        .find(|call| call.syntax().text_trimmed_range() == range)
}

/// Describes the binding that decided `resolved`, so the message names the
/// same binding the effect comparison used.
fn describe_resolution(db: &dyn Db, resolved: &Treatment) -> String {
    match &resolved.layer {
        Some(ResolutionLayer::Import(layer)) => describe_source(db, layer),
        Some(ResolutionLayer::Base(_)) => "package `base`".to_string(),
        None => "no known binding".to_string(),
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
