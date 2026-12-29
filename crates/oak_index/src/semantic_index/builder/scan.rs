//! The scan pass: NSE decisions, bound-name collection and the values names
//! hold, in flow order, ahead of the walk. See the module docs on [`super`]
//! for the scan/walk split.

use std::rc::Rc;

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRParameterName;
use aether_syntax::RCall;
use aether_syntax::RForStatement;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RIfStatement;
use aether_syntax::RParameters;
use aether_syntax::RStatementList;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
pub(super) use arguments::evaluated_block_arguments;
pub(super) use arguments::ActualValue;
pub(super) use arguments::VisitedOperands;
pub(super) use attaches::AttachStatus;
pub(super) use attaches::FileAttach;
pub(super) use bindings::BindingSites;
use biome_rowan::AstNode;
use biome_rowan::AstNodeList;
use biome_rowan::AstSeparatedList;
use biome_rowan::SyntaxNodeCast;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use biome_rowan::WalkEvent;
pub(super) use calls::ResultUse;
pub(super) use calls::ScanBindings;
pub(super) use flow::BackEdge;
pub(super) use flow::FlowState;
pub(super) use flow::FlowValue;
use flow::FrameBindings;
pub(super) use flow::FrameIds;
use flow::InheritedBindings;
pub(crate) use flow::KnownFunction;
pub(super) use flow::ScanPredecessor;
use flow::TrackedFrame;
pub(crate) use flow::WrittenScope;
use oak_core::syntax_ext::AnyRStatementExt;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RIdentifierExt;
use rustc_hash::FxHashMap;
pub(super) use sources::ScannedSource;
use stdext::ensure_stack;

use super::attaches::PossibleAttaches;
use super::control::Cursor;
use super::control::Evaluation;
use super::control::LoopVisitor;
use super::control::Scan;
use super::effects_resolve::EffectSelection;
use super::head::for_variable_name;
use super::records::Actual;
use super::written_names::frame_writes;
use super::SemanticIndexBuilder;
use crate::effects::EffectSite;
use crate::effects::Lookups;
use crate::effects::StaticValue;
use crate::magrittr::looked_up_pipe;
use crate::name_set::NameSet;
use crate::resolver::ExportFact;
use crate::resolver::ImportsResolver;
use crate::semantic_index::AttachSite;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::ScopeId;
use crate::semantic_index::ScopeKind;
use crate::semantic_index::SymbolFlags;
use crate::value::Value;

mod arguments;
mod attaches;
mod bindings;
mod calls;
mod flow;
mod sources;

