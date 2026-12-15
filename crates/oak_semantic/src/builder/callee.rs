use std::borrow::Cow;
use std::sync::Arc;

use aether_syntax::RCall;

use super::call_head;
use super::scan::EffectSite;
use super::CallHead;
use super::SemanticIndexBuilder;
use crate::declaration::Declaration;
use crate::effects;
use crate::effects::CalleeOrigin;
use crate::effects::CalleeResolution;
use crate::effects::CalleeUncertainty;
use crate::effects::DroppedAttach;
use crate::resolver::AttachLookup;
use crate::resolver::ImportsResolver;
use crate::semantic_index::NamespaceAccessKind;
use crate::semantic_index::ScopeId;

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
        self.resolve_head(&call_head(call))
    }

    /// Resolve a function named `head` as [`resolve_callee()`] resolves a
    /// callee, whether `head` comes from a call or names a function passed
    /// as a value.
    ///
    /// [`resolve_callee()`]: Self::resolve_callee
    pub(super) fn resolve_head(&mut self, head: &CallHead) -> CalleeResolution {
        match head {
            CallHead::Bare(name) => {
                let resolution = self.resolve_symbol(name);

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
            } => CalleeResolution::settled(
                CalleeOrigin::Qualified,
                self.resolve_qualified_effects(package, function, *access),
            ),

            CallHead::Undecodable | CallHead::Dynamic => {
                CalleeResolution::settled(CalleeOrigin::Dynamic, None)
            },
        }
    }

    fn resolve_qualified_effects(
        &mut self,
        package: &str,
        function: &str,
        access: NamespaceAccessKind,
    ) -> Option<Arc<Declaration>> {
        if !self.resolver.declarations().annotates(function) {
            return None;
        }

        match access {
            NamespaceAccessKind::Export => {
                self.resolver.resolve_qualified_effects(package, function)
            },
            NamespaceAccessKind::Internal => {
                self.resolver.resolve_internal_effects(package, function)
            },
        }
    }

    /// Local bindings take precedence over both dropped attaches and lazy
    /// ancestor bindings. Calls and binding operators share this lookup.
    pub(super) fn resolve_symbol(&mut self, sym: &str) -> CalleeResolution {
        // First check for a local definition (which in the future may
        // carry declared effects that we resolve here).
        if self.scan.bound_so_far.is_bound(sym) {
            return CalleeResolution::settled(CalleeOrigin::Local, self.resolve_local_effects(sym));
        }

        // Bail early if it is known that no package annotates this name
        // with effects. This speeds up the common case of no known annotations.
        if !self.resolver.declarations().annotates(sym) {
            return CalleeResolution::settled(CalleeOrigin::Import, None);
        }

        // Now check imports since the symbol is locally unbound
        let declaration = self.resolve_attached_effects(sym);

        if self.in_eager_attach_flow() {
            let uncertainty = self.eager_attach_uncertainty(sym);
            let masked = uncertainty.is_some();
            return CalleeResolution::new(CalleeOrigin::Import, declaration, uncertainty)
                .with_may_be_rebound(masked || self.callee_may_be_rebound(sym));
        }

        let (uncertainty, masked) = match declaration {
            Some(_) => {
                let shadow = self.is_lazily_shadowed(sym);
                let uncertainty = shadow
                    .and_then(EffectSite::witness)
                    .map(|overwrite_range| CalleeUncertainty::LazyShadow { overwrite_range });
                (
                    uncertainty,
                    matches!(shadow, Some(EffectSite::Unconfirmed)) ||
                        self.dropped_attach_binds(sym),
                )
            },
            None => (self.conditional_attach_uncertainty(sym), false),
        };

        CalleeResolution::new(CalleeOrigin::Import, declaration, uncertainty)
            .with_may_be_rebound(masked || self.callee_may_be_rebound(sym))
    }

    /// One possible attach is enough to veto exactness, even if it is in
    /// the chosen path at another position. A diagnostic needs more: the
    /// package must actually supply the name in a realizable attach order.
    fn eager_attach_uncertainty(&mut self, sym: &str) -> Option<CalleeUncertainty> {
        let attaches = &self.scan.attached_so_far;
        if !attaches
            .candidates()
            .any(|(pkg, _)| self.resolver.attach_may_bind(pkg, sym))
        {
            return None;
        }
        let alternatives = attaches
            .alternatives(sym)
            .filter_map(|(path, start, sites, single_insertion)| {
                // A single extra first attach can make a later reattach a
                // no-op. Then the winner is in the common suffix, but the
                // optional site is what changed its precedence.
                let end = if single_insertion {
                    path.len()
                } else {
                    start + sites.len()
                };
                let AttachLookup::Supplier { site, declaration } =
                    self.resolver.attach_lookup(sym, &path, start..end)
                else {
                    return None;
                };
                let attach = if let Some(attach) = sites.get(site.checked_sub(start)?) {
                    attach
                } else if single_insertion &&
                    matches!(
                        self.resolver
                            .attach_lookup(sym, attaches.packages(), 0..attaches.len()),
                        AttachLookup::Supplier { .. }
                    )
                {
                    &sites[0]
                } else {
                    return None;
                };
                Some(DroppedAttach {
                    package: attach.package.clone(),
                    attach_range: attach.range,
                    declaration,
                })
            })
            .collect();
        Some(CalleeUncertainty::EagerAttach(alternatives))
    }

    /// The declaration of the function `sym` reaches on the scan unit's
    /// search path, ignoring local bindings.
    pub(super) fn resolve_attached_effects(&mut self, sym: &str) -> Option<Arc<Declaration>> {
        let attached = attach_search_path(
            &self.scan.attached_inherited,
            self.scan.attached_so_far.packages(),
        );
        self.resolver.resolve_effects(sym, &attached)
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

    /// Detect ambiguities caused by laziness.
    ///
    /// We've recognized an effect for `name` (NSE scope or attach) because it
    /// was locally unbound at the current flow cursor and eager-flow resolution
    /// found an effect. If we're in a lazy context, that decision could be
    /// wrong: an enclosing scope may bind `name` with a timing we can't pin
    /// down, either a later assignment, or one from another deferred body that
    /// could run before or after us. We detect this ambiguity here so it can be
    /// linted.
    ///
    /// Returns the site of the shadowing binding.
    fn is_lazily_shadowed(&self, name: &str) -> Option<EffectSite> {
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
                        if let Some(site) = scope.bindings.site(name) {
                            return Some(site);
                        }
                    }
                    if scope.kind.is_lazy() {
                        crossed_lazy = true;
                    }
                }

                self.lazy_shadow_in_arena(name, Some(self.current_scope), crossed_lazy)
            },

            // No frames: the body is `current_scope` itself (a function or
            // other lazy context like `reactive()`, scanned at walk time), so
            // its ancestors start at its parent.
            None => self.lazy_shadow_in_arena(
                name,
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
        start: Option<ScopeId>,
        mut crossed_lazy: bool,
    ) -> Option<EffectSite> {
        let mut scope = start;

        while let Some(s) = scope {
            if crossed_lazy {
                if let Some(site) = self.scope_binding_site(s, name) {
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

    /// Probe dropped attaches independently, in reverse attach order, so each
    /// consumer can report the most recent candidate with the declaration it
    /// needs.
    /// This does not reconstruct the runtime search path.
    ///
    /// The probe sees only attaches reachable from the callee's scan. Attaches
    /// in sibling lazy bodies are not in that set, even if those bodies could
    /// run before the callee.
    fn conditional_attach_uncertainty(&mut self, sym: &str) -> Option<CalleeUncertainty> {
        let candidates: Vec<DroppedAttach> = self
            .dropped_attaches()
            .into_iter()
            .rev()
            .filter_map(|(package, attach_range)| {
                let attach_range = attach_range.witness()?;
                let declaration = self
                    .resolver
                    .resolve_effects(sym, std::slice::from_ref(&package))?;
                Some(DroppedAttach {
                    package,
                    attach_range,
                    declaration: Some(declaration),
                })
            })
            .collect();

        (!candidates.is_empty()).then_some(CalleeUncertainty::ConditionalAttach(candidates))
    }

    /// The chosen declaration is not exact if a possible attach (including
    /// its dependencies) could mask the name. No witness is needed to veto.
    fn dropped_attach_binds(&mut self, sym: &str) -> bool {
        self.dropped_attaches()
            .into_iter()
            .any(|(package, _)| self.resolver.attach_may_bind(&package, sym))
    }

    /// Eager attach candidates absent from the current search path, in attach
    /// order: both dropped branch effects and unconfirmed source effects.
    fn dropped_attaches(&self) -> Vec<(String, EffectSite)> {
        let search_path = attach_search_path(
            &self.scan.attached_inherited,
            self.scan.attached_so_far.packages(),
        );
        self.scan
            .attached_anywhere
            .iter()
            .filter(|(package, _)| !search_path.contains(package))
            .cloned()
            .collect()
    }
}

/// The search path for effect annotations: packages inherited at the unit’s
/// definition point, followed by those still attached at the call site.
///
/// The two halves only differ for a lazy body defined inside a branch that
/// attached: the join dropped that package from `attached_so_far`, and the
/// inherited half is what keeps it reachable.
pub(super) fn attach_search_path<'a>(
    inherited: &'a [String],
    so_far: &'a [String],
) -> Cow<'a, [String]> {
    if inherited.is_empty() {
        return Cow::Borrowed(so_far);
    }

    let mut path = inherited.to_vec();
    path.extend_from_slice(so_far);
    Cow::Owned(path)
}
