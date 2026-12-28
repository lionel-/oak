//! Which scopes a definition belongs to, and how it enters their flow or a body's
//! view of the global frame.

use aether_syntax::AnyRExpression;
use biome_rowan::AstPtr;
use biome_rowan::TextRange;

use crate::effects::AssignBinding;
use crate::effects::EffectSite;
use crate::resolver::ImportsResolver;
use crate::semantic_index::builder::SemanticIndexBuilder;
use crate::semantic_index::Definition;
use crate::semantic_index::DefinitionId;
use crate::semantic_index::DefinitionKind;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::ScopeId;
use crate::semantic_index::SemanticDiagnostic;
use crate::semantic_index::SymbolFlags;
use crate::semantic_index::SymbolId;
use crate::semantic_index::UseKind;
use crate::use_def_map::GlobalView;
use crate::use_def_map::Write;
use crate::use_def_map::WriteTiming;

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    pub(super) fn add_definition(
        &mut self,
        name: &str,
        flags: SymbolFlags,
        kind: DefinitionKind,
        range: TextRange,
    ) {
        self.add_definition_with_coverage(name, flags, kind, range, Some(PathCoverage::Full));
    }

    fn write_timing(&self, owner: ScopeId) -> WriteTiming {
        // Only file-scope writes enter a source suffix. Do not retain
        // nested locals just because their body runs at an unknown time.
        if owner == ScopeId::from(0) &&
            (self.walk.in_delayed_value ||
                self.enclosing_lazy_scope(self.current_scope).is_some())
        {
            WriteTiming::Deferred
        } else {
            WriteTiming::Ordered
        }
    }

    fn add_definition_with_coverage(
        &mut self,
        name: &str,
        flags: SymbolFlags,
        kind: DefinitionKind,
        range: TextRange,
        coverage: Option<PathCoverage>,
    ) -> Option<DefinitionId> {
        let write = Write::Immediate(coverage);
        self.add_definition_in(self.current_scope, name, flags, kind, range, write)
    }

    /// A fully covered import shadows earlier definitions in `owner`, which
    /// can be the file scope even when the call is inside a block.
    pub(super) fn add_definition_in(
        &mut self,
        owner: ScopeId,
        name: &str,
        flags: SymbolFlags,
        kind: DefinitionKind,
        range: TextRange,
        write: Write,
    ) -> Option<DefinitionId> {
        // A scope that doesn't own its bindings routes its definitions to the
        // enclosing owner scope. Only `Nse(Current, Lazy)` (`on_load`) reaches
        // here as such: `Current + Eager` pushes no scope, so it never does.
        // Index-only bindings stay with their syntax, even in a handler whose
        // live writes would normally be routed to an enclosing owner.
        if !self.walk.cursor.dead && !self.scopes[owner].kind.owns_bindings() {
            self.add_definition_to_owner(name, flags, kind, range);
            return None;
        }

        let symbol_id = self.walk.symbol_tables[owner].intern(name, flags);
        let def_id = self.walk.definitions[owner].push(Definition {
            symbol: symbol_id,
            kind,
            range,
        });
        self.walk.use_def_maps[owner].ensure_symbol(symbol_id);
        if self.walk.cursor.dead {
            self.walk.use_def_maps[owner].record_index_only_definition(symbol_id, def_id);
        } else {
            let timing = self.write_timing(owner);
            self.walk.use_def_maps[owner].record_definition(symbol_id, def_id, write, timing);
            // A lazy block runs at an unknown time, so each of its
            // definitions is possible in the caller. An eager block's are
            // recorded when it ends (see
            // `add_possible_caller_exit_definitions()`).
            let scope = &self.scopes[owner];
            if scope.kind.is_lazy() && scope.kind.unidentified_environment() {
                let kind = self.walk.definitions[owner][def_id].kind.clone();
                self.add_possible_caller_definition(owner, name, kind, range, false);
            }
        }
        if let Some(proof) = self.records.independent_skips.get(&range) {
            self.walk.independent_skips.insert((owner, def_id), *proof);
        }
        Some(def_id)
    }

    /// Store the definition in the file scope's arena so enclosing snapshots
    /// can refer to it. Only `body`'s global view holds the import, so reads
    /// in `body` and its nested scopes can reach it without exposing it to
    /// the file's flow, exports or unrelated bodies.
    ///
    /// Don't set `SymbolFlags::IS_BOUND`. This import alone must not make
    /// `scope_binds_anywhere()` report a file binding.
    pub(super) fn add_body_global_import(
        &mut self,
        body: ScopeId,
        name: &str,
        kind: DefinitionKind,
        range: TextRange,
        write: Write,
    ) -> DefinitionId {
        let file = ScopeId::from(0);
        let symbol = self.walk.symbol_tables[file].intern(name, SymbolFlags::empty());
        self.walk.use_def_maps[file].ensure_symbol(symbol);
        let def_id = self.walk.definitions[file].push(Definition {
            symbol,
            kind,
            range,
        });
        self.walk.body_global_imports.push((def_id, body));
        let recorded = self
            .walk
            .global_views
            .get_mut(&body)
            .is_some_and(|view| view.record_definition(symbol, def_id, write));
        stdext::soft_assert!(recorded);
        self.walk.global_projections.notify(body, symbol, def_id);
        def_id
    }

    /// Give `body`, a function body just scanned, a view of the global
    /// frame if its global `source()` calls import names.
    pub(super) fn enter_body_globals(&mut self, body: ScopeId) {
        let Some(sites) = self.scan.body_globals.get(&body) else {
            return;
        };
        // Intern in a stable order, so that the index doesn't depend on
        // the map's iteration order.
        let mut names: Vec<String> = sites.names().cloned().collect();
        names.sort_unstable();
        let file = ScopeId::from(0);
        let mut symbols = Vec::with_capacity(names.len());
        for name in &names {
            let file_symbol = self.walk.symbol_tables[file].intern(name, SymbolFlags::empty());
            self.walk.use_def_maps[file].ensure_symbol(file_symbol);
            let local_symbol = self.walk.symbol_tables[body].intern(name, SymbolFlags::empty());
            self.walk.use_def_maps[body].ensure_symbol(local_symbol);
            symbols.push((file_symbol, local_symbol));
        }
        self.walk
            .global_views
            .insert(body, GlobalView::new(symbols));
    }

    /// Record the definitions that reach the end of `scope`, an eager block
    /// whose environment Oak doesn't identify, as possible definitions of
    /// the frame that calls it (see `add_possible_caller_definition()`). A
    /// definition the block overwrites can't be the frame's after it: in a
    /// frame that binds `x <- 1`, `evalq({ x <- 2; x <- 3 }, e)` leaves `x`
    /// bound to `1` or `3`.
    ///
    /// Pair each block definition with its copy in the caller so
    /// [`OwnerSnapshot::leave_block()`] can select just the definitions
    /// that reached an early return.
    ///
    /// [`OwnerSnapshot::leave_block()`]: super::OwnerSnapshot::leave_block
    pub(super) fn add_possible_caller_exit_definitions(
        &mut self,
        scope: ScopeId,
    ) -> Vec<CallerExit> {
        let use_def_map = &self.walk.use_def_maps[scope];
        let definitions = &self.walk.definitions[scope];
        let exits: Vec<(SymbolId, DefinitionId, String, DefinitionKind, TextRange)> =
            self.walk.symbol_tables[scope]
                .iter()
                .filter(|(_, symbol)| symbol.flags().contains(SymbolFlags::IS_BOUND))
                .flat_map(|(symbol_id, symbol)| {
                    use_def_map
                        .live_definitions(symbol_id)
                        .iter()
                        .map(move |&def_id| {
                            let definition = &definitions[def_id];
                            (
                                symbol_id,
                                def_id,
                                symbol.name().to_string(),
                                definition.kind.clone(),
                                definition.range,
                            )
                        })
                })
                .collect();
        exits
            .into_iter()
            .filter_map(|(symbol, definition, name, kind, range)| {
                let (owner, owner_symbol, owner_definition) =
                    self.add_possible_caller_definition(scope, &name, kind, range, false)?;
                Some(CallerExit {
                    symbol,
                    definition,
                    owner,
                    owner_symbol,
                    owner_definition,
                })
            })
            .collect()
    }

    /// Record a definition made in `scope`, a block whose environment Oak
    /// doesn't identify, as a possible definition of the frame that calls
    /// it, with the same source location, so that navigation in that frame
    /// finds it. For an eager block, the frame's earlier definitions stay
    /// possible too, as for a `<<-` target (see `record_super_definition()`).
    /// A lazy block runs after the frame's code, and a frame that doesn't own
    /// its bindings routes the definition to its owner, so either reaches
    /// only lazy snapshots and final bindings, as in
    /// `add_definition_to_owner()`. `lazy` carries that timing from an inner
    /// block that is itself a possible definition site of `scope`.
    ///
    /// When the frame is itself such a block, the definition is passed on
    /// to its caller in turn: at once if the definition can't reach the
    /// frame's end, which `add_possible_caller_exit_definitions()` reads,
    /// that is when the frame is lazy or the definition is.
    ///
    /// Return the caller's IDs only for a definition that enters its live
    /// state. Lazy definitions don't belong in an early return snapshot.
    fn add_possible_caller_definition(
        &mut self,
        scope: ScopeId,
        name: &str,
        kind: DefinitionKind,
        range: TextRange,
        lazy: bool,
    ) -> Option<(ScopeId, SymbolId, DefinitionId)> {
        let parent = self.scopes[scope].parent?;
        let mut owner = parent;
        while !self.scopes[owner].kind.owns_bindings() {
            owner = self.scopes[owner].parent?;
        }

        let symbol_id = self.walk.symbol_tables[owner].intern(name, SymbolFlags::IS_BOUND);
        let def_id = self.walk.definitions[owner].push(Definition {
            symbol: symbol_id,
            kind: kind.clone(),
            range,
        });
        self.walk.use_def_maps[owner].ensure_symbol(symbol_id);
        let lazy = lazy ||
            owner != parent ||
            (self.scopes[scope].kind.is_nse() && self.scopes[scope].kind.is_lazy());
        if lazy {
            self.walk.use_def_maps[owner].record_lazy_definition(symbol_id, def_id);
        } else {
            let timing = self.write_timing(owner);
            self.walk.use_def_maps[owner].record_super_definition(symbol_id, def_id, timing);
        }

        let reaches_end = !lazy && !self.scopes[owner].kind.is_lazy();
        if self.scopes[owner].kind.unidentified_environment() && !reaches_end {
            self.add_possible_caller_definition(owner, name, kind, range, lazy);
        }
        (!lazy).then_some((owner, symbol_id, def_id))
    }

    /// Route a definition from a `Current + Lazy` scope to the scope that
    /// owns it. That's the nearest ancestor scope which holds its own
    /// definitions. A chain of `Current + Lazy` scopes (e.g. `on_load()` nested
    /// in `on_load()`) is skipped: each one routes to its own owner, so they
    /// all land in the same outer scope.
    fn add_definition_to_owner(
        &mut self,
        name: &str,
        flags: SymbolFlags,
        kind: DefinitionKind,
        range: TextRange,
    ) {
        let Some(owner_scope) = self.enclosing_owner() else {
            stdext::debug_panic!("Current + Lazy scope has no parent");
            return;
        };

        let symbol_id = self.walk.symbol_tables[owner_scope].intern(name, flags);
        let def_id = self.walk.definitions[owner_scope].push(Definition {
            symbol: symbol_id,
            kind,
            range,
        });

        self.walk.use_def_maps[owner_scope].ensure_symbol(symbol_id);

        // `Current + Lazy` handlers run after the owner's eager execution, so
        // their assignments only reach lazy snapshots and `exports()`, not
        // eager uses.
        self.walk.use_def_maps[owner_scope].record_lazy_definition(symbol_id, def_id);
    }

    // Super-assignment is lexically in the current scope but binds in an
    // ancestor. We record the definition in the current scope and append
    // it to the target scope's use-def map (without shadowing prior
    // definitions).
    //
    // R's `<<-` walks up the environment chain from the parent, targeting
    // the first scope where the symbol is already bound. If no binding is
    // found, R assigns in the global environment. If the first binding is
    // locked, the assignment errors instead. `resolve_super_target()`
    // approximates this search using lexical scopes and package bindings.
    pub(super) fn add_super_definition(
        &mut self,
        name: &str,
        kind: DefinitionKind,
        range: TextRange,
    ) {
        // Start the search outside the execution frame because `<<-` skips
        // that frame's bindings. `Current + Lazy` bodies such as `on.exit()`
        // and `on_load()` execute in their owner's frame, not a separate one.
        let frame = if self.scopes[self.current_scope].kind.owns_bindings() {
            self.current_scope
        } else {
            let Some(owner) = self.enclosing_owner() else {
                stdext::debug_panic!("`Current + Lazy` scope has no owner");
                return;
            };
            owner
        };

        if self.walk.cursor.dead {
            let symbol = self.walk.symbol_tables[self.current_scope]
                .intern(name, SymbolFlags::IS_SUPER_BOUND);
            self.walk.definitions[self.current_scope].push(Definition {
                symbol,
                kind,
                range,
            });
            return;
        }

        let Some(start) = self.scopes[frame].parent else {
            // At file scope, the assignment site and global fallback share
            // one definition, carrying both flags. A locked package binding
            // prevents the global assignment, leaving only the site marker.
            let locked = self.super_name_is_locked(name, range);
            let flags = if locked {
                SymbolFlags::IS_SUPER_BOUND
            } else {
                SymbolFlags::IS_SUPER_BOUND.union(SymbolFlags::IS_BOUND)
            };
            let symbol_id = self.walk.symbol_tables[frame].intern(name, flags);
            let def_id = self.walk.definitions[frame].push(Definition {
                symbol: symbol_id,
                kind,
                range,
            });
            let timing = self.write_timing(frame);
            self.walk.use_def_maps[frame].ensure_symbol(symbol_id);
            self.walk.use_def_maps[frame].record_super_definition(symbol_id, def_id, timing);
            return;
        };

        let target_scope = self.resolve_super_target(name, start, range);

        let symbol_id =
            self.walk.symbol_tables[self.current_scope].intern(name, SymbolFlags::IS_SUPER_BOUND);
        self.walk.definitions[self.current_scope].push(Definition {
            symbol: symbol_id,
            kind: kind.clone(),
            range,
        });

        // Keep the assignment-site marker even when a locked package binding
        // prevents the assignment from creating or updating a target.
        let Some(target_scope) = target_scope else {
            return;
        };

        let target_symbol =
            self.walk.symbol_tables[target_scope].intern(name, SymbolFlags::IS_BOUND);
        let target_def_id = self.walk.definitions[target_scope].push(Definition {
            symbol: target_symbol,
            kind,
            range,
        });
        let timing = self.write_timing(target_scope);
        self.walk.use_def_maps[target_scope].ensure_symbol(target_symbol);
        self.walk.use_def_maps[target_scope].record_super_definition(
            target_symbol,
            target_def_id,
            timing,
        );
    }

    pub(super) fn add_assign_definitions(
        &mut self,
        node: &AnyRExpression,
        bindings: Vec<(AssignBinding, Option<PathCoverage>)>,
    ) {
        for (binding, coverage) in bindings {
            // The def's own range is the name token, captured at scan time, so a
            // cursor on the name at the definition site hit-tests to it, the same
            // as a syntactic `<-` binding.
            let name_range = binding.name_expr.text_trimmed_range();
            let name = binding.name_expr.as_ptr().clone();
            self.add_definition_with_coverage(
                &binding.name,
                SymbolFlags::IS_BOUND,
                DefinitionKind::Assign {
                    node: AstPtr::new(node),
                    name,
                    value: binding.value_expr,
                },
                name_range,
                coverage,
            );
        }
    }

    // Use bindings already walked within the same execution unit (the file
    // or one lazy body), so later assignments cannot become targets. Across
    // a lazy boundary, consider bindings anywhere in the ancestor because
    // invocation can follow its later assignments. Report timing dependence
    // when the selected binding has not been walked at the assignment site.
    //
    // With no lexical target, known locked package bindings prevent assignment.
    // Otherwise, the file scope represents R's global fallback.
    fn resolve_super_target(
        &mut self,
        name: &str,
        start: ScopeId,
        range: TextRange,
    ) -> Option<ScopeId> {
        let site_unit = self.enclosing_lazy_scope(self.current_scope);

        let mut target: Option<ScopeId> = None;
        let mut timing_dependent = false;

        for ancestor in self.ancestor_scope_ids(start) {
            let same_unit = self.enclosing_lazy_scope(ancestor) == site_unit;
            let bound = if same_unit {
                self.walked_binding(ancestor, name).is_some()
            } else {
                self.scope_binds_anywhere(ancestor, name)
            };

            if !bound {
                continue;
            }

            timing_dependent = !same_unit && self.walked_binding(ancestor, name).is_none();
            target = Some(ancestor);
            break;
        }

        let Some(target) = target else {
            if self.super_name_is_locked(name, range) {
                return None;
            }
            return Some(ScopeId::from(0));
        };

        if timing_dependent {
            if let Some(binding_range) = self
                .scope_binding_site(target, name, UseKind::Value)
                .and_then(EffectSite::witness)
            {
                self.records
                    .diagnostics
                    .push(SemanticDiagnostic::AmbiguousSuperAssignment {
                        name: name.to_string(),
                        range,
                        binding_range,
                    });
            }
        }
        Some(target)
    }

    /// A locked package target prevents the global fallback and produces a
    /// diagnostic. R locks package and imports environments, so a name whose
    /// first search-path binding comes from a package can't be assigned with
    /// `<<-`. A spurious `None` from the resolver records a global binding
    /// that R never creates, while a spurious package reports a locked-binding
    /// error R never raises.
    ///
    /// The scan recorded the package at the site (`scan_super_binding_package()`),
    /// since by now `attached_so_far` also holds attaches made later in the unit.
    fn super_name_is_locked(&mut self, name: &str, range: TextRange) -> bool {
        let Some(package) = self.records.super_binding_packages.remove(&range) else {
            return false;
        };

        self.records
            .diagnostics
            .push(SemanticDiagnostic::LockedSuperAssignment {
                name: name.to_string(),
                package,
                range,
            });
        true
    }
}

/// The IDs of a definition at block exit and of its possible counterpart
/// in the caller when Oak can't identify the block's environment.
pub(super) struct CallerExit {
    pub(super) symbol: SymbolId,
    pub(super) definition: DefinitionId,
    pub(super) owner: ScopeId,
    pub(super) owner_symbol: SymbolId,
    pub(super) owner_definition: DefinitionId,
}
