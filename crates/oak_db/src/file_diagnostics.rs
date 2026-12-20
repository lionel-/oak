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
use crate::Package;

/// A call that reaches a different function, or looks up its arguments
/// differently, depending on which file sources its file. See
/// [`inherited_shadow_diagnostics()`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InheritedShadow {
    callee: String,
    usage: CalleeUsage,
    range: TextRange,
    standalone: ShadowOrigin,
    conflicts: Vec<ShadowConflict>,
}

impl InheritedShadow {
    /// The name the call looks up.
    pub fn callee(&self) -> &str {
        &self.callee
    }

    /// Whether the scan relied on the callee's effects, its value or the
    /// lookups it adds at its arguments.
    pub fn usage(&self) -> CalleeUsage {
        self.usage
    }

    /// The call.
    pub fn range(&self) -> TextRange {
        self.range
    }

    /// What decided the call when the file runs on its own.
    pub fn standalone(&self) -> &ShadowOrigin {
        &self.standalone
    }

    /// Each sourcing context that decides the call differently, in lookup
    /// order and without repeats. Never empty.
    pub fn conflicts(&self) -> &[ShadowConflict] {
        &self.conflicts
    }
}

/// A sourcing file in which the call reaches a different function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowConflict {
    pub sourcing: File,
    pub origin: ShadowOrigin,
}

/// The binding that decided a call, which the effect comparison used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShadowOrigin {
    /// A binding in a file, either directly or through a view of a file that
    /// sources it.
    Binding(File),
    /// A package's namespace, attached or imported whole.
    Package(Package),
    /// The selective imports of a package's `NAMESPACE`.
    ImportFrom(Package),
    Base,
    /// No layer decided the call.
    Unknown,
}

/// Findings for effect ambiguities produced by source inheritance.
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
/// We report this ambiguity.
///
/// A call is ambiguous when any sourcing context resolves it to an effect
/// different from the file's own context. Both are taken at the call's
/// position (see [`ContextLookupsAt`]), so a top-level call doesn't see
/// collation files that load after it, while a function body does. A callee
/// consulted for its value, such as `c()` in `source(c("helpers.R"))`, is
/// ambiguous when the contexts disagree on its value.
pub(crate) fn inherited_shadow_diagnostics(db: &dyn Db, file: File) -> Vec<InheritedShadow> {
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
        let conflicts = point.conflicts(lookups, &standalone);
        if conflicts.is_empty() {
            continue;
        }
        reported.insert(dependency.range());

        diagnostics.push(InheritedShadow {
            callee: callee.to_string(),
            usage,
            range: dependency.range(),
            standalone: origin(&standalone),
            conflicts,
        });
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
        // Compare a helper's lookup in the context of the outer call, but
        // keep the inner head's use kind and the continuation computed
        // during that evaluation.
        let (scope, offset) = match dependency.evaluated_at() {
            Some(call) => (index.scope_at(call.start()).0, call.start()),
            None => (scope, offset),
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
            // A lazy body reads the file's own final callee kind.
            shared = FrameCoverage::default().advance(
                index.export_is_bound(name),
                index.export_callee(name).indexed().skips(kind),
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

    fn conflicts(
        &self,
        lookups: &ContextLookups<'db>,
        standalone: &Treatment,
    ) -> Vec<ShadowConflict> {
        let mut conflicts = Vec::new();
        for (sourcing, layers) in &lookups.sourcing {
            for resolved in self.resolve_layers(layers, self.shared) {
                if self.same_treatment(&resolved, standalone) {
                    continue;
                }
                let conflict = ShadowConflict {
                    sourcing: *sourcing,
                    origin: origin(&resolved),
                };
                if !conflicts.contains(&conflict) {
                    conflicts.push(conflict);
                }
            }
        }
        conflicts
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
            // This layer reads the file's own index, not the result of
            // sourcing it into a different frame.
            ImportLayer::File(file) => {
                let Some((definite, binding)) = file.exports(db).callee(name) else {
                    return;
                };
                (definite, *binding.indexed())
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
            // The index records an `Effects` dependency for `ReturnEarly()`
            // only where replacing the callee with an ordinary function
            // could make the code after the call reachable.
            CalleeUsage::Effects => {
                declaration.has_source() ||
                    declaration.has_attach() ||
                    declaration.has_return_early()
            },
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

/// The binding that decided `resolved`, so a report names the same binding
/// the effect comparison used.
fn origin(resolved: &Treatment) -> ShadowOrigin {
    match &resolved.layer {
        Some(ResolutionLayer::Import(layer)) => match layer {
            ImportLayer::File(file) => ShadowOrigin::Binding(*file),
            ImportLayer::SourcingFile(view) => ShadowOrigin::Binding(view.file()),
            ImportLayer::Import(package) | ImportLayer::Package(package) => {
                ShadowOrigin::Package(*package)
            },
            ImportLayer::From(importer) => ShadowOrigin::ImportFrom(*importer),
        },
        Some(ResolutionLayer::Base(_)) => ShadowOrigin::Base,
        None => ShadowOrigin::Unknown,
    }
}