// Traversal

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Reset the flow-precise binding state for a fresh scope's scan.
    ///
    /// Seeds it with two things:
    ///
    /// - The names inherited from enclosing scopes, captured when this scope was
    ///   entered (its `BodyScan` snapshot). The parent's own scan was
    ///   seeded the same way, so this is transitively complete: it holds the
    ///   boundness, at this scope's definition point, of every name the scope
    ///   can ask about (see [`InheritedBindings`]).
    /// - The scope's own already-bound names from its symbol table.
    ///
    /// Inherited bindings keep no values because they may be rebound before
    /// the body runs, and the body inherits no vetoes because it runs in its
    /// own frame (see [`InheritedBindings`]). An ancestor’s unordered hooks can rebind callees
    /// before the body runs, so it inherits their uncertainty.
    ///
    /// A function scope's parameters are not in its symbol table yet, because
    /// the walk records them after the scan. `scan_parameter_defaults()` seeds
    /// the formals instead.
    pub(super) fn begin_scan(&mut self) {
        let frame = self.scan.frames.fresh();
        self.scan.cursor = Cursor::default();
        self.scan.cursor.dead = self.walk.cursor.dead;
        let range = self.scopes[self.current_scope].range;
        let written = WrittenScope::of(self.scopes[self.current_scope].kind, range);
        self.scan.attach_entry = self.scan.attached_so_far.len();
        self.scan.visit = Visit::unit();
        self.scan.write_summaries.clear();

        // Each lazy body is scanned once, so its entry can be consumed.
        match self.records.body_scans.remove(&range) {
            // The file scope has no entry: nothing is inherited, so start clean.
            None => {
                self.scan.bound_so_far.clear(frame, written);
                self.scan.attached_inherited.clear();
                self.scan.attached_on_entry.clear();
            },
            Some(BodyScan {
                seed,
                attached_inherited,
                attached_on_entry,
                possible,
            }) => {
                self.scan
                    .attached_so_far
                    .inherit_on_entry(possible.as_ref());
                self.scan.bound_so_far = FlowState::from_seed(seed, frame, Some(written));
                self.scan.attached_inherited = attached_inherited;
                self.scan.attached_on_entry = attached_on_entry;
            },
        }

        for (_id, symbol) in self.walk.symbol_tables[self.current_scope].iter() {
            if symbol.flags().contains(SymbolFlags::IS_BOUND) {
                self.scan.bound_so_far.bind(
                    TrackedFrame::Current,
                    symbol.name().to_string(),
                    FlowValue::unknown(),
                    EffectSite::Unconfirmed,
                );
            }
        }

        let mut ancestor = self.scopes[self.current_scope].parent;
        while let Some(scope) = ancestor {
            if self.scan.frames_with_unordered_hooks.contains(&scope) {
                self.scan.bound_so_far.mark_unordered_hooks();
                break;
            }
            ancestor = self.scopes[scope].parent;
        }
    }

    /// Preserve the hook-order uncertainty for lazy descendants to inherit in
    /// `begin_scan()`. Drain deferred bodies first so their ordering is known.
    pub(super) fn end_scan(&mut self) {
        for site in self.scan.hook_masks.drain() {
            self.scan.attached_so_far.include(site);
        }
        if self.scan.bound_so_far.has_unordered_hooks() {
            self.scan
                .frames_with_unordered_hooks
                .insert(self.current_scope);
        }
    }

    /// Save the top-level write summary, final values and vetoes in
    /// `ScanState::file_exit` for `sourced_report()`. Writes are collected
    /// as for a nested region.
    pub(super) fn scan_file(&mut self, list: &RStatementList) {
        self.begin_scan();
        self.scan.write_summaries.push(NameSet::default());
        self.scan_statement_list(list);
        self.scan_deferred_bodies(0);
        let mut writes = self.scan.write_summaries.pop().unwrap_or_default();
        let mut global_writes = std::mem::take(&mut self.scan.global_writes);
        let mut unplaced_writes = std::mem::take(&mut self.scan.unplaced_writes);
        if self.scan.import_dependent_write {
            writes.mark_incomplete();
            global_writes.mark_incomplete();
            unplaced_writes.mark_incomplete();
        }
        self.scan.file_exit = FileExit {
            writes,
            values: if self.scan.import_dependent_write {
                Vec::new()
            } else {
                self.scan.bound_so_far.static_values().collect()
            },
            callees: if self.scan.import_dependent_write {
                FxHashMap::default()
            } else {
                self.scan
                    .bound_so_far
                    .file_callees()
                    .iter()
                    .filter(|(_, binding)| {
                        binding.kind != CalleeKind::Unknown && binding.producers.is_empty()
                    })
                    .map(|(name, binding)| {
                        let requires_global_frame = binding.producers.requires_global_frame();
                        (
                            name.clone(),
                            ExportFact::new(binding.kind, requires_global_frame),
                        )
                    })
                    .collect()
            },
            lazy_targets: self.scan.bound_so_far.lazy_targets().clone(),
            global_writes,
            unplaced_writes,
        };
        self.end_scan();
    }

    pub(super) fn scan_statement_list(&mut self, list: &RStatementList) {
        for statement in list.iter() {
            if let Some(expr) = statement.expression() {
                self.scan_expression(&expr);
            };
        }
    }

    /// Scan for NSE calls, collect the scope's bound names and track the
    /// values they hold, in flow order.
    ///
    /// Runs before the walk of a scope. It decides NSE-ness at each call the
    /// same way the walk's [`is_locally_bound`](Self::is_locally_bound) would,
    /// records the decision in `call_records` for the walk to reuse, and adds
    /// non-skipped definition names to `bound_anywhere`. Along the way it
    /// records the values static evaluation finds for plain assignments in
    /// `bound_so_far`, so effects such as `source(p)` read them, within the
    /// current evaluation order. The bound names must be
    /// complete before the walk descends into any child scope, because a lazy
    /// child body can reference an ancestor def the ancestor's walk hasn't
    /// reached yet.
    ///
    /// A scan unit is the file or a lazy body (function, `Nested + Lazy`,
    /// `Current + Lazy`). Each unit is scanned once. Within a unit the scan
    /// descends through every eager boundary it meets, in flow order:
    ///
    /// - A `Current + Eager` body pushes no scope, so it stays part of this
    ///   scope's direct level and is scanned through transparently.
    /// - A `Nested + Eager` body gets its own frame in `bound_so_far` for
    ///   the duration of the body. Its binding sites stay in `eager_bindings`
    ///   so the walk can install them without rescanning the body.
    /// - A `Current + Lazy` body (`on_load()`) binds into the owner scope but
    ///   runs later, so it is queued and scanned at the end of this unit, once
    ///   the owner's `bound_anywhere` is complete (see `scan_deferred_bodies()`).
    /// - Function and `Nested + Lazy` bodies are their own scan units, scanned
    ///   separately when the walk enters them, because NSE resolution there needs
    ///   the child's own flow context.
    ///
    /// Branch analysis is precise. In `if (c) local <- f else local({ y <- 1
    /// })` the else branch sees an NSE call because `local` is unbound on the
    /// else path, which prevents `y` from leaking into the scope.
    pub(super) fn scan_expression(&mut self, expr: &AnyRExpression) {
        LoopVisitor::<Scan>::visit(self, expr);
    }

    fn scan_expression_inner(&mut self, expr: &AnyRExpression) {
        match expr {
            AnyRExpression::RIdentifier(ident) => {
                self.record_attach_candidates(ident.syntax().text_trimmed_range());
            },

            AnyRExpression::RFunctionDefinition(func) => {
                // A function body is a child scope, scanned when it's entered.
                // Record the names it inherits now so that when we later resolve
                // an NSE callee inside the body, we can check whether one of them
                // shadows it (see `record_enclosing_flow()`).
                self.record_enclosing_flow(func.syntax());
            },

            AnyRExpression::RBracedStatements(braced) => {
                self.scan_statement_list(&braced.statements());
            },

            // `(p <- v)` assigns as `p <- v` does, in whatever position the
            // parentheses stand.
            AnyRExpression::RParenthesizedExpression(paren) => {
                if let Ok(body) = paren.body() {
                    self.scan_expression(&body);
                }
            },

            AnyRExpression::RBinaryExpression(bin) => {
                if bin.is_assignment() {
                    self.scan_assignment(bin);
                } else {
                    // The walk records the operator as a use before either
                    // operand, so an attach in an operand isn't a candidate.
                    if let Some(operator) = looked_up_pipe(bin) {
                        self.record_attach_candidates(operator.text_trimmed_range());
                    }
                    // A binding operator (`x %<>% f()`) binds its left operand.
                    // Scan the operands as uses first, then record the binding,
                    // so a later callee in this scope sees that name shadowed.
                    // Mirrors the value-then-target order of the `is_assignment`
                    // branch.
                    let operands = |this: &mut Self| {
                        if let Ok(lhs) = bin.left() {
                            this.scan_expression(&lhs);
                        }
                        if let Ok(rhs) = bin.right() {
                            this.scan_expression(&rhs);
                        }
                    };
                    if bin.operator().is_ok_and(applies_to_operands) {
                        self.visiting(Visit::operand, operands);
                    } else {
                        self.visiting(Visit::unapplied_operand, operands);
                    }
                    self.scan_operator_assign(bin);
                }
            },

            AnyRExpression::RUnaryExpression(unary)
                if !unary.operator().is_ok_and(applies_to_operands) =>
            {
                self.visiting(Visit::unapplied_operand, |this| {
                    this.scan_descendants(expr.syntax())
                });
            },

            AnyRExpression::RUnaryExpression(_) |
            AnyRExpression::RSubset(_) |
            AnyRExpression::RSubset2(_) |
            AnyRExpression::RExtractExpression(_) => {
                self.visiting(Visit::operand, |this| this.scan_descendants(expr.syntax()));
            },

            AnyRExpression::RCall(call) => {
                ensure_stack(|| self.scan_call(call, ResultUse::Discarded));
            },

            AnyRExpression::RIfStatement(stmt) => {
                self.scan_if(stmt, ResultUse::Discarded);
            },

            _ => {
                self.visiting(Visit::promise, |this| this.scan_descendants(expr.syntax()));
            },
        }
    }

    /// Whether Oak treats this code as running in scan order in the current
    /// frame. This can be at file scope, in a function body or an eager
    /// block frame. A lazy region such as an `on.exit()` hook binds in its
    /// owner's frame but runs at a time the scan does not order with the
    /// owner's statements.
    fn in_ordered_frame(&self) -> bool {
        self.scan.visit.write_timing == EvalTiming::Eager &&
            !self
                .scan
                .open_scopes
                .iter()
                .any(|scope| scope.kind.is_lazy())
    }

    /// Whether Oak treats this code as running when the scan reaches it.
    /// If so, the scan can enter a helper called here and count `<<-` as
    /// a possible write of the helper whose body it is scanning.
    ///
    /// Lazy scopes and delayed values may run later or never. Outside them,
    /// a [`LivePromise`] counts as running at the call even though its writes
    /// are delayed. In `h(1 + g())`, Oak considers the effects of `g()` even
    /// if `h()` never forces its argument.
    pub(super) fn runs_at_scan_point(&self) -> bool {
        let lazy_scope = self
            .scan
            .open_scopes
            .iter()
            .any(|scope| scope.kind.is_lazy());
        let delayed_writes = self.scan.visit.write_timing != EvalTiming::Eager &&
            self.scan.visit.live_promise.is_none();
        !lazy_scope && !delayed_writes && !self.scan.visit.in_delayed_value
    }

    /// Only a function whose defining frame is on the current lookup chain
    /// can be entered. A frame that has ended or is suspended can't supply
    /// the function's free names (see `enter_defining_frame()`).
    pub(super) fn live_literal(&self, function: KnownFunction) -> Option<KnownFunction> {
        self.scan
            .bound_so_far
            .level_of(function.frame)
            .map(|_| function)
    }

    /// Suspend the caller's levels above the defining frame of `function`
    /// until [`Self::resume_caller()`]. Return `None` if that frame isn't
    /// on the lookup chain. The callee must not see the suspended bindings,
    /// vetoes or write summaries, and its lexical writes can't reach them.
    ///
    /// Each `Nested` frame adds one open scope and one write summary, so
    /// the last `levels.len()` entries in both stacks belong to the caller.
    /// An argument evaluated elsewhere adds an extra summary, but its code
    /// is unordered and can't enter a helper. The same restriction applies
    /// to loop conditions and bodies, so no loop back edge can refer to
    /// the levels we suspend.
    pub(super) fn enter_defining_frame(
        &mut self,
        function: KnownFunction,
    ) -> Option<SuspendedCaller> {
        let level = self.scan.bound_so_far.level_of(function.frame)?;
        stdext::soft_assert!(self.scan.back_edges.is_empty());
        let levels = self.scan.bound_so_far.suspend_above(level);
        let scopes_at = self.scan.open_scopes.len().checked_sub(levels.len());
        stdext::soft_assert!(scopes_at.is_some());
        let scopes = self.scan.open_scopes.split_off(scopes_at.unwrap_or(0));
        stdext::soft_assert!(scopes.iter().all(|scope| !scope.kind.is_lazy()));
        let summaries_at = self.scan.write_summaries.len().checked_sub(levels.len());
        stdext::soft_assert!(summaries_at.is_some());
        let summaries = self
            .scan
            .write_summaries
            .split_off(summaries_at.unwrap_or(0));
        self.scan.suspended_writes.push(NameSet::default());
        Some(SuspendedCaller {
            levels,
            scopes,
            summaries,
        })
    }

    /// Restore the caller suspended by [`Self::enter_defining_frame()`]
    /// after leaving the callee's frame.
    ///
    /// An explicit environment can direct a write to a suspended caller,
    /// as in `evalq(p <- v, e)` when `e` is the caller's frame. If the scan
    /// couldn't place the write, it already reached the current level, and
    /// `leave_block()` propagates it to each enclosing live level as the
    /// levels above it end. Only the resumed levels still need the possible
    /// write. Lexical writes such as `<<-` and writes to a known live frame
    /// can't reach the suspended levels.
    pub(super) fn resume_caller(&mut self, caller: SuspendedCaller) {
        let SuspendedCaller {
            mut levels,
            scopes,
            mut summaries,
        } = caller;
        let writes = self.scan.suspended_writes.pop().unwrap_or_default();
        if writes.is_incomplete() {
            for summary in &mut summaries {
                summary.mark_incomplete();
            }
        }
        for name in writes.names() {
            for level in &mut levels {
                Rc::make_mut(level).possible_write(
                    name,
                    CalleeKind::Unknown,
                    EffectSite::Unconfirmed,
                    Lookups::default(),
                );
            }
            for summary in &mut summaries {
                summary.insert(name);
            }
        }
        self.scan.bound_so_far.resume_levels(levels);
        self.scan.open_scopes.extend(scopes);
        self.scan.write_summaries.extend(summaries);
    }

    /// Restore the enclosing [`Visit`] when `scan` returns, without undoing
    /// any writes the scan recorded.
    fn visiting<T>(
        &mut self,
        enter: impl FnOnce(Visit) -> Visit,
        scan: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let outer = self.scan.visit;
        self.scan.visit = enter(outer);
        let result = scan(self);
        self.scan.visit = outer;
        result
    }

    /// The scan treats code at file scope outside lazy regions as running
    /// while the file loads. Only here does it follow `source()` calls back
    /// to this file (see [`SourceContext`]) and record which packages may
    /// be attached at each use. A lazy use can also see later writes in
    /// enclosing scopes.
    ///
    /// [`SourceContext`]: crate::resolver::SourceContext
    pub(super) fn in_eager_attach_flow(&self) -> bool {
        self.current_scope == ScopeId::from(0) &&
            !self
                .scan
                .open_scopes
                .iter()
                .any(|scope| scope.kind.is_lazy())
    }

    fn scan_if(&mut self, stmt: &RIfStatement, target: ResultUse) -> FlowValue {
        if let Ok(condition) = stmt.condition() {
            self.scan_expression(&condition);
        }
        let alternative = stmt.else_clause();
        let omitted = alternative.is_none();
        self.scan_branch(
            stmt.consequence().ok(),
            alternative.and_then(|clause| clause.alternative().ok()),
            omitted,
            stmt.syntax().text_trimmed_range(),
            target,
        )
    }

    fn scan_branch(
        &mut self,
        consequence: Option<AnyRExpression>,
        alternative: Option<AnyRExpression>,
        omitted: bool,
        range: TextRange,
        target: ResultUse,
    ) -> FlowValue {
        let was_dead = self.scan.cursor.dead;
        let entry = LoopVisitor::<Scan>::snapshot(self);
        let watermark = entry.attaches.len();
        let (consequence_end, left_value) = self.scan_conditional(consequence, target);

        let first_dead = std::mem::replace(&mut self.scan.cursor.dead, was_dead);
        let mut first = ScanPredecessor {
            bindings: std::mem::replace(&mut self.scan.bound_so_far, entry.bindings),
            attaches: std::mem::replace(&mut self.scan.attached_so_far, entry.attaches),
        };
        let (alternative_end, right_value) = if target.is_used() && omitted {
            (
                None,
                FlowValue::Static(StaticValue::without_lookups(Value::Null)),
            )
        } else {
            self.scan_conditional(alternative, target)
        };
        if first_dead {
            self.end_attach_effects(first.attaches.split_off(watermark), consequence_end);
            return right_value;
        }
        let value = if self.scan.cursor.dead {
            // Live control returns to the first arm's state. Its lexical attach
            // intervals cannot span the sibling that was indexed in between,
            // so lookup after the `if` can't see these sites as certain.
            // Record them as possible: an eager lookup then still finds the
            // package through its attach candidates, and rename links the
            // uses the package can supply.
            let sites: Vec<AttachSite> = first.attaches.sites_since(watermark).collect();
            for site in &sites {
                first.attaches.include(site.clone());
            }
            self.end_attach_effects(sites, consequence_end);
            left_value
        } else {
            // Both arms fall through. Preserve the existing package-wise join
            // (including its order diagnostic) rather than requiring identical sites.
            let right = std::mem::take(&mut self.scan.attached_so_far);
            self.scan.attached_so_far = right.prefix(watermark);
            self.join_attaches(
                first.attaches.sites_since(watermark).collect(),
                consequence_end,
                right.sites_since(watermark).collect(),
                alternative_end,
                range,
            );
            self.scan.attached_so_far.join_candidates(watermark, [
                (&first.attaches, &first.bindings),
                (&right, &self.scan.bound_so_far),
            ]);
            first.attaches = self.scan.attached_so_far.clone();
            left_value.join(right_value)
        };
        LoopVisitor::<Scan>::join_arm(self, Some(first), range.end());
        value
    }

    fn scan_conditional(
        &mut self,
        region: Option<AnyRExpression>,
        target: ResultUse,
    ) -> (Option<TextSize>, FlowValue) {
        let Some(region) = region else {
            return (None, FlowValue::unknown());
        };
        let end = region.syntax().text_trimmed_range().end();
        let value = if target.is_used() {
            self.scan_result(region, target)
        } else {
            self.scan_expression(&region);
            FlowValue::unknown()
        };
        (Some(end), value)
    }

    /// Walk descendant nodes of `expr`, scanning the outermost
    /// `AnyRExpression` children. The scan analog of
    /// `walk_descendants`.
    fn scan_descendants(&mut self, node: &RSyntaxNode) {
        let mut preorder = node.preorder();
        preorder.next();

        while let Some(event) = preorder.next() {
            let WalkEvent::Enter(node) = event else {
                continue;
            };
            if let Some(expr) = node.cast::<AnyRExpression>() {
                self.scan_expression(&expr);
                preorder.skip_subtree();
            }
        }
    }

    /// Scan the `Current + Lazy` bodies queued since `watermark`, now that the
    /// enclosing unit's `bound_anywhere` is complete. Runs with the owner's
    /// frame context still live (the arena `current_scope`, plus any open eager
    /// frame like a `local()` the `on_load` sits in).
    ///
    /// A body runs when its hook fires, after the owner's code. It establishes
    /// no definite bindings or values for the owner's statements or sibling
    /// hooks. The owner's state is restored after each body, but any names the
    /// body may write lose their tracked values. Those writes also reach the
    /// enclosing region, since an `on.exit()` hook in a `local()` body fires
    /// before `local()` returns.
    ///
    /// A body starts with the boundness of its registration site and the
    /// restrictions of the owner as they stand after all of the owner's code
    /// (see `inherit_restrictions()`). In `on.exit({ p <- "a.R"; x;
    /// source(p) }); delayedAssign("x", p <- "b.R")`, forcing `x` inside the
    /// hook writes `p`, so the owner's later veto on `p` applies.
    ///
    /// Hooks need not run in drain order. `on.exit(add = TRUE, after = FALSE)`
    /// puts a hook first, and an `on_load()` body may register further hooks.
    /// When a batch contains several bodies, or earlier bodies have already
    /// been drained, each body starts with uncertain callee bindings to
    /// account for callees a sibling may rebind. Each body also starts with
    /// the attach sites of the bodies drained before it as possible sites.
    pub(super) fn scan_deferred_bodies(&mut self, watermark: usize) {
        self.scan_deferred_bodies_reaching(watermark, None);
    }

    /// Exit hooks run even when `return()` leaves the enclosing target,
    /// as it can in a disputed `local()` block. The scan saved `forwarded`
    /// before running the hooks, so apply their possible writes and vetoes
    /// to that copy as well as to the owner's state.
    ///
    /// Return whether a live `return()` may leave one of the drained
    /// bodies. In an exit hook, R then replaces the owner's result with
    /// that value. The queue doesn't tell an exit hook from an `on_load()`
    /// body, so a return from either counts.
    pub(super) fn scan_deferred_bodies_reaching(
        &mut self,
        watermark: usize,
        mut forwarded: Option<&mut FlowState>,
    ) -> bool {
        let mut returns = false;
        // Take the queued bodies above `watermark` and scan them by value.
        // Scanning a deferred body can enqueue nested `on_load()` bodies, which
        // push past `watermark` again, so loop until the tail is empty.
        // Splitting the tail off leaves the outer units' entries below
        // `watermark` in place, and drops `deferred_bodies` back to `watermark`
        // once drained.
        let mut drained = 0;
        loop {
            let batch = self.scan.deferred_bodies.split_off(watermark);
            if batch.is_empty() {
                break;
            }
            let several = drained > 0 || batch.len() > 1;
            drained += batch.len();

            for DeferredBody {
                dead,
                body,
                entry:
                    BodyScan {
                        seed,
                        attached_inherited,
                        attached_on_entry,
                        possible,
                    },
                visit,
            } in batch
            {
                // A hook binds in its owner's frame, so its own level takes
                // the owner's identity and written scope.
                let FrameBindings { id, scope, .. } =
                    *self.scan.bound_so_far.frame(TrackedFrame::Current);
                let owner = std::mem::replace(
                    &mut self.scan.bound_so_far,
                    FlowState::from_seed(seed, id, scope),
                );
                let old_attached =
                    std::mem::replace(&mut self.scan.attached_inherited, attached_inherited);
                // An earlier hook's sites are possible here, never definite.
                // They stay out of the owner's eager flow.
                let owner_attaches = self.scan.attached_so_far.enter_lazy();
                for site in &self.scan.hook_masks {
                    self.scan.attached_so_far.include(site.clone());
                }
                self.scan
                    .attached_so_far
                    .inherit_on_entry(possible.as_ref());
                let attached_len = self.scan.attached_so_far.len();
                let old_entry = std::mem::replace(&mut self.scan.attach_entry, attached_len);
                let old_on_entry =
                    std::mem::replace(&mut self.scan.attached_on_entry, attached_on_entry);
                self.scan.bound_so_far.inherit_restrictions(&owner);
                if several {
                    self.scan.bound_so_far.mark_unordered_hooks();
                }
                self.scan.write_summaries.push(NameSet::default());

                self.scan.open_scopes.push(OpenScope {
                    kind: ScopeKind::Nse(EvalEnv::Current, EvalTiming::Lazy),
                    bindings: BindingSites::new(),
                    frame: None,
                });

                // A `return()` ends this hook, not the remaining hooks.
                let end = body.syntax().text_trimmed_range().end();
                self.visiting(
                    |owner| owner.hook(visit),
                    |this| {
                        LoopVisitor::<Scan>::in_region(this, Evaluation::Isolated, &body, |this| {
                            this.scan.cursor.dead = dead;
                            let ((), returned) =
                                LoopVisitor::<Scan>::in_observed_return_target(this, end, |this| {
                                    this.scan_expression(&body)
                                });
                            returns |= returned;
                        })
                    },
                );

                self.scan.open_scopes.pop();
                self.leave_region(owner, forwarded.as_deref_mut());
                // Lazy descendants can run after a hook even if they were
                // defined before its attach. Keep masks for their walk,
                // which includes the walk of the hook's own body. This
                // leaves a gap after `local()`: its `on.exit()` runs on
                // return, but later statements still see the old order.
                let attaches = &mut self.scan.attached_so_far;
                if let Some(masks) = attaches.changed_masks(&owner_attaches) {
                    self.scan.hook_masks.extend(masks.iter().cloned());
                }
                self.scan
                    .hook_masks
                    .extend(attaches.sites_since(attached_len));
                attaches.leave_lazy(owner_attaches);
                self.scan.attached_inherited = old_attached;
                self.scan.attach_entry = old_entry;
                self.scan.attached_on_entry = old_on_entry;
            }
        }
        returns
    }

    pub(super) fn scan_parameter_defaults(&mut self, params: &RParameters) {
        // Every default sees all formals because R binds them into the frame
        // at once, regardless of parameter order. For example, `local()` in
        // `function(b = local(...), local)` does not use base NSE semantics.
        //
        // The scan approximates defaults as forced at function entry, in
        // declaration order. Their bindings and package attachments are visible
        // throughout the body, and their callees resolve before body bindings.
        // R instead forces default promises on first use, possibly in another
        // order or not at all. These differences produce no diagnostic, as
        // asserted by the `test_approximation_` tests in `contrib/base.rs`.
        //
        // Both `bound_so_far` and `bound_anywhere` need the formals for the
        // defaults and body, including frame queries such as `substitute()`.
        // The walk cannot supply them because it runs after the body scan.
        for param in params.items().iter() {
            let Ok(param) = param else { continue };
            let Ok(name) = param.name() else { continue };
            let text = match &name {
                AnyRParameterName::RIdentifier(ident) => Some(ident.name_text()),
                AnyRParameterName::RDots(_) => Some(String::from("...")),
                AnyRParameterName::RDotDotI(ddi) => Some(ddi.syntax().text_trimmed().to_string()),
                AnyRParameterName::RBogusParameterName(_) => None,
            };
            if let Some(text) = text {
                self.record_binding(text, name.syntax().text_trimmed_range(), |_| {
                    FlowValue::unknown()
                });
            }
        }

        // A default may be forced after body assignments. Withhold its reads
        // and veto every name it may write throughout the body.
        //
        // A default may never be forced, so neither `return()` nor an
        // endless `repeat` in the default makes the body unreachable.
        self.visiting(
            |visit| visit.unordered().promise(),
            |this| {
                for param in params.items().iter() {
                    let Ok(param) = param else { continue };
                    let Some(default) = param.default() else {
                        continue;
                    };
                    if let Ok(value) = default.value() {
                        LoopVisitor::<Scan>::in_region(
                            this,
                            Evaluation::PossibleArgument,
                            &value,
                            |this| this.scan_expression(&value),
                        );
                    }
                }
            },
        );
    }

    /// Whether the current evaluation frame binds `name` (see [`scan_scope`]).
    /// For a scope, delegates to [`scope_binds_anywhere`]. For a `local()`
    /// descent body, the names collected into it so far.
    ///
    /// [`scan_scope`]: Self::scan_scope
    /// [`scope_binds_anywhere`]: Self::scope_binds_anywhere
    fn scan_scope_binds(&self, name: &str) -> bool {
        match self.scan_scope() {
            ScanScope::Open(scope) => scope.binds(name),
            ScanScope::Arena(scope) => self.scope_binds_anywhere(scope, name),
        }
    }

    pub(super) fn scan_scope_is_global(&self) -> bool {
        match self.scan_scope() {
            ScanScope::Open(_) => false,
            ScanScope::Arena(scope) => matches!(self.scopes[scope].kind, ScopeKind::File),
        }
    }

    fn scan_scope(&self) -> ScanScope<'_> {
        // The current evaluation scope is the innermost open scope that owns
        // its bindings.
        for scope in self.scan.open_scopes.iter().rev() {
            if scope.kind.owns_bindings() {
                return ScanScope::Open(&scope.bindings);
            }
        }

        // Return the arena's current scope if there is no owning open scope.
        // This arena's scope is always owning because `Current + Lazy` bodies
        // (e.g. `on_load()`) are scanned with their owner set to `current_scope`.
        ScanScope::Arena(self.current_scope)
    }
}

