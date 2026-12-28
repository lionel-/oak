use std::borrow::Cow;
use std::sync::Arc;

use aether_syntax::RCall;
use biome_rowan::AstSeparatedList;
use oak_core::syntax_ext::strip_parentheses;

use super::call_head;
use super::head::bare_head;
use super::written_names::bare_declarations;
use super::AttachStatus;
use super::CallHead;
use super::FileAttach;
use super::ScanState;
use super::SemanticIndexBuilder;
use crate::declaration::Declaration;
use crate::effects;
use crate::effects::AttachUncertainty;
use crate::effects::AttachWitnesses;
use crate::effects::CalleeOrigin;
use crate::effects::CalleeResolution;
use crate::effects::DroppedAttach;
use crate::effects::EffectSite;
use crate::resolver::AttachBinder;
use crate::resolver::AttachLookup;
use crate::resolver::BinderDeclaration;
use crate::resolver::ImportedEffects;
use crate::resolver::ImportsResolver;
use crate::semantic_index::AttachOccurrence;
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
                        let mut idiom =
                            CalleeResolution::settled(resolution.origin, Some(declaration));
                        idiom.skipped_scope = resolution.skipped_scope;
                        idiom
                    },
                    None => resolution,
                }
            },

            CallHead::Qualified {
                package,
                function,
                access,
            } => {
                let effects = self
                    .resolve_package(function, call, |this| {
                        qualified_effects(&this.resolver, package, function, *access)
                    })
                    .unwrap_or(ImportedEffects::Settled(None));
                CalleeResolution::imported(
                    CalleeOrigin::Qualified,
                    function,
                    effects,
                    self.resolver.declarations(),
                    None,
                )
            },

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
            // Oak has no declaration for a local function. If the lookup finds
            // one known literal, the call can still have effects, because
            // `local_function` lets `evaluate_helper()` scan the literal's body
            // at the call.
            //
            // TODO(nse, annotations): Resolve effects declare()'d on local functions.
            let mut resolution = CalleeResolution::settled(CalleeOrigin::Local, None);
            // Reaching a known helper past a skipped non-function relies on
            // the lookups that produced that non-function. An entry
            // consumes them (see `consume_entry_skip()`).
            if local.function.is_some() {
                resolution.skip_producers = local.producers;
            }
            resolution.local_function = local.function;
            resolution.skipped_scope = local.skipped;
            return resolution;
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
        let shadow = if lazy && resolution.selected_declaration().is_some() {
            self.is_lazily_shadowed(sym, kind)
        } else {
            None
        };
        resolution.lazy_shadow = shadow.and_then(EffectSite::witness);
        resolution.continuation = CalleeContinuation(local.coverage);
        resolution.skip_producers = local.producers;
        resolution.skipped_scope = local.skipped;
        resolution.local_competitor = local.competitor;
        resolution.evaluation = self.evaluated_lookup(&resolution);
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
            return CalleeResolution::settled(CalleeOrigin::Import, None);
        };
        let lazy_without_handler = lazy && effects.handler().is_none();
        let uncertainty = self.attach_uncertainty(sym, kind, lazy, lazy_without_handler);
        CalleeResolution::imported(
            CalleeOrigin::Import,
            sym,
            effects,
            self.resolver.declarations(),
            uncertainty,
        )
    }

    /// Return a dispute whenever a possible attach can change lookup, even
    /// if no branch can explain it. The suppliers decide the candidates. The
    /// witnesses only explain a difference, so a missing witness never
    /// removes a candidate. With no handler in a lazy body, file sites
    /// outside the current flow can witness too.
    /// `test_conditional_attach_parity` pins lazy lookup to the file-level answers.
    fn attach_uncertainty(
        &mut self,
        sym: &str,
        kind: UseKind,
        lazy: bool,
        lazy_without_handler: bool,
    ) -> Option<AttachUncertainty> {
        let mut isolated = Vec::new();
        let suppliers = self.attach_suppliers(sym, kind, lazy, &mut isolated)?;
        let flow = self.flow_attach_witnesses(sym, kind, lazy_without_handler, &isolated);
        let file = if lazy_without_handler {
            self.file_attach_witnesses(sym, kind, &isolated)
        } else {
            Vec::new()
        };
        Some(AttachUncertainty {
            witnesses: AttachWitnesses { flow, file },
            suppliers,
        })
    }

    /// The functions that possible attaches may supply besides the indexed
    /// one, or `None` if no possible attach can change it. A known function
    /// without a declaration is an ordinary candidate (`None` in the list).
    ///
    /// The order of the sites is not recovered. A site may supply the first
    /// binder it brings in, dependencies included. See [`Self::known_suppliers()`]
    /// for when a later binder may win instead.
    ///
    /// An unconfirmed site may not attach the package it names, so a lookup
    /// of that package does not bound what it supplies. It counts only if
    /// the named package may supply the name. Only then does a reading at
    /// that site that Oak cannot name count, as a supplier Oak cannot
    /// identify.
    ///
    /// `isolated` receives each package's lookup on its own.
    fn attach_suppliers(
        &mut self,
        sym: &str,
        kind: UseKind,
        lazy: bool,
        isolated: &mut Vec<(String, Vec<AttachBinder>)>,
    ) -> Option<Vec<Option<Arc<Declaration>>>> {
        let mut sites: Vec<(String, bool)> = self
            .scan
            .attached_so_far
            .possible_sites()
            .filter(|site| {
                !self.scan.is_noop_attach(site.occurrence) &&
                    !self.scan.attached_on_entry.contains(site)
            })
            .map(|site| {
                let confirmed =
                    self.scan.attach_status(site.occurrence) != Some(AttachStatus::Unconfirmed);
                (site.package.clone(), confirmed)
            })
            .collect();
        if lazy {
            sites.extend(
                self.scan
                    .lazy_file_attaches()
                    .map(|(package, site)| (package.clone(), site.witness().is_some())),
            );
        }
        sites.sort_unstable();
        sites.dedup();
        let mut packages = Vec::new();
        for (package, confirmed) in sites {
            if !self.resolver.attach_may_bind(&package, sym, kind) {
                continue;
            }
            if confirmed {
                packages.push(package);
                continue;
            }
            let named = std::slice::from_ref(&package);
            if !self
                .resolver
                .attach_binders(sym, kind, named)
                .is_some_and(|binders| binders.is_empty())
            {
                return Some(self.resolver.declarations().unidentified_suppliers(sym));
            }
        }
        if packages.is_empty() {
            return None;
        }
        match self.known_suppliers(sym, kind, packages, isolated) {
            Some(suppliers) => (!suppliers.is_empty()).then_some(suppliers),
            None => Some(self.resolver.declarations().unidentified_suppliers(sym)),
        }
    }

    /// Each walk, of a possible site's package or of the chosen path, lists
    /// its binders in lookup order. Its first binder wins, unless another
    /// walk brings in the same package: that attach may come first, so that
    /// this walk leaves the package in place and any of its later binders
    /// may win. The first binder of the chosen path is the indexed callee.
    ///
    /// `None` if a walk cannot list its packages, or if a binder that may
    /// win has no established declaration. A first binder without one does
    /// not establish a winner either, so it cannot stand for the indexed
    /// callee. The walks completed before that stay in `isolated`.
    fn known_suppliers(
        &mut self,
        sym: &str,
        kind: UseKind,
        packages: Vec<String>,
        isolated: &mut Vec<(String, Vec<AttachBinder>)>,
    ) -> Option<Vec<Option<Arc<Declaration>>>> {
        for package in packages {
            let binders =
                self.resolver
                    .attach_binders(sym, kind, std::slice::from_ref(&package))?;
            isolated.push((package, binders));
        }
        if isolated.iter().all(|(_, binders)| binders.is_empty()) {
            return Some(Vec::new());
        }
        let path = self.scan.attach_search_path();
        let chosen = self.resolver.attach_binders(sym, kind, &path)?;
        let walks: Vec<&[AttachBinder]> = isolated
            .iter()
            .map(|(_, binders)| binders.as_slice())
            .chain([chosen.as_slice()])
            .collect();
        let mut suppliers = Vec::new();
        for (index, walk) in walks.iter().enumerate() {
            let Some(first) = walk.first() else {
                continue;
            };
            let preempted = walks.iter().enumerate().any(|(other, binders)| {
                other != index && binders.iter().any(|binder| binder.package == first.package)
            });
            let on_chosen_path = index == isolated.len();
            let may_win = if preempted { walk.len() } else { 1 };
            for (position, binder) in walk.iter().take(may_win).enumerate() {
                let declaration = match &binder.declaration {
                    BinderDeclaration::Unsettled => return None,
                    BinderDeclaration::Ordinary => None,
                    BinderDeclaration::Declared(declaration) => Some(Arc::clone(declaration)),
                };
                if !(on_chosen_path && position == 0) {
                    suppliers.push(declaration);
                }
            }
        }
        Some(suppliers)
    }

    /// The alternatives describe direct predecessors only. A loop or an
    /// enclosing unit can leave other sites in the possible set without a
    /// witness here.
    fn flow_attach_witnesses(
        &mut self,
        sym: &str,
        kind: UseKind,
        lazy_without_handler: bool,
        isolated: &[(String, Vec<AttachBinder>)],
    ) -> Vec<DroppedAttach> {
        let attaches = &self.scan.attached_so_far;
        let inherited = &self.scan.attached_inherited;
        attaches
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
                // A path of one package is that package's own walk.
                let lookup = match &path[..] {
                    [package] => isolated_lookup(isolated, package),
                    _ => None,
                };
                let AttachLookup::Supplier { site, declaration } = lookup
                    .unwrap_or_else(|| self.resolver.attach_lookup(sym, kind, &path, start..end))
                else {
                    return None;
                };
                let direct = site.checked_sub(start).and_then(|index| sites.get(index));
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
            .collect()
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
    /// The index records a function lookup at an argument, so the head of a
    /// call whose declarations look a function up needs the search whatever
    /// the arguments spell. `Get` lookups stay gated.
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
        let skips_lookups = || match call {
            Some(call) => !table.publishes_argument_lookups(name) && !self.spells_writer(call),
            None => true,
        };
        if !table.declares(name) || (table.only_argument_lookups(name) && skips_lookups()) {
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
                |value| match bare_head(&strip_parentheses(value), UseKind::Function) {
                    CallHead::Bare { name, .. } => bare_declarations(&self.resolver, &name)
                        .any(|declaration| declaration.may_write_through_reexport_or_mask()),
                    CallHead::Undecodable => true,
                    CallHead::Dynamic | CallHead::Qualified { .. } => false,
                },
            )
    }

    /// An enclosing scope can bind `name` after a lazy body is defined
    /// but before it runs. The scan checks for this shadow when the
    /// selected candidate has a declaration
    /// ([`CalleeResolution::selected_declaration()`]).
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
    ///
    /// A global `source()` in a function body imports into the global frame,
    /// not the body's own, but a function defined in the body can run after
    /// it. So after the body's own bindings, check the names its global
    /// imports bind (`body_globals`). They don't shadow anything for code
    /// outside the body.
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
                let global_import = self
                    .scan
                    .body_globals
                    .get(&s)
                    .and_then(|sites| sites.site(name, kind));
                if let Some(site) = global_import {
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

    /// File-wide witnesses explain a missing handler when no witness in this
    /// unit does. Probe each separately, most recent first, without assuming
    /// a runtime order across units. A package's lookup in `isolated` is the
    /// same walk, so its first binder is reused.
    fn file_attach_witnesses(
        &mut self,
        sym: &str,
        kind: UseKind,
        isolated: &[(String, Vec<AttachBinder>)],
    ) -> Vec<DroppedAttach> {
        let mut witnesses = Vec::new();
        for attach in self.scan.dropped_attaches().rev() {
            let package = &attach.package;
            let Some(attach_range) = attach.site.witness() else {
                continue;
            };
            if self.scan.is_noop_attach(attach.occurrence) {
                continue;
            }
            if self.scan.attached_so_far.is_local_mask(attach.occurrence) {
                // The flow pass already accounts for this site.
                continue;
            }
            // A lookup on the whole path could fall through to base. Only
            // this attach or one of its dependencies can witness the change.
            // The first binder needs no proof about the later ones.
            let lookup = match isolated_lookup(isolated, package) {
                Some(lookup) => lookup,
                None if !self.resolver.attach_may_bind(package, sym, kind) => continue,
                None => self
                    .resolver
                    .attach_lookup(sym, kind, std::slice::from_ref(package), 0..1),
            };
            if let AttachLookup::Supplier {
                declaration: Some(declaration),
                ..
            } = lookup
            {
                witnesses.push(DroppedAttach {
                    package: package.clone(),
                    attach_range,
                    declaration: Some(declaration),
                });
            }
        }
        witnesses
    }
}

