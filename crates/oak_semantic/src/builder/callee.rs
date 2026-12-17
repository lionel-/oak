use std::borrow::Cow;
use std::sync::Arc;

use aether_syntax::RCall;
use biome_rowan::AstSeparatedList;
use oak_core::syntax_ext::strip_parentheses;

use super::bare_declarations;
use super::bare_head;
use super::call_head;
use super::CallHead;
use super::ScanState;
use super::SemanticIndexBuilder;
use crate::declaration::Declaration;
use crate::effects;
use crate::effects::AttachUncertainty;
use crate::effects::AttachWitnesses;
use crate::effects::CalleeOrigin;
use crate::effects::CalleeResolution;
use crate::effects::DeclarationTable;
use crate::effects::DroppedAttach;
use crate::effects::EffectSite;
use crate::effects::PossibleSuppliers;
use crate::resolver::AttachLookup;
use crate::resolver::ImportedEffects;
use crate::resolver::ImportsResolver;
use crate::semantic_index::CalleeContinuation;
use crate::semantic_index::FrameCoverage;
use crate::semantic_index::NamespaceAccessKind;
use crate::semantic_index::ScopeId;
use crate::semantic_index::UseKind;

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Resolve during the scan, not the walk, because bare names depend on
    /// flow-precise bindings and attachments at the call site. Qualified names
    /// bypass those bindings, and the `sourceDir()` idiom overrides the
    /// declaration that name lookup finds.
    ///
    /// Lookup returns uncertainty without emitting diagnostics. Effect handling
    /// and static evaluation each use [`CalleeResolution::ambiguity()`] to
    /// report only uncertainty relevant to the part of the declaration they
    /// need.
    pub(super) fn resolve_callee(&mut self, call: &RCall) -> CalleeResolution {
        self.resolve_head(&call_head(call), None)
    }

    /// Honor the lookup kind of the call head or function argument. A
    /// value read can stop at a dataset that a direct call skips.
    ///
    /// Without the call, a name whose declarations only add argument lookups
    /// is not searched. That is safe for readers of a handler, a value or a
    /// result, because such declarations have no effect entries. The scan
    /// passes the call so that its writer check sees the lookups.
    pub(super) fn resolve_head(
        &mut self,
        head: &CallHead,
        call: Option<&RCall>,
    ) -> CalleeResolution {
        match head {
            CallHead::Bare { name, kind, .. } => {
                let resolution = self.resolve_symbol(name, *kind, call);

                // Local bindings must not disable the `sourceDir()` idiom,
                // which is usually defined in the file itself. Keep the lookup
                // origin, but discard its uncertainty because the idiom's
                // declaration applies regardless of which binding the name
                // resolves to.
                match effects::source_dir_idiom(name) {
                    Some(declaration) => {
                        CalleeResolution::settled(resolution.origin, Some(declaration))
                    },
                    None => resolution,
                }
            },

            CallHead::Qualified {
                package,
                function,
                access,
            } => CalleeResolution::new(
                CalleeOrigin::Qualified,
                self.resolve_package(function, call, |this| {
                    qualified_effects(&this.resolver, package, function, *access)
                })
                .unwrap_or(ImportedEffects::Settled(None)),
                None,
            ),

            CallHead::Undecodable | CallHead::Dynamic => {
                CalleeResolution::settled(CalleeOrigin::Dynamic, None)
            },
        }
    }

    /// Local bindings take precedence over both dropped attaches and lazy
    /// ancestor bindings. Calls and binding operators share this lookup.
    pub(super) fn resolve_symbol(
        &mut self,
        sym: &str,
        kind: UseKind,
        call: Option<&RCall>,
    ) -> CalleeResolution {
        let mut local = self.scan.bound_so_far.lookup(sym, kind);
        if local.coverage.ends_path() {
            return CalleeResolution::settled(CalleeOrigin::Local, self.resolve_local_effects(sym));
        }

        if self
            .scan
            .back_edges
            .iter()
            .any(|edge| edge.reaches(sym, &self.scan.bound_so_far))
        {
            local.competitor.get_or_insert(EffectSite::Unconfirmed);
        }
        let lazy = !self.in_eager_attach_flow();
        let mut resolution = self.resolve_import(sym, kind, local.coverage, lazy, call);
        let shadow = if lazy && resolution.declaration().is_some() {
            self.is_lazily_shadowed(sym, kind)
        } else {
            None
        };
        resolution.lazy_shadow = shadow.and_then(EffectSite::witness);
        resolution.continuation = CalleeContinuation(local.coverage);
        resolution.skip_producers = local.producers;
        resolution.local_competitor = local.competitor;
        resolution.with_ordinary_rebinding(
            matches!(shadow, Some(EffectSite::Unconfirmed)) || self.has_ordinary_rebinding(sym),
        )
    }

    fn resolve_import(
        &mut self,
        sym: &str,
        kind: UseKind,
        coverage: FrameCoverage,
        lazy: bool,
        call: Option<&RCall>,
    ) -> CalleeResolution {
        let Some(effects) = self.resolve_after_local(sym, kind, coverage, call) else {
            return CalleeResolution::new(
                CalleeOrigin::Import,
                ImportedEffects::Settled(None),
                None,
            );
        };
        let lazy_with_handler = lazy && effects.handler().is_some();
        let dropped = lazy && self.dropped_attach_binds(sym, kind);
        let uncertainty =
            self.flow_attach_uncertainty(sym, kind, lazy && !lazy_with_handler, dropped);
        let mut resolution = CalleeResolution::new(CalleeOrigin::Import, effects, uncertainty);
        // A dropped file attach can mask a lazy handler even when there
        // is no alternative in this unit. Its arguments may be quoted;
        // an ordinary rebinding would still evaluate them in the caller.
        resolution.masked = lazy_with_handler && dropped;
        resolution
    }

    /// Return a dispute whenever a possible attach can change lookup, even
    /// if no branch can explain it. With no handler in a lazy body, every
    /// possible supplier counts, including file sites outside the current flow.
    /// `test_conditional_attach_parity` pins lazy lookup to the file-level answers.
    fn flow_attach_uncertainty(
        &mut self,
        sym: &str,
        kind: UseKind,
        lazy_without_handler: bool,
        dropped: bool,
    ) -> Option<AttachUncertainty> {
        // Reaching `f` in `if (k) { library(pkg); f <- function() ... }`
        // requires the attach. Only packages on entry can be excluded:
        // an ancestor's final search path can include later ones.
        let exclude: &[String] = if lazy_without_handler {
            &[]
        } else {
            &self.scan.attached_on_entry
        };
        let attaches = &self.scan.attached_so_far;
        let mut unchecked = attaches.possible_suppliers(&mut self.resolver, sym, kind, exclude);
        if unchecked.is_empty() && !(lazy_without_handler && dropped) {
            return None;
        }

        // The alternatives describe direct predecessors only. A loop or
        // an enclosing unit can leave other sites in the possible set.
        // Account for a winner before deciding whether it can be cited.
        let mut suppliers = PossibleSuppliers::Known(Vec::new());
        let inherited = &self.scan.attached_inherited;
        let flow = attaches
            .alternatives(sym, kind)
            .filter_map(|(path, start, sites, single_insertion)| {
                let path = attach_search_path(inherited, &path);
                let start = inherited.len() + start;
                // A single extra first attach can make a later reattach a
                // no-op. Then the winner is in the common suffix, but the
                // optional site is what changed its precedence.
                let end = if single_insertion {
                    path.len()
                } else {
                    start + sites.len()
                };
                let (site, declaration) =
                    match self.resolver.attach_lookup(sym, kind, &path, start..end) {
                        AttachLookup::Supplier { site, declaration } => (site, declaration),
                        AttachLookup::NotSupplier => return None,
                        AttachLookup::Incomplete => {
                            suppliers = PossibleSuppliers::Unknown(Vec::new());
                            return None;
                        },
                    };
                let direct = site.checked_sub(start).and_then(|index| sites.get(index));
                if let Some(attach) = direct {
                    unchecked.retain(|pending| *pending != attach);
                    suppliers.record(declaration.as_ref());
                } else {
                    suppliers = PossibleSuppliers::Unknown(Vec::new());
                }
                // Include mask-only packages on both paths. They can witness
                // a different winner but cannot supply the indexed handler.
                let compare = lazy_without_handler &&
                    declaration.is_some() &&
                    self.scan.has_mask_only_attach();
                if compare || direct.is_none() {
                    match self.resolver.attach_lookup(
                        sym,
                        kind,
                        &attach_search_path(inherited, attaches.packages()),
                        inherited.len()..inherited.len() + attaches.len(),
                    ) {
                        AttachLookup::Supplier {
                            declaration: chosen,
                            ..
                        } if compare && chosen == declaration => return None,
                        AttachLookup::Supplier { .. } => {},
                        _ if direct.is_none() => return None,
                        _ => {},
                    }
                }
                let attach = direct.or_else(|| single_insertion.then(|| &sites[0]))?;
                Some(DroppedAttach {
                    package: attach.package.clone(),
                    attach_range: attach.range,
                    declaration,
                })
            })
            .collect();
        // A branch in an enclosing function cannot witness a warning in
        // this body. Its attach can still supply the callee. Probe inherited
        // sites separately because their relative order is unknown here.
        let can_account_for_dropped_attaches = lazy_without_handler || !dropped;
        if can_account_for_dropped_attaches {
            unchecked.retain(|site| {
                if attaches.is_local_mask(site.range) {
                    return true;
                }
                match self.resolver.attach_lookup(
                    sym,
                    kind,
                    std::slice::from_ref(&site.package),
                    0..1,
                ) {
                    AttachLookup::Supplier { declaration, .. } => {
                        suppliers.record(declaration.as_ref())
                    },
                    AttachLookup::NotSupplier => {},
                    AttachLookup::Incomplete => return true,
                }
                false
            });
        }
        let complete = unchecked.is_empty() && can_account_for_dropped_attaches;
        let file = if lazy_without_handler {
            self.file_attach_witnesses(sym, kind, &mut suppliers)
        } else {
            Vec::new()
        };
        let identified = matches!(&suppliers, PossibleSuppliers::Known(sites) if !sites.is_empty());
        if !complete || !identified {
            suppliers = PossibleSuppliers::unidentified(self.resolver.declarations(), sym);
        }
        Some(AttachUncertainty {
            witnesses: AttachWitnesses { flow, file },
            suppliers,
        })
    }

    /// Look up the effects of a callee or value on the scan unit's search
    /// path, ignoring local bindings. A writer can remain possible even
    /// when the lookup cannot select a handler.
    pub(super) fn resolve_attached_effects(&mut self, sym: &str, kind: UseKind) -> ImportedEffects {
        self.resolve_after_local(sym, kind, FrameCoverage::default(), None)
            .unwrap_or(ImportedEffects::Settled(None))
    }

    fn resolve_after_local(
        &mut self,
        sym: &str,
        kind: UseKind,
        coverage: FrameCoverage,
        call: Option<&RCall>,
    ) -> Option<ImportedEffects> {
        self.resolve_package(sym, call, |this| {
            let attached = this.scan.attach_search_path();
            this.resolver
                .resolve_after_local(sym, kind, &attached, coverage)
        })
    }

    /// `None` means the scan skipped the search, not that the search found
    /// no declaration. Besides undeclared names, the scan can skip names
    /// with only argument lookups unless an argument might name a writer.
    fn resolve_package(
        &mut self,
        name: &str,
        call: Option<&RCall>,
        lookup: impl FnOnce(&mut Self) -> ImportedEffects,
    ) -> Option<ImportedEffects> {
        let table = self.resolver.declarations();
        #[cfg(feature = "testing")]
        if table.full_package_lookup {
            return Some(lookup(self));
        }
        if !table.declares(name) ||
            (table.only_argument_lookups(name) &&
                !call.is_some_and(|call| self.spells_writer(call)))
        {
            return None;
        }
        Some(lookup(self))
    }

    // Skip the search only if no declaration for the spelling can trigger
    // the writer check, including through a re-export or mask. Only bare
    // symbols and strings add lookups. The value check covers `base::source`.
    fn spells_writer(&self, call: &RCall) -> bool {
        let Ok(args) = call.arguments() else {
            return false;
        };
        args.items()
            .iter()
            .flatten()
            .filter_map(|arg| arg.value())
            .any(
                |value| match bare_head(&strip_parentheses(value), UseKind::Callee) {
                    CallHead::Bare { name, .. } => bare_declarations(&self.resolver, &name)
                        .any(|declaration| declaration.may_write_through_reexport_or_mask()),
                    CallHead::Undecodable => true,
                    CallHead::Dynamic | CallHead::Qualified { .. } => false,
                },
            )
    }

    /// Local resolver for declared effects, mirroring the imports resolver's
    /// `resolve_effects()` method on the cross-file side.
    ///
    /// TODO(nse, annotations): Resolve effects declare()'d on local functions.
    ///
    /// TODO(nse, inference): Infer effects from local function bodies. Calling
    /// `g()` should apply the attach in `g <- function() library(shiny)`. Mutual
    /// recursion needs a fixed point.
    fn resolve_local_effects(&self, _name: &str) -> Option<Arc<Declaration>> {
        None
    }

    /// An enclosing scope can bind `name` after a lazy body is defined
    /// but before it runs. The scan checks for this shadow only when it
    /// has selected a handler for the call.
    fn is_lazily_shadowed(&self, name: &str, kind: UseKind) -> Option<EffectSite> {
        let mut open_scopes = self.scan.open_scopes.iter().rev();
        match open_scopes.next() {
            // Search the body's ancestors from the inside out for a binding of
            // `name` we can't order against the body (see the doc above). Here
            // the body is the innermost open scope, e.g. a `local()` /
            // `on_load()` body the scan entered before the walk gave it an
            // arena scope. Its ancestors are the frames beneath it, then the
            // arena scopes from `current_scope` out (included). The `None` arm
            // is the mirror case, where `current_scope` is the body itself and
            // the walk starts at its parent.
            Some(body) => {
                let mut crossed_lazy = body.kind.is_lazy();
                for scope in open_scopes {
                    if crossed_lazy {
                        if let Some(site) = scope.bindings.site(name, kind) {
                            return Some(site);
                        }
                    }
                    if scope.kind.is_lazy() {
                        crossed_lazy = true;
                    }
                }

                self.lazy_shadow_in_arena(name, kind, Some(self.current_scope), crossed_lazy)
            },

            // No frames: the body is `current_scope` itself (a function or
            // other lazy context like `reactive()`, scanned at walk time), so
            // its ancestors start at its parent.
            None => self.lazy_shadow_in_arena(
                name,
                kind,
                self.scopes[self.current_scope].parent,
                self.scopes[self.current_scope].kind.is_lazy(),
            ),
        }
    }

    /// Walk arena scopes outward from `start`, returning the first that binds
    /// `name` after a lazy boundary has been crossed.
    fn lazy_shadow_in_arena(
        &self,
        name: &str,
        kind: UseKind,
        start: Option<ScopeId>,
        mut crossed_lazy: bool,
    ) -> Option<EffectSite> {
        let mut scope = start;

        while let Some(s) = scope {
            if crossed_lazy {
                if let Some(site) = self.scope_binding_site(s, name, kind) {
                    return Some(site);
                }
            }
            if self.scopes[s].kind.is_lazy() {
                crossed_lazy = true;
            }
            scope = self.scopes[s].parent;
        }

        None
    }

    /// File-wide candidates are a fallback for a missing handler when no
    /// witness in this unit explains the decision. Probe each separately,
    /// most recent first, without assuming a runtime order across units.
    fn file_attach_witnesses(
        &mut self,
        sym: &str,
        kind: UseKind,
        suppliers: &mut PossibleSuppliers,
    ) -> Vec<DroppedAttach> {
        let mut candidates = Vec::new();
        for (package, site) in self.scan.dropped_attaches().rev() {
            if !self.resolver.attach_may_bind(package, sym, kind) {
                continue;
            }
            let Some(attach_range) = site.witness() else {
                *suppliers = PossibleSuppliers::Unknown(Vec::new());
                continue;
            };
            if self.scan.attached_so_far.is_local_mask(attach_range) {
                // The flow pass already accounts for this site.
                continue;
            }
            // A lookup on the whole path could fall through to base. Only
            // this attach or one of its dependencies can witness the change.
            match self
                .resolver
                .attach_lookup(sym, kind, std::slice::from_ref(package), 0..1)
            {
                AttachLookup::Supplier { declaration, .. } => {
                    suppliers.record(declaration.as_ref());
                    if declaration.is_some() {
                        candidates.push(DroppedAttach {
                            package: package.clone(),
                            attach_range,
                            declaration,
                        });
                    }
                },
                AttachLookup::NotSupplier => {},
                AttachLookup::Incomplete => *suppliers = PossibleSuppliers::Unknown(Vec::new()),
            }
        }
        candidates
    }

    /// A file branch dropped at a join, an unconfirmed source effect or a
    /// file hook can mask a lazy lookup even when absent from its path.
    fn dropped_attach_binds(&mut self, sym: &str, kind: UseKind) -> bool {
        self.scan
            .dropped_attaches()
            .any(|(package, _)| self.resolver.attach_may_bind(package, sym, kind))
    }
}