// State management

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Record what a child scope (function body, NSE argument) about to be
    /// created for `body` inherits from its ancestors, to seed the child's
    /// scan in `begin_scan`. Called during the scan, where `bound_so_far` is
    /// the parent's flow-precise state at the child's definition point
    /// (already carrying the parent's own inherited ancestors, so the child
    /// inherits transitively).
    ///
    /// The attaches are captured as the parent's whole search path, so a nested
    /// body inherits a branch-local attach through however many levels of
    /// definition sit between them. Only attaches known to precede the
    /// definition can rule out a mask (see `ScanState::attached_on_entry`).
    fn record_enclosing_flow(&mut self, body: &RSyntaxNode) {
        let entry = self.body_scan(body);
        self.records
            .body_scans
            .insert(body.text_trimmed_range(), entry);
    }

    fn body_scan(&self, body: &RSyntaxNode) -> BodyScan {
        BodyScan {
            seed: self.scan.bound_so_far.body_seed(body),
            attached_inherited: self.scan.attach_search_path().into_owned(),
            // Match `attached_before_here()` without losing occurrence IDs.
            attached_on_entry: self
                .scan
                .attached_on_entry
                .iter()
                .cloned()
                .chain(
                    self.scan
                        .attached_so_far
                        .sites_since(self.scan.attach_entry)
                        .filter(|site| !self.scan.mask_only_attaches.contains(&site.occurrence)),
                )
                .collect(),
            possible: self.scan.attached_so_far.possible(),
        }
    }

    /// Bind `formals` in a fresh frame under the defining frame of
    /// `function`, then scan `body`. Return `None` if the defining frame
    /// isn't on the lookup chain. The body's result joins the values that
    /// reach its return target with the last expression's value on paths
    /// that fall through.
    ///
    /// Like an eager `local()` block with a known environment, the frame
    /// catches returns and runs queued hooks on exit. In `h(g())` or
    /// `1 + g()`, the call to `g()` is part of a live promise, but its
    /// body isn't. The body runs eagerly in its own frame.
    ///
    /// The walk doesn't visit `body` at the call, so it needs no local
    /// binding sites here. `frame` identifies the same frame in the body's
    /// own scan (see [`OpenScope::frame`]).
    pub(super) fn scan_helper_body(
        &mut self,
        function: KnownFunction,
        body: &AnyRExpression,
        frame: TextRange,
        formals: Vec<BoundFormal>,
    ) -> Option<FlowValue> {
        let caller = self.enter_defining_frame(function)?;
        let id = self.scan.frames.fresh();
        self.scan
            .bound_so_far
            .push_frame(true, id, WrittenScope::Function(frame));
        self.scan.write_summaries.push(NameSet::default());
        let watermark = self.scan.deferred_bodies.len();
        self.scan.open_scopes.push(OpenScope {
            kind: ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager),
            bindings: BindingSites::new(),
            frame: Some(frame),
        });
        let result = self.visiting(Visit::helper_body, |this| {
            for BoundFormal { name, site, value } in formals {
                this.record_binding(name, site, |_| value);
            }
            let end = body.syntax().text_trimmed_range().end();
            LoopVisitor::<Scan>::in_region(this, Evaluation::Isolated, body, |this| {
                let result = LoopVisitor::<Scan>::in_return_target(this, end, |this| {
                    this.scan.returned_values = Some(ReturnedValues::default());
                    let tail = this.scan_result(body.clone(), ResultUse::Consumed);
                    let mut returned = this.scan.returned_values.take().unwrap_or_default();
                    if !this.scan.cursor.dead {
                        returned.include(tail);
                    }
                    returned.0.unwrap_or_else(FlowValue::unknown)
                });
                // An exit hook can replace the result with a value the scan
                // doesn't collect. Keep the effects even if the result is unknown.
                if this.scan_deferred_bodies_reaching(watermark, None) {
                    return FlowValue::unknown();
                }
                result
            })
        });
        self.leave_block();
        self.scan.open_scopes.pop();
        self.resume_caller(caller);
        Some(result)
    }
}

