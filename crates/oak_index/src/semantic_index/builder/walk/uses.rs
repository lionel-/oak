//! Records uses, the enclosing bindings each may read and the scope a call head
//! skipped.

use biome_rowan::TextRange;
use oak_index_vec::Idx;
use smallvec::SmallVec;

use crate::resolver::ImportsResolver;
use crate::semantic_index::builder::records::PublishedLookup;
use crate::semantic_index::builder::scan::WrittenScope;
use crate::semantic_index::builder::SemanticIndexBuilder;
use crate::semantic_index::EnclosingSnapshotId;
use crate::semantic_index::EnclosingSnapshotKey;
use crate::semantic_index::ScopeId;
use crate::semantic_index::ScopedUseId;
use crate::semantic_index::SymbolFlags;
use crate::semantic_index::SymbolId;
use crate::semantic_index::Use;
use crate::semantic_index::UseId;
use crate::semantic_index::UseKind;
use crate::semantic_index::UseRole;

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Only the call head's own scope and its ancestors can supply the
    /// binding the scan skipped. Record a skip only if the written scope
    /// matches one of them.
    pub(super) fn publish_skipped_scope(&mut self, range: TextRange, head: ScopedUseId) {
        let Some(&skipped) = self.scan.skipped_heads.get(&range) else {
            return;
        };
        let scope = self.ancestor_scope_ids(head.scope).find(|&scope| {
            let scope = &self.scopes[scope];
            WrittenScope::of(scope.kind, scope.range) == skipped
        });
        let Some(scope) = scope else {
            return;
        };
        self.walk
            .observed_skips
            .push(((head.scope, head.use_id), scope));
    }

    pub(super) fn add_use(&mut self, name: &str, range: TextRange, kind: UseKind) -> ScopedUseId {
        self.add_use_with_role(name, range, kind, UseRole::Expression)
    }

    /// The only writer of lookup uses, which are function lookups. A lookup
    /// follows the value read at the same site, if any, directly:
    /// `SemanticIndex::occurrence_at()` pairs them. At most one lookup is
    /// recorded per site.
    pub(super) fn add_argument_lookup(&mut self, lookup: &PublishedLookup) {
        let uses = &self.walk.uses[self.current_scope];
        if let Some(previous) = uses
            .len()
            .checked_sub(1)
            .and_then(|last| uses.get(UseId::new(last)))
        {
            stdext::soft_assert!(previous.range != lookup.site || previous.is_expression());
        }
        self.add_use_with_role(
            &lookup.name,
            lookup.site,
            UseKind::Function,
            UseRole::Lookup {
                possible: lookup.possible,
            },
        );
    }

    fn add_use_with_role(
        &mut self,
        name: &str,
        range: TextRange,
        kind: UseKind,
        role: UseRole,
    ) -> ScopedUseId {
        let symbol_id =
            self.walk.symbol_tables[self.current_scope].intern(name, SymbolFlags::IS_USED);
        let use_id = self.walk.uses[self.current_scope].push(Use {
            kind,
            role,
            symbol: symbol_id,
            range,
        });
        self.walk.use_def_maps[self.current_scope].ensure_symbol(symbol_id);
        self.walk.use_def_maps[self.current_scope].record_use(symbol_id, use_id);

        // A definitely bound local can still be skipped in callee position.
        if kind == UseKind::Function ||
            self.walk.use_def_maps[self.current_scope].is_may_be_unbound(symbol_id)
        {
            self.register_enclosing_snapshot(name, symbol_id, use_id, kind);
        }
        ScopedUseId {
            scope: self.current_scope,
            use_id,
        }
    }

    fn register_enclosing_snapshot(
        &mut self,
        name: &str,
        nested_symbol: SymbolId,
        use_id: UseId,
        kind: UseKind,
    ) {
        // We're looking for a parent definition for this scope's free variable
        // so start from parent
        let Some(mut current_scope) = self.scopes[self.current_scope].parent else {
            return;
        };

        // Eager vs lazy snapshot for this free variable. Eager snapshots are
        // precise, lazy ones over-approximate. For instance in:
        //
        // ```
        // x <- 1
        // local({ x })
        // x <- 2
        // ```
        //
        // The eager body in `local()` captures `x <- 1` but not `x <- 2`. If
        // the body was inside a lazy context like `function()` instead, the use
        // of `x` could run at any time and we'd fall back to the accumulated
        // union `{1, 2}`, which is an over-approximation.
        //
        // A precise enclosing snapshot requires eagerness throughout, which we
        // track with `all_eager`.
        let mut all_eager = !self.scopes[self.current_scope].kind.is_lazy();

        // Register every binding ancestor. `scope_binds_anywhere()` cannot
        // distinguish conditional bindings, and lazy ancestors can gain
        // definitions after this walk. The query applies the stopping rule to
        // this innermost-first chain once boundness is known.
        let mut chain: SmallVec<[(ScopeId, EnclosingSnapshotId); 1]> = SmallVec::new();

        loop {
            let index_only = self.walk.cursor.dead &&
                self.walk.symbol_tables[current_scope]
                    .id(name)
                    .is_some_and(|id| {
                        self.walk.use_def_maps[current_scope].has_index_only_definition(id)
                    });
            let layers = if current_scope == ScopeId::from(0) {
                self.global_layers(name, kind)
            } else {
                SmallVec::new()
            };
            if !layers.is_empty() {
                // Each use takes its own target, since the views overlaying
                // it differ from one point of a body to the next.
                let file_symbol =
                    self.walk.symbol_tables[current_scope].intern(name, SymbolFlags::empty());
                self.walk.use_def_maps[current_scope].ensure_symbol(file_symbol);
                let target =
                    self.walk.use_def_maps[current_scope].register_lazy_snapshot(file_symbol);
                self.walk.global_projections.add_target(target, layers);
                chain.push((current_scope, target));
            } else if index_only || self.scope_binds_anywhere(current_scope, name) {
                // Intern with empty flags: we just need a stable `SymbolId` for
                // the lookup key. If the symbol was found via its `IS_BOUND`
                // flag, it already exists. If found via pre-scan only, the later
                // `add_definition()` call during the full walk will set `IS_BOUND`.
                let enclosing_symbol_id =
                    self.walk.symbol_tables[current_scope].intern(name, SymbolFlags::empty());
                self.walk.use_def_maps[current_scope].ensure_symbol(enclosing_symbol_id);

                let entry = if all_eager || self.walk.cursor.dead {
                    // Eager: a fresh point-in-time snapshot per use, no dedup and
                    // no watcher. Two uses at different points in the body can
                    // capture different enclosing states (e.g. either side of a
                    // `<<-`), so they can't share.
                    let snapshot_id = self.walk.use_def_maps[current_scope]
                        .register_eager_snapshot(enclosing_symbol_id);
                    (current_scope, snapshot_id)
                } else {
                    // Lazy uses share a growing snapshot per binding ancestor.
                    // Key it by `(use scope, nested symbol, ancestor scope)`.
                    let dedup_key = (self.current_scope, nested_symbol, current_scope);

                    let snapshot_id =
                        if let Some(&snapshot_id) = self.walk.lazy_snapshots.get(&dedup_key) {
                            snapshot_id
                        } else {
                            let snapshot_id = self.walk.use_def_maps[current_scope]
                                .register_lazy_snapshot(enclosing_symbol_id);
                            self.walk.lazy_snapshots.insert(dedup_key, snapshot_id);
                            snapshot_id
                        };
                    (current_scope, snapshot_id)
                };

                chain.push(entry);
            }

            if self.scopes[current_scope].kind.is_lazy() {
                all_eager = false;
            }

            let Some(parent) = self.scopes[current_scope].parent else {
                break;
            };
            current_scope = parent;
        }

        // Omit empty chains so no entry continues to signal cross-file resolution.
        if !chain.is_empty() {
            let use_key = EnclosingSnapshotKey {
                nested_scope: self.current_scope,
                nested_use: use_id,
            };
            self.walk.enclosing_snapshots.insert(use_key, chain);
        }
    }

    /// Snapshots of the global views a lookup of `name` from the current
    /// scope passes through on its way to the file scope, innermost body
    /// first (see `GlobalProjections`).
    ///
    /// Use the innermost lazy body's view at the lookup. A value read there
    /// takes the fallback because it reaches the global frame only on paths
    /// without a local binding. The lookup may run after later writes in an
    /// outer body, so snapshots of outer views keep those writes too.
    fn global_layers(&mut self, name: &str, kind: UseKind) -> SmallVec<[usize; 1]> {
        let mut layers = SmallVec::new();
        if self.walk.global_views.is_empty() || self.walk.cursor.dead {
            return layers;
        }
        let Some(file_symbol) = self.walk.symbol_tables[ScopeId::from(0)].id(name) else {
            return layers;
        };
        let unit = self.enclosing_lazy_scope(self.current_scope);
        let bodies: SmallVec<[ScopeId; 2]> = self
            .ancestor_scope_ids(self.current_scope)
            .filter(|scope| self.walk.global_views.contains_key(scope))
            .collect();
        for body in bodies {
            let Some(view) = self.walk.global_views.get(&body) else {
                continue;
            };
            let own = Some(body) == unit;
            let value_read = own && kind == UseKind::Value;
            if let Some(id) =
                self.walk
                    .global_projections
                    .snapshot(body, view, file_symbol, value_read, !own)
            {
                layers.push(id);
            }
        }
        layers
    }
}