/// The lookup of `package` attached on its own, if `isolated` holds its
/// walk. Its first binder is the winner.
fn isolated_lookup(
    isolated: &[(String, Vec<AttachBinder>)],
    package: &str,
) -> Option<AttachLookup> {
    let (_, binders) = isolated
        .iter()
        .find(|(looked_up, _)| looked_up == package)?;
    let Some(first) = binders.first() else {
        return Some(AttachLookup::NotSupplier);
    };
    let declaration = match &first.declaration {
        BinderDeclaration::Unsettled => return Some(AttachLookup::Incomplete),
        BinderDeclaration::Ordinary => None,
        BinderDeclaration::Declared(declaration) => Some(Arc::clone(declaration)),
    };
    Some(AttachLookup::Supplier {
        site: 0,
        declaration,
    })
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
    /// deferred hooks whose flow is no longer active. Filtered by name, so
    /// only fit to find witnesses.
    fn dropped_attaches(&self) -> impl DoubleEndedIterator<Item = &FileAttach> {
        self.attached_anywhere.iter().filter(|attach| {
            !self.attached_inherited.contains(&attach.package) &&
                !self
                    .lookup_packages_since(0)
                    .any(|name| *name == attach.package)
        })
    }

    /// File-wide sites that may run before a lazy body and move a package
    /// on its path. This skips packages attached on entry: a later site
    /// cannot move them, and their earlier file sites, including those in
    /// hooks, reach the body as possible sites. It also skips packages that
    /// a file site places on the path. The file's flow owns their other
    /// sites, as possible sites or as sites a join proved equivalent, as
    /// both arms of an `if` can be. A file site can still attach a package
    /// that only the body attaches earlier than the body does.
    fn lazy_file_attaches(&self) -> impl Iterator<Item = (&String, EffectSite)> {
        self.attached_anywhere
            .iter()
            .filter(|attach| {
                !self
                    .attached_on_entry
                    .iter()
                    .any(|entry| entry.package == attach.package) &&
                    (attach.site.witness().is_none() ||
                        (!self.is_noop_attach(attach.occurrence) &&
                            !self.file_order_places(&attach.package)))
            })
            .map(|attach| (&attach.package, attach.site))
    }

    /// Does a file attach with a diagnostic witness place `package` on the
    /// current path? An attach in the lazy body alone doesn't count, since
    /// a file attach may run first.
    fn file_order_places(&self, package: &str) -> bool {
        self.attached_so_far
            .packages_since(0)
            .any(|(chosen, occurrence)| {
                chosen == package &&
                    self.attached_anywhere.iter().any(|attach| {
                        attach.occurrence == occurrence && attach.site.witness().is_some()
                    })
            })
    }

    fn is_noop_attach(&self, occurrence: AttachOccurrence) -> bool {
        self.attach_status(occurrence) == Some(AttachStatus::Noop)
    }

    fn attach_status(&self, occurrence: AttachOccurrence) -> Option<AttachStatus> {
        self.attach_status.get(&occurrence).copied()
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
                .any(|(_, occurrence)| self.mask_only_attaches.contains(&occurrence))
    }

    pub(super) fn lookup_packages_since(&self, mark: usize) -> impl Iterator<Item = &String> {
        self.attached_so_far
            .packages_since(mark)
            .filter(|(_, occurrence)| !self.mask_only_attaches.contains(occurrence))
            .map(|(package, _)| package)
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