/// The range that identifies a call frame of `function`. The walk gives
/// the function scope this range, so `current_frame_identity()` in the
/// body's own scan and a helper evaluation of the body agree on the frame.
pub(super) fn frame_identity(function: &RFunctionDefinition) -> TextRange {
    function.syntax().text_trimmed_range()
}

/// Whether Oak treats the operands as ordinary call arguments, as in
/// `1 + g()` and `` `+`(1, g()) ``.
///
/// `~` captures its operands. A native pipe reaches this check only when
/// [`piped_call()`](oak_core::call::piped_call) returns `None`. The scan
/// then can't tell whether the right side evaluates the input.
fn applies_to_operands(operator: RSyntaxToken) -> bool {
    !matches!(operator.kind(), RSyntaxKind::TILDE | RSyntaxKind::PIPE)
}

/// The file scan unit's state where the file ends (see `scan_file()`).
#[derive(Default)]
pub(super) struct FileExit {
    /// The named targets of top-level writes and whether others may exist.
    pub(super) writes: NameSet,
    /// The names bound on every path that hold a value static evaluation
    /// found exactly, with that value.
    pub(super) values: Vec<(String, StaticValue)>,
    pub(super) callees: FxHashMap<String, ExportFact<CalleeKind>>,
    /// The names a delayed write may assign after the file ends.
    pub(super) lazy_targets: NameSet,
    /// The names the file may write to the global environment through a
    /// call that selects it (see `ScanState::global_writes`).
    pub(super) global_writes: NameSet,
    /// The names a top-level write the scan can't place may assign (see
    /// `ScanState::unplaced_writes`).
    pub(super) unplaced_writes: NameSet,
}