impl PossibleSuppliers {
    fn unidentified(table: &DeclarationTable, name: &str) -> Self {
        // A re-export can supply any of these lookups. A handler for the
        // same name makes argument evaluation uncertain but does not rule
        // out a lookup by another function.
        let mut lookups: Vec<_> = table
            .lookup_argument_uses(name)
            .map(|(_, declaration)| Some(Arc::clone(declaration)))
            .collect();
        if table.lookup_any(name).next().is_some() {
            return Self::Unknown(lookups);
        }
        if lookups.is_empty() {
            return Self::Ordinary;
        }
        lookups.push(None);
        Self::Known(lookups)
    }

    // A later winner cannot restore completeness after an incomplete lookup.
    fn record(&mut self, declaration: Option<&Arc<Declaration>>) {
        if let Self::Known(suppliers) = self {
            suppliers.push(declaration.map(Arc::clone));
        }
    }
}

/// A syntax-only prepass can skip package lookup if no handler for
/// `function` matches `uses`, for example when checking for assignments.
pub(crate) fn resolve_qualified_effects(
    resolver: &dyn ImportsResolver,
    package: &str,
    function: &str,
    access: NamespaceAccessKind,
    uses: fn(&Declaration) -> bool,
) -> ImportedEffects {
    if !resolver.declarations().lookup_any(function).any(uses) {
        return ImportedEffects::Settled(None);
    }
    qualified_effects(resolver, package, function, access)
}

