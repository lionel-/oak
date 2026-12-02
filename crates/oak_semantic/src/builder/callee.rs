use std::borrow::Cow;

use aether_syntax::RCall;
use biome_rowan::TextRange;

use super::call_head;
use super::CallHead;
use super::SemanticIndexBuilder;
use crate::effects;
use crate::effects::CalleeOrigin;
use crate::effects::CalleeResolution;
use crate::effects::CalleeUncertainty;
use crate::effects::DroppedAttach;
use crate::effects::FunctionHandlers;
use crate::resolver::ImportsResolver;
use crate::semantic_index::ScopeId;

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Resolve during the scan, not the walk, because bare names depend on
    /// flow-precise bindings and attachments at the call site. Qualified names
    /// bypass those bindings, and the `sourceDir()` idiom overrides the handlers
    /// that name lookup finds.
    ///
    /// Lookup returns uncertainty without emitting diagnostics. Effect handling
    /// and static evaluation each use [`CalleeResolution::ambiguity()`] to
    /// report only uncertainty relevant to the handlers they need.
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
                // handlers apply regardless of which binding the name resolves to.
                match effects::source_dir_idiom(name) {
                    Some(handlers) => CalleeResolution::settled(resolution.origin, Some(*handlers)),
                    None => resolution,
                }
            },

            CallHead::Qualified { package, function } => CalleeResolution::settled(
                CalleeOrigin::Qualified,
                self.resolve_qualified_effects(package, function),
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
    ) -> Option<FunctionHandlers> {
        if !effects::annotates(function) {
            return None;
        }

        self.resolver.resolve_qualified_effects(package, function)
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
        if !effects::annotates(sym) {
            return CalleeResolution::settled(CalleeOrigin::Import, None);
        }

        // Now check imports since the symbol is locally unbound
        let handlers = self.resolve_attached_effects(sym);

        let (uncertainty, masked) = match handlers {
            Some(_) => (
                self.is_lazily_shadowed(sym)
                    .map(|overwrite_range| CalleeUncertainty::LazyShadow { overwrite_range }),
                self.dropped_attach_binds(sym),
            ),
            None => (self.conditional_attach_uncertainty(sym), false),
        };

        CalleeResolution::new(CalleeOrigin::Import, handlers, uncertainty)
            .with_may_be_rebound(masked || self.callee_may_be_rebound(sym))
    }

    /// The handlers of the function `sym` reaches on the scan unit's search
    /// path, ignoring local bindings.
    pub(super) fn resolve_attached_effects(&mut self, sym: &str) -> Option<FunctionHandlers> {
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
    fn resolve_local_effects(&self, _name: &str) -> Option<FunctionHandlers> {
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
    fn is_lazily_shadowed(&self, name: &str) -> Option<TextRange> {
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
                        if let Some(range) = scope.bindings.binding_range(name) {
                            return Some(range);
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
    ) -> Option<TextRange> {
        let mut scope = start;

        while let Some(s) = scope {
            if crossed_lazy {
                if let Some(range) = self.scope_binding_range(s, name) {
                    return Some(range);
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
    /// consumer can report the most recent candidate with the handler it needs.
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
                let handlers = self
                    .resolver
                    .resolve_effects(sym, std::slice::from_ref(&package))?;
                Some(DroppedAttach {
                    package,
                    attach_range,
                    handlers,
                })
            })
            .collect();

        (!candidates.is_empty()).then_some(CalleeUncertainty::ConditionalAttach(candidates))
    }

    /// Whether a dropped attach may bind `sym` in front of the handlers that
    /// lookup found, as in `if (k) library(pkg); c("a.R")` where `pkg`
    /// exports a `c()` that the registry doesn't annotate. Unlike
    /// `conditional_attach_uncertainty()`, this asks whether the package binds
    /// the name at all, through [`ImportsResolver::binding_package()`]. A
    /// resolver without export data reports no binding, so this check relies
    /// on the resolver knowing package exports.
    fn dropped_attach_binds(&mut self, sym: &str) -> bool {
        self.dropped_attaches().into_iter().any(|(package, _)| {
            let attached = std::slice::from_ref(&package);
            self.resolver.binding_package(sym, attached).as_ref() == Some(&package)
        })
    }

    /// Attaches dropped at a branch or loop join: in `attached_anywhere` but
    /// off the search path. In attach order.
    fn dropped_attaches(&self) -> Vec<(String, TextRange)> {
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

/// The packages seen in a scan unit: what it inherited at its definition point,
/// then the eager linear set. Used for resolution of effect annotations within
/// that scan unit.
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