/// How the scan treats the code it is visiting.
/// [`SemanticIndexBuilder::visiting()`] restores the enclosing visit as a
/// whole. Each body constructor names every field so it must say which
/// settings the body inherits.
#[derive(Clone, Copy)]
pub(super) struct Visit {
    order: ScanOrder,
    /// Whether a write can overwrite a later assignment to the same name.
    write_timing: EvalTiming,
    /// In a live argument or operand, delayed writes alone don't rule out
    /// helper entry (see [`SemanticIndexBuilder::runs_at_scan_point()`]).
    live_promise: Option<LivePromise>,
    /// A `source()` in the value of `delayedAssign()` may run later or
    /// never, so its imports can't rule out earlier bindings. Ordinary
    /// arguments affect `write_timing` too, but don't set this flag because
    /// Oak treats unannotated callees as strict.
    in_delayed_value: bool,
    /// The strongest restriction on callee effects inherited from enclosing
    /// eager arguments.
    enclosing_selection: EffectSelection,
}

impl Visit {
    /// A lazy body starts a fresh scan like the file itself. It doesn't
    /// inherit the visit at its definition.
    pub(super) fn unit() -> Self {
        Self {
            order: ScanOrder::AtSite,
            write_timing: EvalTiming::Eager,
            live_promise: None,
            in_delayed_value: false,
            enclosing_selection: EffectSelection::Settled,
        }
    }