fn qualified_effects(
    resolver: &dyn ImportsResolver,
    package: &str,
    function: &str,
    access: NamespaceAccessKind,
) -> ImportedEffects {
    match access {
        NamespaceAccessKind::Export => resolver.resolve_qualified_effects(package, function),
        NamespaceAccessKind::Internal => resolver.resolve_internal_effects(package, function),
    }
}

impl ScanState {
    /// File-wide sites absent from the current path, including sites from
    /// deferred hooks whose flow is no longer active.
    fn dropped_attaches(&self) -> impl DoubleEndedIterator<Item = &(String, EffectSite)> {
        self.attached_anywhere.iter().filter(|(package, _)| {
            !self.attached_inherited.contains(package) &&
                !self.lookup_packages_since(0).any(|name| name == package)
        })
    }

    /// Mask-only packages can witness a diagnostic but cannot supply a
    /// declaration on the chosen path.
    pub(super) fn attach_search_path(&self) -> Cow<'_, [String]> {
        let packages = self.attached_so_far.packages();
        let inherited = &self.attached_inherited;
        if packages.is_empty() {
            return Cow::Borrowed(inherited);
        }
        if !self.has_mask_only_attach() {
            // Reattaching the identical prefix does not move any package.
            if packages.starts_with(inherited) {
                return Cow::Borrowed(packages);
            }
            return attach_search_path(inherited, packages);
        }
        Cow::Owned(
            self.attached_inherited
                .iter()
                .chain(self.lookup_packages_since(0))
                .cloned()
                .collect(),
        )
    }

    fn has_mask_only_attach(&self) -> bool {
        !self.mask_only_attaches.is_empty() &&
            self.attached_so_far
                .packages_since(0)
                .any(|(_, range)| self.mask_only_attaches.contains(&range))
    }

    pub(super) fn lookup_packages_since(&self, mark: usize) -> impl Iterator<Item = &String> {
        self.attached_so_far
            .packages_since(mark)
            .filter_map(|(package, range)| {
                (!self.mask_only_attaches.contains(&range)).then_some(package)
            })
    }
}

fn attach_search_path<'a>(inherited: &'a [String], so_far: &'a [String]) -> Cow<'a, [String]> {
    if inherited.is_empty() {
        return Cow::Borrowed(so_far);
    }

    let mut path = inherited.to_vec();
    path.extend_from_slice(so_far);
    Cow::Owned(path)
}