    /// Even inside a promise, Oak evaluates the helper body eagerly at the
    /// call. Restrictions on the call's effects still apply to the body.
    fn helper_body(self) -> Self {
        Self {
            order: self.order,
            write_timing: EvalTiming::Eager,
            live_promise: None,
            in_delayed_value: self.in_delayed_value,
            enclosing_selection: self.enclosing_selection,
        }
    }

    /// A hook runs when its owner exits, but the restrictions on scan order,
    /// writes and callee effects at registration still apply.
    fn hook(self, queued: Self) -> Self {
        Self {
            order: queued.order,
            write_timing: queued.write_timing,
            live_promise: self.live_promise,
            in_delayed_value: self.in_delayed_value,
            enclosing_selection: queued.enclosing_selection,
        }
    }

    /// A nested call's eager bodies and `bquote()` holes don't inherit the
    /// enclosing promise's liveness.
    ///
    /// Only disagreement about how callees treat this argument can make
    /// its effects less certain. Disagreement about another argument or
    /// the call's own effects doesn't change how this argument runs.
    fn actual(self, actual: &Actual, selection: EffectSelection) -> Self {
        let enclosing_selection = if actual.uncertain {
            self.enclosing_selection.max(selection)
        } else {
            self.enclosing_selection
        };
        Self {
            live_promise: None,
            enclosing_selection,
            ..self
        }
    }

    fn value(self, delayed: bool) -> Self {
        Self {
            in_delayed_value: self.in_delayed_value || delayed,
            ..self
        }
    }

    fn live(self, live_promise: Option<LivePromise>) -> Self {
        Self {
            live_promise,
            ..self
        }
    }

    /// For editor lookup, Oak indexes a promise where it appears. Even a
    /// [`LivePromise`] can write later. In `f(x <- 1); x <- 2`, R may force
    /// the argument after the second assignment.
    fn promise(self) -> Self {
        Self {
            write_timing: EvalTiming::Lazy,
            ..self
        }
    }

    fn unordered(self) -> Self {
        Self {
            order: ScanOrder::Unordered,
            ..self
        }
    }

    /// For an unannotated operator, scan each operand as a call argument.
    /// Oak can enter `g()` in `1 + g()` just as in `` `+`(1, g()) ``.
    fn operand(self) -> Self {
        let eager = self.write_timing == EvalTiming::Eager;
        self.live(self.live_promise.or(eager.then_some(LivePromise::Operand)))
            .promise()
    }

    /// Oak doesn't enter `g()` in `1 + (y ~ g())` or ``g() |> `[`(_, 1)``
    /// (see [`applies_to_operands()`]). In `h(y ~ g())`, the operands stay part
    /// of the live argument, so Oak can enter `g()` even though R doesn't call
    /// it.
    fn unapplied_operand(self) -> Self {
        self.live(
            self.live_promise
                .filter(|live| matches!(live, LivePromise::Argument)),
        )
        .promise()
    }
}

/// Can a lexical lookup use the bindings at this point in scan order?
/// A repeated loop header, a default forced later, and an unidentified
/// environment cannot. None of those by itself installs an outstanding
/// write.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ScanOrder {
    AtSite,
    Unordered,
}

/// A scope the scan has entered but the walk has not yet allocated in the
/// arena. A `local()` descent, or an `on_load()` body during its deferred scan.
/// Innermost last on the `open_scopes` stack.
///
/// The arena scope doesn't exist yet because the walk allocates scopes in
/// preorder, and allocating one mid-scan would break the `Scope::descendants`
/// invariant. So a scope's names stage here on `bindings` while the scan is
/// inside it, keyed by nothing but stack position.
///
/// `record_binding()` routes a binding to the innermost owning frame so names
/// land on the body that owns them. A `local()` descent finishes by moving its
/// `bindings` into `eager_bindings`, keyed by the body's
/// range, its pre-arena identity until the walk pushes its scope. An `on_load()`
/// body owns no names (they route to the owner), so its frame is discarded.
pub(super) struct OpenScope {
    pub(super) kind: ScopeKind,
    pub(super) bindings: BindingSites,
    /// Only a known fresh frame has an identity. Use the block's range for
    /// a settled eager block and the function definition's range for a
    /// helper, matching its function scope. Use `None` if the block may
    /// share a frame or the scan can't identify it.
    pub(super) frame: Option<TextRange>,
}

/// The part of the scan's state that belongs to a caller an evaluation
/// doesn't enclose, set aside by `enter_defining_frame()`.
pub(super) struct SuspendedCaller {
    levels: Vec<Rc<FrameBindings>>,
    scopes: Vec<OpenScope>,
    summaries: Vec<NameSet>,
}

/// An argument or operand that Oak treats as running at the call site
/// despite its delayed writes. Only a live argument keeps the operands of
/// `~` and of an unplaced `|>` live (see [`Visit::unapplied_operand()`]).
#[derive(Clone, Copy)]
pub(super) enum LivePromise {
    /// An ordinary argument, as in `h({ g() })` (see
    /// [`ResultUse::runs_at_call()`]).
    Argument,
    /// An operator operand outside a live argument, as in `1 + g()`.
    /// In `h(1 + g())`, both operands stay part of the live argument.
    Operand,
}

/// A formal of a helper the scan enters, with the site of its parameter
/// and the value of its actual.
pub(super) struct BoundFormal {
    pub(super) name: String,
    pub(super) site: TextRange,
    pub(super) value: FlowValue,
}

/// Join explicit and declared early returns at the helper's own target.
/// The last expression contributes only on paths that fall through.
#[derive(Default)]
pub(super) struct ReturnedValues(Option<FlowValue>);

impl ReturnedValues {
    fn include(&mut self, value: FlowValue) {
        self.0 = Some(match self.0.take() {
            Some(joined) => joined.join(value),
            None => value,
        });
    }
}

/// Definition-site state for a function, lazy NSE body or deferred hook.
/// The enclosing scan can lose these masks before the body is scanned.
pub(super) struct BodyScan {
    seed: InheritedBindings,
    possible: Option<PossibleAttaches>,
    attached_inherited: Vec<String>,
    attached_on_entry: Vec<AttachSite>,
}

/// A `Current + Lazy` body queued at its call site, scanned once its
/// enclosing scan unit finishes when the lexical environment is fully known.
pub(super) struct DeferredBody {
    dead: bool,
    pub(super) body: AnyRExpression,
    /// Call-site boundness. The drain adds the owner's final restrictions
    /// (see `scan_deferred_bodies()`).
    entry: BodyScan,
    /// [`Visit::hook()`] uses the restrictions in effect when the owner
    /// registered the hook.
    visit: Visit,
}

/// A scope as the scan sees it. A `local()` body scanned inline has no arena
/// scope yet and its bindings are stored on the [`ScanScope`] `open` stack.
/// Every other scope is materialized in the arena. [`scan_scope`] resolves
/// which one is the current evaluation frame.
///
/// [`scan_scope`]: SemanticIndexBuilder::scan_scope
enum ScanScope<'a> {
    Open(&'a BindingSites),
    Arena(ScopeId),
}

impl<R: ImportsResolver> LoopVisitor<Scan> for SemanticIndexBuilder<R> {
    type State = ScanPredecessor;
    type Mark = bool;
    /// A nested function body or evaluated body catches its own returns,
    /// so the values they return don't reach the helper being evaluated.
    type TargetMark = Option<ReturnedValues>;
    fn visit_other(&mut self, expr: &AnyRExpression) {
        self.scan_expression_inner(expr);
    }
    fn visit_piped_call(&mut self, _pipe: &AnyRExpression, call: &RCall) {
        self.scan_call(call, ResultUse::Discarded);
    }
    fn open_return_target(&mut self) -> Option<ReturnedValues> {
        self.scan.returned_values.take()
    }
    fn close_return_target(&mut self, outer: Option<ReturnedValues>) {
        self.scan.returned_values = outer;
    }
    fn cursor(&mut self) -> &mut Cursor<Self::State> {
        &mut self.scan.cursor
    }
    fn record_transfer(&mut self, range: TextRange) {
        self.records.transferring_arguments.insert(range);
    }
    fn snapshot(&self) -> Self::State {
        ScanPredecessor {
            bindings: self.scan.bound_so_far.snapshot(),
            attaches: self.scan.attached_so_far.clone(),
        }
    }
    fn join_returned(&mut self, returned: Option<Self::State>, end: TextSize) {
        match returned {
            Some(returned) if !self.scan.cursor.dead => self.join_returned_attaches(returned, end),
            returned => LoopVisitor::<Scan>::join_arm(self, returned, end),
        }
    }
    fn resume(&mut self, state: Self::State, end: TextSize) {
        let prefix = self.scan.attached_so_far.common_prefix(&state.attaches);
        let dropped = self.scan.attached_so_far.split_off(prefix);
        self.end_attach_effects(dropped, Some(end));
        self.scan.attached_so_far = state.attaches;
        self.scan.bound_so_far = state.bindings;
    }
    fn for_sequence_and_binding(&mut self, stmt: &RForStatement) {
        // The sequence runs once in the enclosing context, before the
        // loop variable is bound.
        if let Ok(sequence) = stmt.sequence() {
            self.scan_expression(&sequence);
        }

        // The for-variable is always bound (R sets it to NULL for empty
        // sequences), so it binds before the body regardless of flow.
        if let Ok(variable) = stmt.variable() {
            if let Some(name) = for_variable_name(&variable) {
                self.record_binding(name, variable.syntax().text_trimmed_range(), |_| {
                    FlowValue::unknown()
                });
            }
        }
    }
    fn enter_loop(&mut self, expr: &AnyRExpression) -> bool {
        self.scan.back_edges.push(BackEdge {
            writes: frame_writes(expr, &self.resolver),
            range: expr.syntax().text_trimmed_range(),
            depth: self.scan.bound_so_far.depth(),
            calls: Vec::new(),
        });
        self.record_invocation_loop_entry();
        matches!(expr, AnyRExpression::RForStatement(_))
    }
    fn leave_loop(
        &mut self,
        ends_on_exhaustion: bool,
        header: Option<Self::State>,
        mut exit: Option<&mut Self::State>,
        mut returned: Option<&mut Self::State>,
    ) {
        // The joins below approximate the back edge for the scan's own
        // bindings and attaches, and leave a helper evaluation's writes
        // alone. Those take the exact loop carry here instead.
        self.record_invocation_loop_exit(
            header.as_ref().map(|header| &header.bindings.writes),
            exit.as_deref_mut().map(|exit| &mut exit.bindings.writes),
            returned
                .as_deref_mut()
                .map(|returned| &mut returned.bindings.writes),
        );
        if let (Some(edge), Some(back)) = (self.scan.back_edges.pop(), &header) {
            self.flush_loop_disputes(edge, &back.bindings);
        }
        // A later `return()` can see writes and attaches from earlier
        // iterations. It can also run on the first iteration, so attaches
        // seen only on the back edge aren't certain.
        if let (Some(returned), Some(header)) = (returned, &header) {
            let prefix = returned.attaches.common_prefix(&header.attaches);
            returned
                .attaches
                .include_unordered(&header.attaches, prefix);
            returned.bindings.merge_frames(header.bindings.clone());
        }
        // No fixed point: a write on a previous iteration can veto an exit value.
        if let (Some(exit), Some(header)) = (exit, header) {
            let prefix = exit.attaches.common_prefix(&header.attaches);
            let zero = exit.attaches.clone();
            if ends_on_exhaustion {
                // A for-loop may exhaust the sequence immediately after its
                // body. Neither a repeat nor a while back edge is an exit.
                exit.attaches.join_candidates(prefix, [
                    (&zero, &exit.bindings),
                    (&header.attaches, &header.bindings),
                ]);
            } else {
                exit.attaches.include_unordered(&header.attaches, prefix);
            }
            exit.bindings.merge_frames(header.bindings);
        }
    }
    fn repeated(&mut self, expr: &AnyRExpression) {
        self.visiting(Visit::unordered, |this| this.scan_expression(expr));
    }
}
