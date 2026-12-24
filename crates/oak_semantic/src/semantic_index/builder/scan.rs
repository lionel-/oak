//! The scan pass: NSE decisions, bound-name collection and the values names
//! hold, in flow order, ahead of the walk. See the module docs on [`super`]
//! for the scan/walk split.

use std::borrow::Cow;
use std::rc::Rc;

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRParameterName;
use aether_syntax::AnyRValue;
use aether_syntax::RArgumentList;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RForStatement;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RIdentifier;
use aether_syntax::RIfStatement;
use aether_syntax::RParameters;
use aether_syntax::RStatementList;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::AstNodeList;
use biome_rowan::AstSeparatedList;
use biome_rowan::SyntaxNodeCast;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use biome_rowan::WalkEvent;
use oak_core::syntax_ext::strip_parentheses;
use oak_core::syntax_ext::AnyRStatementExt;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RCallExt;
use oak_core::syntax_ext::RIdentifierExt;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use smallvec::smallvec;
use url::Url;

use super::assignment_name;
use super::assignment_root;
use super::attaches::FlowAttaches;
use super::attaches::OperationInput;
use super::attaches::PossibleAttaches;
use super::body_names::BodyNames;
use super::control::ActualPlacement;
use super::control::Cursor;
use super::control::Evaluation;
use super::control::LoopVisitor;
use super::control::ReturnBoundary;
use super::control::Scan;
use super::control::Snapshot;
use super::control::Transfer;
use super::control::Treatment;
use super::effects::AssignOutcome;
use super::effects::CallEffects;
use super::effects::DeferredCall;
use super::effects::EffectSelection;
use super::effects::EvaluatedExpr;
use super::effects::LocalCompetitor;
use super::for_variable_name;
use super::frame_writes;
use super::function_head;
use super::insert_call_writes;
use super::invocation::EffectOpKind;
use super::invocation::InvocationRecord;
use super::invocation::ObservedFrame;
use super::invocation::ObservedImport;
use super::is_super_assignment;
use super::replacement_root;
use super::CallHead;
use super::SemanticIndexBuilder;
use crate::declaration::Declaration;
use crate::effects::ArgumentEffect;
use crate::effects::ArgumentOrder;
use crate::effects::AssignBinding;
use crate::effects::AssignTarget;
use crate::effects::AssignWrite;
use crate::effects::CallContext;
use crate::effects::CallEnv;
use crate::effects::CalleeResolution;
use crate::effects::DeferredSource;
use crate::effects::EffectSite;
use crate::effects::Effects;
use crate::effects::FrameReads;
use crate::effects::JoinedUses;
use crate::effects::Lookups;
use crate::effects::ResolvedArgumentEffect;
use crate::effects::ReturnedOperand;
use crate::effects::ScopeContext;
use crate::effects::SelectedEnv;
use crate::effects::SourceEffect;
use crate::effects::SourcePath;
use crate::effects::SourceTarget;
use crate::effects::StaticValue;
use crate::name_set::NameSet;
use crate::resolver::ExportFact;
use crate::resolver::ImportsResolver;
use crate::resolver::SourceContext;
use crate::resolver::SourceMiss;
use crate::resolver::SourceResolution;
use crate::resolver::WriteKinds;
use crate::semantic_index::AttachOccurrence;
use crate::semantic_index::AttachSite;
use crate::semantic_index::CalleeContinuation;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::FrameCoverage;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::ScopeId;
use crate::semantic_index::ScopeKind;
use crate::semantic_index::SemanticDiagnostic;
use crate::semantic_index::SymbolFlags;
use crate::semantic_index::UseKind;
use crate::use_def_map::WriteFlow;
use crate::value::Value;
use crate::value_eval::literal_value;
use crate::value_eval::within_budget;
use crate::value_eval::Produced;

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
                self.record_attach_candidates(ident.syntax());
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
                self.scan_call(call, ResultUse::Discarded);
            },

            AnyRExpression::RIfStatement(stmt) => {
                self.scan_if(stmt, ResultUse::Discarded);
            },

            _ => {
                self.visiting(Visit::promise, |this| this.scan_descendants(expr.syntax()));
            },
        }
    }

    fn record_attach_candidates(&mut self, node: &RSyntaxNode) {
        if !self.scan.cursor.dead && self.in_eager_attach_flow() {
            self.scan.attached_so_far.record_candidates(
                node.text_trimmed_range().start(),
                &mut self.records.attach_candidates,
            );
        }
    }

    /// Scan the value side before recording the target's binding, as
    /// `walk_assignment()` does, so its effects precede the binding.
    /// Return the assigned value so
    /// `a <- b <- "x.R"` and `a <- (b <- "x.R")` establish both values in
    /// statement position.
    /// Only plain assignments to names can establish values.
    fn scan_assignment(&mut self, bin: &RBinaryExpression) -> FlowValue {
        let right = bin.is_right_assignment();

        let value = if right { bin.left() } else { bin.right() };
        let value = value.ok().map(strip_parentheses);
        let target = if right { bin.right() } else { bin.left() };
        let binding = target.as_ref().ok().and_then(assignment_name);
        let chained = value.as_ref().and_then(|value| match &binding {
            Some((name, _)) if !is_super_assignment(bin) => {
                self.scan_rhs(value, ResultUse::Binding(name))
            },
            _ => {
                self.scan_expression(value);
                None
            },
        });

        let Ok(target) = target else {
            return FlowValue::unknown();
        };

        match binding {
            // Do not record `<<-` as a local binding. Still invalidate the
            // value, since at top level it may overwrite this global binding.
            Some((name, range)) if is_super_assignment(bin) => {
                self.scan_super_binding_package(&name, range);
                // A call in a function body leaves the file frame alone (see
                // `deferred_write_definition()`), so a helper call there needs no
                // `DeferredWrite`.
                if !self.scan.cursor.dead &&
                    self.runs_at_scan_point() &&
                    self.enclosing_lazy_scope(self.current_scope).is_none()
                {
                    self.record_invocation_deferred_write(&name, range);
                }
                self.invalidate_value(&name);
                FlowValue::unknown()
            },
            Some((name, range)) => {
                let assigned = self.record_binding(name, range, |this| {
                    if this.scan.visit.order == ScanOrder::Unordered {
                        // A literal cannot supply a callable, even where we
                        // cannot retain an exact value across iterations.
                        return if value.as_ref().and_then(literal_value).is_some() {
                            FlowValue::Other(CalleeKind::NonFunction, Lookups::default())
                        } else {
                            FlowValue::unknown()
                        };
                    }
                    if let Some(chained) = chained {
                        return chained;
                    }
                    let Some(value) = &value else {
                        return FlowValue::unknown();
                    };
                    this.assignment_value(value)
                });
                if assigned.kind().skips(UseKind::Function) && assigned.lookups().is_empty() {
                    self.records
                        .independent_skips
                        .insert(range, assigned.kind());
                }
                assigned
            },
            // Target calls such as `quote()` can hide the root from lookup.
            // Scan them first so `replacement_root()` has their argument effects.
            None => {
                self.visiting(Visit::operand, |this| match &target {
                    AnyRExpression::RCall(call) => {
                        this.scan_call(call, ResultUse::Replaced);
                    },
                    _ => this.scan_expression(&target),
                });
                self.scan_replacement(bin, &target);
                FlowValue::unknown()
            },
        }
    }

    /// A branch result belongs to the arm's state, not the joined state.
    /// Leave simple operands for `record_binding()` to evaluate only if the
    /// target can hold a value.
    fn scan_rhs(&mut self, value: &AnyRExpression, target: ResultUse) -> Option<FlowValue> {
        match value {
            AnyRExpression::RBinaryExpression(inner) if inner.is_assignment() => {
                Some(self.scan_assignment(inner))
            },
            AnyRExpression::RCall(call) => Some(self.scan_call(call, target)),
            AnyRExpression::RIfStatement(stmt) => Some(self.scan_if(stmt, target)),
            AnyRExpression::RBracedStatements(block) => {
                let mut expressions = block
                    .statements()
                    .iter()
                    .filter_map(|stmt| stmt.expression())
                    .peekable();
                while let Some(expr) = expressions.next() {
                    if expressions.peek().is_none() {
                        return Some(self.scan_result(expr, target));
                    }
                    self.scan_expression(&expr);
                }
                None
            },
            _ => {
                self.scan_expression(value);
                None
            },
        }
    }

    fn scan_result(&mut self, value: AnyRExpression, target: ResultUse) -> FlowValue {
        let value = strip_parentheses(value);
        if let Some(result) = self.scan_rhs(&value, target) {
            return result;
        }
        if !self.can_store_result(target) {
            return FlowValue::unknown();
        }
        self.assignment_value(&value)
    }

    /// Check after scanning the expression: an argument can veto its own
    /// assignment target, as in `x <- c(p, { x <- 1; 'b' })`.
    ///
    /// A consumed result or an operand binds no name, so only reachability
    /// and scan order matter. An operand is read inside a promise, where
    /// writes are delayed, but the value it supplies is the one its visit
    /// computed.
    fn can_store_result(&self, target: ResultUse) -> bool {
        let live = !self.scan.cursor.dead && self.scan.visit.order == ScanOrder::AtSite;
        match target {
            ResultUse::Discarded | ResultUse::Argument | ResultUse::Replaced => false,
            ResultUse::Binding(name) => live && self.binding_accepts_value(name),
            ResultUse::Consumed | ResultUse::Operand => live,
        }
    }

    /// `record_binding()` and `can_store_result()` both require an eager write
    /// to a known, unvetoed name to keep a value. Only `can_store_result()`
    /// checks scan order: at an unordered point, `record_binding()` can still
    /// record that a literal is not a function.
    fn binding_accepts_value(&self, name: &str) -> bool {
        self.binding_accepts_value_in(TrackedFrame::Current, name)
    }

    fn binding_accepts_value_in(&self, frame: TrackedFrame, name: &str) -> bool {
        self.scan.visit.write_timing == EvalTiming::Eager &&
            !names_unknown_binding(name) &&
            !self.is_vetoed_in(frame, name)
    }

    /// An alias shares the binding's value and lookups.
    fn assignment_value(&mut self, value: &AnyRExpression) -> FlowValue {
        match value {
            AnyRExpression::RIdentifier(identifier) => {
                let name = identifier.name_text();
                let value = self.scan.bound_so_far.alias(&name, self.scan.visit.order);
                #[cfg(feature = "testing")]
                if let FlowValue::Static(data) = &value {
                    ScanBindings::new(self)
                        .record_static_read(identifier.syntax().text_trimmed_range(), data.value());
                }
                within_value_budget(value)
            },
            AnyRExpression::RFunctionDefinition(function) if self.in_ordered_frame() => {
                FlowValue::Function(KnownFunction {
                    range: function.syntax().text_trimmed_range(),
                    frame: self.scan.bound_so_far.current_frame(),
                })
            },
            _ => match literal_value(value).filter(within_budget) {
                Some(value) => FlowValue::Static(StaticValue::without_lookups(value)),
                None => FlowValue::unknown(),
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

    /// Keep the scan's binding tables consistent with the definitions recorded
    /// by `walk_replacement()`, using [`replacement_root()`] in both passes.
    /// The value is unknown because R rebinds the root to the replacement
    /// function's result.
    ///
    /// A `<<-` replacement records no definition, and neither does a target
    /// for which [`replacement_root()`] returns `None`. For these, invalidate
    /// any root the scan can still name.
    fn scan_replacement(&mut self, bin: &RBinaryExpression, target: &AnyRExpression) {
        let root = if is_super_assignment(bin) {
            None
        } else {
            replacement_root(target, &self.records.call_records)
        };
        let Some(root) = root else {
            self.invalidate_target(Some(target));
            return;
        };
        let range = root.syntax().text_trimmed_range();
        self.record_binding(root.name_text(), range, |_| FlowValue::unknown());
    }

    /// End the value of the binding an assignment target modifies. A target
    /// whose root the scan can't find or decode, such as `p + 1` with a
    /// user-defined `` `+<-` ``, may write any name.
    fn invalidate_target(&mut self, target: Option<&AnyRExpression>) {
        match target.and_then(assignment_root) {
            Some(root) => self.invalidate_value(&root),
            None => self.unknown_write(),
        }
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

    /// Rejoin the two `if` arms' attaches. An attach in only one of the arms
    /// ends at that arm's close because it does not run on every path. When
    /// both arms attach a package, retain the `else` attach since every path
    /// has the package after its call.
    fn join_attaches(
        &mut self,
        consequence: Vec<AttachSite>,
        consequence_end: Option<TextSize>,
        alternative: Vec<AttachSite>,
        alternative_end: Option<TextSize>,
        range: TextRange,
    ) {
        // The `else` arm is the `if`'s final child, so its attach reaches the
        // closing brace. End the consequence attach at its arm so it cannot reach
        // the `else` arm.
        let (rejoined, dropped) = self.rejoin_attaches(&consequence, alternative);

        self.record_attach_order_ambiguity(&consequence, &rejoined, range);

        self.end_attach_effects(consequence, consequence_end);
        self.end_attach_effects(dropped, alternative_end);

        for site in rejoined {
            self.scan
                .attached_so_far
                .push(site, &mut self.scan.chosen_chains);
        }
    }

    /// Split `continuing`, the attaches of the predecessor whose intervals
    /// can stay open past a join, into those whose package `other` also
    /// attaches and those it doesn't. Only the first kind holds on every
    /// path after the join.
    fn rejoin_attaches(
        &mut self,
        other: &[AttachSite],
        continuing: Vec<AttachSite>,
    ) -> (Vec<AttachSite>, Vec<AttachSite>) {
        let (rejoined, dropped): (Vec<_>, Vec<_>) = continuing
            .into_iter()
            .partition(|site| other.iter().any(|other| other.package == site.package));

        // A lazy source on one arm and a direct attach on the other
        // cover the join, but only the direct attach can select a handler.
        // Keeping the continuing site for coverage must not promote it to a
        // supplier when the other predecessor only contributes a mask.
        if !self.scan.mask_only_attaches.is_empty() {
            for site in &rejoined {
                if !other.iter().any(|other| {
                    other.package == site.package &&
                        !self.scan.mask_only_attaches.contains(&other.occurrence)
                }) {
                    self.scan.mask_only_attaches.insert(site.occurrence);
                }
            }
        }
        (rejoined, dropped)
    }

    /// Join the states that left a function or evaluated body through
    /// `return()` with its end. As at an `if`, a package attached on both
    /// sides holds after the body even when different calls attached it,
    /// so the fallthrough site stays open. Unlike the consequence of an
    /// `if`, the returned sites aren't ended here: the branch or `resume()`
    /// that made the cursor live again after the `return()` ended them.
    ///
    /// Only a fallthrough site whose interval is still open can stay. A
    /// branch whose sibling exits closes the first arm's interval at that
    /// arm while its package stays in the flow, because an interval can't
    /// skip the sibling (`scan_branch()`). Keeping such a site would make
    /// the scan certain of a package that lookup after the body can't see.
    ///
    /// If the two sides attach their shared packages in different orders,
    /// keep none of them: each becomes possible, so a later call that one
    /// of them supplies stays ambiguous. An `if` instead keeps the `else`
    /// order and reports `AmbiguousAttachOrder`, which describes `if` arms.
    fn join_returned_attaches(&mut self, mut returned: ScanPredecessor, end: TextSize) {
        // Without attaches past the shared prefix on both sides, nothing can
        // be rejoined, and the ordinary join already ends the fallthrough's
        // own sites.
        let prefix = self.scan.attached_so_far.common_prefix(&returned.attaches);
        if prefix == self.scan.attached_so_far.len() || prefix == returned.attaches.len() {
            return LoopVisitor::<Scan>::join_arm(self, Some(returned), end);
        }
        let fallthrough = std::mem::take(&mut self.scan.attached_so_far);
        self.scan.attached_so_far = fallthrough.prefix(prefix);
        let returning: Vec<_> = returned.attaches.sites_since(prefix).collect();
        let open: Vec<_> = fallthrough
            .sites_since(prefix)
            .filter(|site| !self.attach_effect_ended(site))
            .collect();
        let (rejoined, dropped) = if self.differing_search_orders(&returning, &open).is_none() {
            self.rejoin_attaches(&returning, open)
        } else {
            (Vec::new(), open)
        };
        self.end_attach_effects(dropped, Some(end));
        for site in rejoined {
            self.scan
                .attached_so_far
                .push(site, &mut self.scan.chosen_chains);
        }
        self.scan.attached_so_far.join_candidates(prefix, [
            (&fallthrough, &self.scan.bound_so_far),
            (&returned.attaches, &returned.bindings),
        ]);
        returned.attaches = self.scan.attached_so_far.clone();
        LoopVisitor::<Scan>::join_arm(self, Some(returned), end);
    }

    fn attach_effect_ended(&self, site: &AttachSite) -> bool {
        self.records
            .attach_effect_ends
            .contains_key(&site.occurrence)
    }

    /// Record a diagnostic when packages attached on both `if` arms have different
    /// search orders. The scanner retains the `else` order, so masked names after
    /// the join may resolve differently on the consequence path.
    ///
    /// Compare only packages attached on every path through both arms. A package
    /// attached conditionally within an arm may still reorder another on some path,
    /// but this join cannot distinguish that from exclusive sibling arms.
    ///
    /// TODO(diagnostics): Resolution should detect and lint a use outside the
    /// package's effect region.
    fn record_attach_order_ambiguity(
        &mut self,
        consequence: &[AttachSite],
        rejoined: &[AttachSite],
        range: TextRange,
    ) {
        // `join_attaches()` adds `rejoined` to `attached_so_far` after this
        // check, so `attached_before_here()` holds only attaches before the
        // `if`.
        //
        // `File::diagnostics()` excludes packages attached before the file runs
        // to avoid an indexing cycle (see `SemanticDiagnostic::AmbiguousAttachOrder`).
        // Equal orders remain equal after that filtering, so returning early
        // here cannot suppress a diagnostic that would survive it.
        let Some((consequence, kept)) = self.differing_search_orders(consequence, rejoined) else {
            return;
        };

        self.records
            .diagnostics
            .push(SemanticDiagnostic::AmbiguousAttachOrder {
                packages: kept.into_iter().map(String::from).collect(),
                consequence_packages: consequence.into_iter().map(String::from).collect(),
                range,
            });
    }

    /// The orders in which `left` and `right` first attach the packages they
    /// share, if the orders differ. Packages attached before here keep their
    /// positions when `library()` repeats them, so they can't cause a
    /// disagreement. `attached_so_far` isn't that basis in a function body:
    /// it can hold attaches the enclosing unit makes after defining or
    /// calling the body, which would hide a disagreement.
    fn differing_search_orders<'a>(
        &self,
        left: &'a [AttachSite],
        right: &'a [AttachSite],
    ) -> Option<(Vec<&'a str>, Vec<&'a str>)> {
        // Two orders can differ only if each side attaches two packages.
        if left.len() < 2 || right.len() < 2 {
            return None;
        }
        let before_here: FxHashSet<&str> =
            self.attached_before_here().map(String::as_str).collect();
        let packages: FxHashSet<&str> = right
            .iter()
            .map(|site| site.package.as_str())
            .filter(|package| left.iter().any(|site| site.package == *package))
            .filter(|package| !before_here.contains(package))
            .collect();
        if packages.len() < 2 {
            return None;
        }
        let left_order = search_order(left, &packages);
        let right_order = search_order(right, &packages);
        (left_order != right_order).then_some((left_order, right_order))
    }

    /// Packages that can supply declarations on every path so far:
    /// the unit's `attached_on_entry` and its own attaches. Earlier entries
    /// in `attached_so_far` can include attaches made after this body runs.
    fn attached_before_here(&self) -> impl Iterator<Item = &String> {
        let own = self.scan.lookup_packages_since(self.scan.attach_entry);
        self.scan
            .attached_on_entry
            .iter()
            .map(|site| &site.package)
            .chain(own)
    }

    /// End the effect of each attach in `sites` at `end`, the close of the
    /// branch arm or loop body that made it. `end` is `None` only for an absent
    /// arm, which attaches nothing.
    fn end_attach_effects(&mut self, sites: Vec<AttachSite>, end: Option<TextSize>) {
        let Some(end) = end else {
            return;
        };
        for site in sites {
            self.records
                .attach_effect_ends
                .entry(site.occurrence)
                .or_insert(end);
        }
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

    /// R chooses the function before an argument can rebind it. That choice
    /// determines both the effects and the result. A declared result folds
    /// after all arguments have been scanned. It reads each call or
    /// identifier argument from its visit. So effects that run after an
    /// operand's visit, including those of a later argument, can't change
    /// the answer for that earlier operand, and the fold never resolves an
    /// operand's call head again after a helper entered there has run. The
    /// writes of an earlier sibling do reach a later read: in `h(g(), p)`,
    /// `p` sees what `g()` writes. Any other argument with a static value
    /// is a literal.
    ///
    /// Plan helper entry at the call head, which fixes the helper and the
    /// frame of a function literal argument. An argument that is a call or
    /// an identifier supplies its value at its own visit instead, after
    /// the arguments written before it (see `scan_call_arguments()`).
    fn scan_call(&mut self, call: &RCall, target: ResultUse) -> FlowValue {
        let head = match call.function() {
            Ok(func) => {
                let head = function_head(func.clone());
                if matches!(head, CallHead::Bare {
                    kind: UseKind::Function,
                    ..
                }) {
                    self.record_attach_candidates(func.syntax());
                } else {
                    self.scan_expression(&func);
                }
                head
            },
            Err(_) => CallHead::Dynamic,
        };
        let mut resolution = self.resolve_head(&head, Some(call));
        // In `p(x) <- v`, R looks up `p<-`, not `p`. Recording a skip
        // for `p` could wrongly link the local `p` to an outer function.
        if !matches!(target, ResultUse::Replaced) {
            self.record_skipped_scope(&head, resolution.skipped_scope);
        }
        self.observe_call(call, &resolution);
        let effects = self.match_with_observations(call, &head, &mut resolution);
        let plan = self.plan_helper_entry(call, &head, &resolution, target);
        let enters = plan.enters();
        let mut visited = plan.visited_actuals();
        if target.is_used() {
            visited.extend(folded_operands(call, &resolution));
        }
        let mut operands = self.scan_call_effects(call, effects, visited, enters);
        self.record_evaluated_effects(call, &head, &resolution);

        // `` `<-`(p, v) `` writes `p` like `p <- v`, but the scan
        // records no definition for it. Invalidate the target's value
        // without treating it as definitely bound.
        if head.assignment_operator().is_some() {
            self.invalidate_target(call.argument_value(0).as_ref());
        }

        let result = self.evaluate_helper(call, plan, &mut operands);
        // Observed imports at a helper call follow the helper's own
        // effects, as they follow a direct `source()`.
        if enters && !self.scan.cursor.dead {
            self.scan_observed_imports(call.syntax().text_trimmed_range());
        }

        let stored = self.can_store_result(target);
        if !stored && !matches!(target, ResultUse::Operand) {
            return FlowValue::unknown();
        }
        let value = match result {
            Some(result) => result,
            None => self.call_result(call, &resolution, &operands),
        };
        if stored {
            return value;
        }
        // A static probe that defers to this visit publishes no lookups.
        // Keep the operand's dependencies even when scan order or
        // reachability rules out keeping its value.
        FlowValue::Other(CalleeKind::Unknown, value.into_lookups())
    }

    /// Helper evaluations, the body's own scan and loop iterations can all
    /// visit the same call head. Keep only the outermost skip because lookup
    /// must pass every intervening scope to get there.
    ///
    /// Record skips separately from [`Self::observe_call()`], which records
    /// no callees for calls without arguments such as `p()`.
    fn record_skipped_scope(&mut self, head: &CallHead, skipped: Option<WrittenScope>) {
        let CallHead::Bare {
            kind: UseKind::Function,
            range,
            ..
        } = head
        else {
            return;
        };
        let Some(skipped) = skipped else {
            return;
        };
        if self.scan.cursor.dead {
            return;
        }
        self.scan
            .skipped_heads
            .entry(*range)
            .and_modify(|scope| *scope = scope.outermost(skipped))
            .or_insert(skipped);
    }

    /// Match `call` with the callees of `resolution`. If helper evaluations
    /// reached this call before the body's own scan, that scan also matches
    /// the callees they observed. The argument lookups recorded for the walk
    /// and the returned effects use the same callees.
    ///
    /// An active evaluation adds observations but doesn't read them, since a
    /// callee that another evaluation selected isn't an alternative to its
    /// own.
    ///
    /// An observed attach witness explains `resolution`'s attach dispute
    /// only if it supplies an alternative the dispute keeps. The caller goes
    /// on using the `resolution` that the witnesses changed.
    ///
    /// Matching borrows the whole builder, so take the observations out of
    /// `observed_calls` first. Put them back before returning, because
    /// `scan_observed_imports()` reads them and a loop can scan the call
    /// again.
    fn match_with_observations(
        &mut self,
        call: &RCall,
        head: &CallHead,
        resolution: &mut CalleeResolution,
    ) -> CallEffects {
        let range = call.syntax().text_trimmed_range();
        let observed = if self.scan.invocation.is_some() {
            None
        } else {
            self.scan.observed_calls.remove(&range)
        };
        for attach in observed.iter().flat_map(|observed| &observed.witnesses) {
            resolution.explain_attach_dispute(attach);
        }

        let (uses, frame_reads) = self.join_argument_uses(call, resolution, observed.as_ref());
        self.record_argument_lookups(call, resolution, &uses, frame_reads);
        let effects = self.resolve_effects(call, head, resolution, &uses, observed.as_ref());

        if let Some(observed) = observed {
            self.scan.observed_calls.insert(range, observed);
        }
        effects
    }

    /// Record the function lookups the callee's candidates add at the
    /// arguments, for the walk to publish at the same flow position as the
    /// argument's ordinary use. An undecodable string names nothing.
    fn record_argument_lookups(
        &mut self,
        call: &RCall,
        resolution: &CalleeResolution,
        uses: &JoinedUses,
        frame_reads: FrameReads,
    ) {
        let lookups: Vec<_> = uses
            .published()
            .filter_map(|(usage, possible)| match CallHead::from(usage.clone()) {
                CallHead::Bare { name, range, .. } => Some(PublishedLookup {
                    name: name.to_string(),
                    site: range,
                    possible,
                }),
                CallHead::Qualified { .. } | CallHead::Undecodable | CallHead::Dynamic => None,
            })
            .collect();
        if lookups.is_empty() {
            return;
        }
        let entry = self
            .records
            .call_records
            .entry(call.syntax().text_trimmed_range())
            .or_default();
        entry.lookups = lookups;
        entry.frame_reads = frame_reads;
        entry.continuation = resolution.continuation;
    }

    /// A declared result reads the values that `operands` holds for the
    /// call's arguments (see `folded_operands()`).
    fn call_result(
        &mut self,
        call: &RCall,
        resolution: &CalleeResolution,
        operands: &VisitedOperands,
    ) -> FlowValue {
        let frame = self.scan.bound_so_far.current_frame();
        let mut bindings = ScanBindings {
            builder: self,
            visited: Some(operands),
        };
        let mut ctx = CallContext::new(&mut bindings);
        if let Some(result) = ctx.produced_environment(call, resolution) {
            let lookups = ctx.into_lookups();
            return match result {
                Produced::Environment(CallEnv::Caller) => {
                    FlowValue::Environment(ScanEnv::Frame(frame), lookups)
                },
                Produced::Environment(CallEnv::Global) => {
                    FlowValue::Environment(ScanEnv::Global, lookups)
                },
                Produced::Environment(CallEnv::NewUnderCaller | CallEnv::Unknown) => {
                    FlowValue::Other(CalleeKind::NonFunction, lookups)
                },
                Produced::Unsettled => FlowValue::Other(CalleeKind::Unknown, lookups),
            };
        }
        let value = ctx.static_call_value(call, resolution);
        StaticValue::from_evaluation(value, ctx.into_lookups()).into()
    }

    /// Apply the effects and record the decisions for the walk to reuse.
    ///
    /// `visited` identifies the calls and identifiers that supply helper
    /// formals by their ranges without surrounding parentheses. Deferred
    /// source paths and `return()` values can use the same mechanism. Visit
    /// these operands once in written order so reading their results
    /// doesn't repeat their effects, and so each reads the writes of the
    /// arguments before it. Return the results left for this call's helper
    /// entry.
    ///
    /// If the call `enters` a helper, the caller adds the imports observed
    /// at the call once the helper has run.
    fn scan_call_effects(
        &mut self,
        call: &RCall,
        effects: CallEffects,
        mut visited: FxHashSet<TextRange>,
        enters: bool,
    ) -> VisitedOperands {
        let CallEffects {
            effects:
                Effects {
                    arguments: arg_effects,
                    attach,
                    source,
                    assign,
                },
            evaluated_expr,
            selected_source,
            dynamic_attach,
            attach_candidates,
            mut unknown_write,
            selection,
            target_lookups,
            continuation,
            return_early,
            transfers_control,
            deferred_source,
            returned,
            deferred_competitor,
        } = effects;
        if source.is_some() || deferred_source.is_some() || attach.is_some() || transfers_control {
            let record = self
                .records
                .call_records
                .entry(call.syntax().text_trimmed_range())
                .or_default();
            record.continuation = continuation;
            record.transfers_control = transfers_control;
        }
        // A placed `eval(quote(...))` returns before ordinary call effects.
        if !self.scan.cursor.dead {
            self.scan.import_dependent_write |= target_lookups;
        }
        let quoted_writes = match evaluated_expr {
            Some(EvaluatedExpr::InCaller {
                quoted,
                skipped,
                expr,
                argument,
            }) => {
                // Scanning `expr` in place bypasses `scan_call()` for
                // `quote(expr)`, so we record the skip for `quote` here.
                if let Ok(head) = quoted.function() {
                    self.record_skipped_scope(&function_head(head), skipped);
                }
                self.scan_evaluated_in_caller(call, &quoted, &expr, argument);
                return VisitedOperands::default();
            },
            Some(EvaluatedExpr::Possible { writes, unplaced }) => {
                if unplaced {
                    self.note_unplaced_writes(&writes);
                }
                Some(writes)
            },
            None => None,
        };

        // As for helper formals, only a call or an identifier needs its
        // argument visit to supply the return value: the call's result, or
        // the identifier's value after the arguments written before it (see
        // `read_actual()`).
        let returned = (return_early && self.collects_returned_values()).then(|| match returned {
            Some(ReturnedOperand::Supplied(value)) => self.read_actual(&value),
            Some(ReturnedOperand::Value(value)) => {
                ActualValue::Read(FlowValue::Static(StaticValue::without_lookups(value)))
            },
            Some(ReturnedOperand::Unknown) | None => ActualValue::Read(FlowValue::unknown()),
        });
        visited.extend(returned.as_ref().and_then(ActualValue::visited));
        visited.extend(
            deferred_source
                .as_ref()
                .map(|deferred| deferred.operand.syntax().text_trimmed_range()),
        );

        // Eager argument bodies must not see the enclosing call's attach,
        // source, or assign effects. For example, `local()` in
        // `assign("local", local({ ... }))` resolves before the new binding.
        let enclosing = self.scan.visit.enclosing_selection;
        let effect_selection = selection.max(enclosing);
        let mut operands = self.scan_call_arguments(call, arg_effects, selection, &visited);

        let source = match (source, deferred_source) {
            (Some(source), _) => Some(source),
            (None, Some(deferred)) => {
                let resolved =
                    self.resolve_deferred_source(deferred, deferred_competitor, &mut operands);
                unknown_write |= resolved.is_none();
                resolved
            },
            (None, None) => None,
        };
        let dynamic_source = selected_source && source.is_none();

        let assigned_name = match assign {
            Some(AssignWrite {
                name,
                binding,
                target,
            }) => {
                self.note_assign_target(name.as_deref(), target);
                // Keep the assignment-site marker even when the call cannot
                // publish a binding. The walk uses it for navigation within
                // the dead code.
                if let Some(binding) = binding {
                    let range = call.syntax().text_trimmed_range();
                    self.record_assignments(
                        range,
                        vec![binding],
                        selection == EffectSelection::Disputed,
                    );
                }
                name
            },
            None => None,
        };

        // An unfixed callee may be rebound on a later iteration, so like a
        // disputed one it leaves the code after the call reachable.
        let transfer = return_early.then_some(match selection {
            EffectSelection::Settled => Transfer::Certain,
            EffectSelection::Unfixed | EffectSelection::Disputed => Transfer::Possible,
        });
        if transfer.is_some() {
            self.records
                .call_records
                .entry(call.syntax().text_trimmed_range())
                .or_default()
                .return_early = transfer;
        }

        if self.scan.cursor.dead {
            return operands;
        }

        self.records.has_dynamic_source |= dynamic_source;
        self.records.has_dynamic_attach |= dynamic_attach;
        if dynamic_attach && attach.is_none() {
            self.scan.attached_so_far.invalidate_order();
            // Not attached, but each candidate may supply a later callee:
            // `library(magrittr, character.only = flag)` may make a later
            // `%<>%` rebind its target.
            let call_range = call.syntax().text_trimmed_range();
            for package in attach_candidates {
                let occurrence = self.record_attach(&package, call_range, None);
                self.scan.slotless_candidates.insert(occurrence);
            }
        }

        // Relative to paths reaching this call; structural joins account for
        // skipped arms separately. Selecting a handler (even a qualified one)
        // does not prove that the enclosing actual executed as indexed.
        if let Some(package) = attach {
            let call_range = call.syntax().text_trimmed_range();
            if !self.resolver.package_exists(&package) {
                self.record_uninstalled_package(package.clone(), call_range);
            }
            let coverage = (!dynamic_attach && effect_selection != EffectSelection::Disputed)
                .then_some(PathCoverage::Full);
            let occurrence = self.record_attach(&package, call_range, coverage);
            let attach = AttachedPackage {
                package: package.into_boxed_str(),
                occurrence,
            };
            self.record_invocation_op(|| EffectOpKind::Attach(smallvec![attach.clone()]));
            self.records
                .call_records
                .entry(call_range)
                .or_default()
                .attach = Some((attach, coverage));
        }

        // Cache each recognized path with its resolution. The walk reads them
        // back to emit one `Source` semantic call per file. `scan_source_call()`
        // applies what each file writes as it goes, so a later callee in this
        // scope sees the sourced names.
        let mut unresolved_source = false;
        if let Some(SourceEffect { paths, env }) = source {
            let range = call.syntax().text_trimmed_range();
            let destination = self.source_destination(env);
            self.records
                .call_records
                .entry(range)
                .or_default()
                .destination = Some(destination);
            // Source imports additionally establish bindings and values. Keep
            // earlier bindings if the callee is uncertain, as it can be in
            // a loop or an unidentified frame. In `delayedAssign("x", source("a.R"))`,
            // even a known `source()` may run later or never, so its imports
            // are only possible writes.
            let coverage = (effect_selection == EffectSelection::Settled &&
                !self.scan.visit.in_delayed_value)
                .then_some(PathCoverage::Full);
            // Attaches in the arguments reach the sourced files but not
            // the call head. Keep this input separate from the candidates
            // at the head's offset, and exclude the targets' own effects.
            if self.in_eager_attach_flow() {
                self.records
                    .call_records
                    .entry(range)
                    .or_default()
                    .operation_input = Some(self.scan.attached_so_far.operation_input());
            }
            let single_path = paths.len() == 1;
            for sourced in paths {
                let (targets, is_file) =
                    self.scan_source_call(&sourced, range, env, destination, coverage);
                let call = self.records.call_records.entry(range).or_default();
                call.single_file = single_path && is_file;
                let entries = &mut call.source;

                // Nothing resolved, so keep the path as written for a consumer
                // to report. A directory that holds no scanned R files lands
                // here too.
                if targets.is_empty() {
                    unresolved_source = true;
                    entries.push(SourcedFile {
                        path: sourced.path,
                        coverage,
                        target: None,
                    });
                    continue;
                }

                entries.extend(targets.into_iter().map(|target| SourcedFile {
                    path: sourced.path.clone(),
                    coverage,
                    target: Some(target),
                }));
            }
            if self.scan.invocation.is_some() {
                self.record_invocation_source(range, destination);
            }
        }
        if !enters {
            self.scan_observed_imports(call.syntax().text_trimmed_range());
        }

        // A failed handler may still have identifiable targets (for example,
        // a literal assign target in an explicit environment, or a name
        // static evaluation found). Treat these as possible writes, without
        // guessing which other names changed.
        if unknown_write {
            // Arguments were already scanned with their evaluation rules.
            // In particular, a write inside base::quote() did not run.
            let mut writes = NameSet::default();
            insert_call_writes(&mut writes, call, &self.resolver);
            if let Some(name) = &assigned_name {
                writes.insert(name);
            }
            self.invalidate_writes(&writes);
        }
        // A file the scan can't resolve may write any name to the global
        // environment, whichever frame it runs in.
        if dynamic_source || unresolved_source {
            self.note_global_write(None);
        }
        if unknown_write || unresolved_source {
            log::trace!(
                "Unresolved effect at {:?}: keeping bindings except for named writes",
                call.syntax().text_trimmed_range()
            );
            self.unknown_write();
        }
        if let Some(writes) = quoted_writes {
            self.invalidate_writes(&writes);
        }
        // The returned state must include writes by the arguments and
        // the call itself.
        if let Some(transfer) = transfer {
            if let Some(value) = returned {
                let value = self.take_actual(value, &mut operands);
                self.include_returned_value(value);
            }
            LoopVisitor::<Scan>::return_early(self, transfer);
        }
        operands
    }

    /// A deferred `source()` depends on the lookups that produced its
    /// path operand, even when the value doesn't resolve to a path.
    ///
    /// Only a nonempty list of paths identifies a target. Then, as for a
    /// statically known path, commit the destination's evidence and report
    /// any local competitor saved by `resolve_effects()`. Without a target
    /// neither can explain an indexing decision.
    fn resolve_deferred_source(
        &mut self,
        deferred: DeferredSource,
        competitor: Option<LocalCompetitor>,
        operands: &mut VisitedOperands,
    ) -> Option<SourceEffect> {
        let DeferredSource {
            operand,
            target,
            env,
            destination,
        } = deferred;
        let range = operand.syntax().text_trimmed_range();
        let Some(value) = operands.take(range) else {
            log::trace!("Source path at {range:?} unresolved: the call wasn't visited");
            return None;
        };
        if !value.lookups().is_empty() && !self.scan.cursor.dead {
            self.scan.import_dependent_write = true;
        }
        self.record_callee_imports(value.lookups().imports().cloned().collect::<Vec<_>>());
        let FlowValue::Static(data) = value else {
            log::trace!("Source path at {range:?} unresolved: the call has no static value");
            return None;
        };
        let Some(resolved) = DeferredSource::resolve(target, env, data.value().clone()) else {
            log::trace!("Source path at {range:?} unresolved: the call's value is not one path");
            return None;
        };
        if resolved.paths.is_empty() {
            return Some(resolved);
        }
        let (imports, imported_frame) = destination.into_parts();
        if (imported_frame || !imports.is_empty()) && !self.scan.cursor.dead {
            self.scan.import_dependent_write = true;
        }
        self.record_callee_imports(imports);
        if let Some(LocalCompetitor {
            name,
            kind,
            call_range,
            site,
        }) = competitor
        {
            self.report_local_competitor(&name, kind, call_range, site);
        }
        Some(resolved)
    }

    /// Scan an `Eval` call whose expression, `expr`, is returned as syntax by
    /// `quoted`, the call's `argument`, and evaluated in the caller's frame,
    /// as in `eval(quote(x <- 1), environment())`. `quoted` is recorded as a
    /// block that runs in the current frame, so the walk indexes `expr`
    /// there.
    ///
    /// The other arguments are inert (`CallMatch::eval_env()`),
    /// but their uses still precede any attaches or exits in the block.
    fn scan_evaluated_in_caller(
        &mut self,
        call: &RCall,
        quoted: &RCall,
        expr: &AnyRExpression,
        argument: TextRange,
    ) {
        let Ok(args) = call.arguments() else { return };
        let items = args.items();
        let actuals: Vec<_> = items
            .iter()
            .map(|item| Actual {
                uncertain: false,
                delayed_value: false,
                unplaced: false,
                effect: None,
                placement: ActualPlacement::Selected,
                competitor_catches_return: false,
                also_captured: false,
                before_code: item
                    .ok()
                    .and_then(|arg| arg.value())
                    .is_some_and(|value| value.syntax().text_trimmed_range() != argument),
            })
            .collect();
        for (value, actual) in Actual::in_order(&items, &actuals) {
            if actual.before_code {
                self.scan_ordinary_argument(&value, ResultUse::Discarded);
            } else {
                self.scan_quoted_block_in_caller(quoted, expr);
            }
        }
        self.records
            .call_records
            .entry(call.syntax().text_trimmed_range())
            .or_default()
            .arguments = ArgumentEffects::Scanned(actuals);
    }

    /// A helper evaluation also observes that `quoted` evaluated the block
    /// rather than capturing it, so the body's own scan can compare this
    /// evaluation with one that captures the block (see
    /// [`ObservedCallee::EvaluatedBlock`]).
    fn scan_quoted_block_in_caller(&mut self, quoted: &RCall, expr: &AnyRExpression) {
        let block = expr.syntax().text_trimmed_range();
        let Some(arguments) = evaluated_block_arguments(quoted, block) else {
            return;
        };
        self.observe_evaluated_block(quoted, block);
        self.scan_call_arguments(
            quoted,
            Some(arguments),
            EffectSelection::Settled,
            &FxHashSet::default(),
        );
    }

    /// Scan eager arguments now. Defer `Current + Lazy` bodies (`on_load()`)
    /// until this scan unit's drain, when the owner's bindings are complete.
    /// Defer `Nested + Lazy` bodies (`reactive()`) to the walk, where each child
    /// has its own flow context for effect resolution.
    ///
    /// Ordinary arguments can read values but cannot establish them. An
    /// eager body (`local()`, `evalq()`) may establish values when the call's
    /// match identifies its frame, subject to the enclosing evaluation order.
    /// Arguments evaluated elsewhere (see [`ArgumentEffect::elsewhere`]) read
    /// no values. Their environment could be the global environment or any
    /// enclosing frame, so the scan treats writes there as untracked. Writes
    /// private to a nested block still end with that block. Unless the
    /// environment is the global one or new, a file sourcing this one also
    /// learns of these writes (see [`ArgumentEffect::unplaced`]).
    ///
    /// Where candidates disagree, treat eager bodies as ordinary arguments.
    /// Quoted or deferred bodies may instead execute at an unknown time, so
    /// veto the names they may write.
    ///
    /// If Oak treats an argument as ordinary on every path and scans it
    /// at this call, a helper call in it can have effects even when the
    /// scan discards its value (see [`ResultUse::Argument`]). Only calls and
    /// identifiers requested in `visited` supply results, keyed by their
    /// ranges without surrounding parentheses. A delayed or disputed
    /// argument supplies no operand and doesn't qualify for this exception
    /// to delayed writes.
    fn scan_call_arguments(
        &mut self,
        call: &RCall,
        arguments: Option<Vec<ArgumentEffect>>,
        selection: EffectSelection,
        visited: &FxHashSet<TextRange>,
    ) -> VisitedOperands {
        let mut operands = VisitedOperands::default();
        let Ok(args) = call.arguments() else {
            return operands;
        };
        // Most calls read no result, so skip the range computation.
        let wanted = |value: &AnyRExpression| {
            if visited.is_empty() {
                return None;
            }
            let range = strip_parentheses(value.clone())
                .syntax()
                .text_trimmed_range();
            visited.contains(&range).then_some(range)
        };
        let items = args.items();
        let string_sites: Vec<_> = self
            .records
            .call_records
            .get(&call.syntax().text_trimmed_range())
            .map(|record| record.lookups.iter().map(|lookup| lookup.site).collect())
            .unwrap_or_default();
        let Some(arguments) = arguments else {
            for arg in items.iter().flatten() {
                if let Some(value) = arg.value() {
                    let wanted = wanted(&value);
                    let target = match wanted {
                        Some(_) => ResultUse::Operand,
                        None => ResultUse::Argument,
                    };
                    let result = self.scan_ordinary_argument(&value, target);
                    if let (Some(range), Some(result)) = (wanted, result) {
                        operands.insert(range, result);
                    }
                    self.record_string_lookup(&value, &string_sites);
                }
            }
            return operands;
        };
        let actuals: Vec<_> = arguments
            .into_iter()
            .map(|argument| {
                let placement = if argument.elsewhere {
                    ActualPlacement::Unidentified
                } else if argument.uncertain &&
                    (selection == EffectSelection::Disputed ||
                        argument.order == ArgumentOrder::AfterEnvironment)
                {
                    ActualPlacement::Disputed
                } else {
                    ActualPlacement::Selected
                };
                Actual {
                    uncertain: argument.uncertain,
                    delayed_value: argument.delayed_value,
                    unplaced: argument.unplaced,
                    effect: argument.effect,
                    placement,
                    before_code: !argument.uncertain && argument.order == ArgumentOrder::BeforeCode,
                    competitor_catches_return: argument.competitor_catches_return,
                    also_captured: argument.also_captured,
                }
            })
            .collect();
        for (value, actual) in Actual::in_order(&items, &actuals) {
            let elsewhere = actual.placement == ActualPlacement::Unidentified;
            let effect = &actual.effect;
            // A lazy body in an environment Oak doesn't identify is analyzed
            // in a nested scope, but R may run it later in the caller's frame,
            // as `withr::defer(x <- 1, envir = e)` does when `e` is that frame.
            let unplaced_lazy_body = elsewhere &&
                matches!(
                    effect,
                    Some(ResolvedArgumentEffect::EvalQ {
                        timing: EvalTiming::Lazy,
                        ..
                    })
                );
            // Lookups in an eager body that runs in an environment Oak doesn't
            // identify start in that environment, which may bind any function
            // to a name the body calls, so the body may write names Oak can't
            // identify.
            let unplaced_eager_body = elsewhere &&
                matches!(
                    effect,
                    Some(ResolvedArgumentEffect::EvalQ {
                        timing: EvalTiming::Eager,
                        ..
                    })
                );
            let enter = |visit: Visit| visit.actual(actual, selection);
            self.visiting(enter, |this| {
                LoopVisitor::<Scan>::in_treatment(this, actual.treatment(), &value, |this| {
                    if elsewhere {
                        this.scan.write_summaries.push(NameSet::default());
                        let returned = this.visiting(Visit::unordered, |this| {
                            this.scan_argument(&value, actual, ResultUse::Discarded, &mut None)
                        });
                        if unplaced_eager_body {
                            this.unknown_write();
                        }
                        if unplaced_lazy_body {
                            this.veto_argument_writes(&value);
                            this.record_unplaced_lazy_bindings(&value);
                        }
                        let writes = this.scan.write_summaries.pop().unwrap_or_default();
                        if actual.unplaced {
                            this.note_unplaced_writes(&writes);
                        }
                        this.invalidate_writes(&writes);
                        // Without a lookup point, the body's writes may affect
                        // the caller on either path. Invalidate the same names
                        // on early return as on fallthrough.
                        if let Some(mut returned) = returned {
                            let live =
                                std::mem::replace(&mut this.scan.bound_so_far, returned.bindings);
                            this.invalidate_writes(&writes);
                            returned.bindings =
                                std::mem::replace(&mut this.scan.bound_so_far, live);
                            this.forward_return(returned);
                        }
                    } else {
                        // Another candidate may run the argument elsewhere. The
                        // writes it would make there are those of its syntax.
                        if actual.unplaced {
                            this.note_unplaced_writes(&frame_writes(&value, &this.resolver));
                        }
                        let (operand, target) = if actual.supplies_operand() {
                            match wanted(&value) {
                                Some(range) => (Some(range), ResultUse::Operand),
                                None => (None, ResultUse::Argument),
                            }
                        } else {
                            (None, ResultUse::Discarded)
                        };
                        let mut result = None;
                        let returned = this.scan_argument(&value, actual, target, &mut result);
                        if let (Some(range), Some(result)) = (operand, result) {
                            operands.insert(range, result);
                        }
                        stdext::soft_assert!(returned.is_none());
                        // The walk records lookups only at ordinary arguments.
                        if actual.effect.is_none() {
                            this.record_string_lookup(&value, &string_sites);
                        }
                    }
                    this.exit_if_competitor_forces(&value, actual);
                })
            });
        }
        let record = self
            .records
            .call_records
            .entry(call.syntax().text_trimmed_range())
            .or_default();
        record.arguments = ArgumentEffects::Scanned(actuals);
        operands
    }

    /// After `if (k) quote <- identity`, `quote(return(1))` may leave the
    /// enclosing function or evaluated body. The scan indexes the argument
    /// as quoted, so it would miss the exit through `identity()`.
    ///
    /// For a disputed quoted or deferred argument, keep both fallthrough
    /// and a possible exit from the call site after applying the argument's
    /// write vetoes. Neither pass needs to visit the argument a second time.
    ///
    /// With a return target, `has_no_transfer_syntax()` rules out an exit
    /// only when it finds neither a call nor a `repeat`. Even `quote(g())`
    /// gets a possible exit because syntax alone can't rule out `g()` as
    /// an alias for `return()`. This check assumes no particular binding
    /// for `g()`, so it reports no ambiguity about that binding.
    fn exit_if_competitor_forces(&mut self, value: &AnyRExpression, actual: &Actual) {
        if !actual.uncertain ||
            !actual.is_unvisited_at_call() ||
            self.scan.cursor.dead ||
            !LoopVisitor::<Scan>::has_return_target(self) ||
            LoopVisitor::<Scan>::has_no_transfer_syntax(self, value)
        {
            return;
        }
        self.records
            .competitor_exits
            .insert(value.syntax().text_trimmed_range());
        self.include_returned_value(FlowValue::unknown());
        LoopVisitor::<Scan>::return_early(self, Transfer::Possible);
    }

    /// A lookup at a string needs the attach candidates at its position, as
    /// an identifier records them when scanned.
    fn record_string_lookup(&mut self, value: &AnyRExpression, sites: &[TextRange]) {
        let site = strip_parentheses(value.clone());
        if matches!(site, AnyRExpression::AnyRValue(AnyRValue::RStringValue(_))) &&
            sites.contains(&site.syntax().text_trimmed_range())
        {
            self.record_attach_candidates(site.syntax());
        }
    }

    /// Return the argument's result when `target` is
    /// [`ResultUse::Operand`].
    fn scan_ordinary_argument(
        &mut self,
        value: &AnyRExpression,
        target: ResultUse,
    ) -> Option<FlowValue> {
        LoopVisitor::<Scan>::in_region(self, Evaluation::PossibleArgument, value, |this| {
            this.scan_operand(value, target)
        })
    }

    /// Both [`ResultUse::Argument`] and [`ResultUse::Operand`] make the
    /// argument live at the call site without making its writes eager.
    /// Oak can enter `g()` for its effects in `h(g())`, `h({ g() })` or
    /// `h(1 + g())` even when it discards the result.
    ///
    /// Only [`ResultUse::Operand`] keeps a value from this visit. A direct
    /// call supplies its result and an identifier supplies its value after
    /// the preceding arguments run. Either can be parenthesized.
    fn scan_operand(&mut self, value: &AnyRExpression, target: ResultUse) -> Option<FlowValue> {
        if !target.runs_at_call() {
            let enter = |visit: Visit| visit.promise().live(None);
            self.visiting(enter, |this| this.scan_expression(value));
            return None;
        }
        let enter = |visit: Visit| visit.promise().live(Some(LivePromise::Argument));
        self.visiting(enter, |this| match strip_parentheses(value.clone()) {
            AnyRExpression::RCall(call) => {
                let result = this.scan_call(&call, target);
                matches!(target, ResultUse::Operand).then_some(result)
            },
            AnyRExpression::RIdentifier(identifier) if matches!(target, ResultUse::Operand) => {
                this.scan_expression(value);
                Some(this.operand_value(&identifier))
            },
            _ => {
                this.scan_expression(value);
                None
            },
        })
    }

    /// The value of `identifier` where its argument runs, after the writes
    /// of the arguments written before it. As for a call's result, keep
    /// only the lookups where scan order or reachability rules out the
    /// value. The reader that consumes the value records the read (see
    /// `take_actual()` and `ScopeContext::visited_operand()`), so a visit
    /// whose value is discarded reads nothing.
    fn operand_value(&self, identifier: &RIdentifier) -> FlowValue {
        let name = identifier.name_text();
        let value = within_value_budget(self.scan.bound_so_far.alias(&name, self.scan.visit.order));
        if self.can_store_result(ResultUse::Operand) {
            return value;
        }
        FlowValue::Other(CalleeKind::Unknown, value.into_lookups())
    }

    /// Only a disputed return in an unidentified environment needs more
    /// work from the caller. See [`Self::pass_on_return()`].
    ///
    /// `result` receives the argument's result if it is a certain,
    /// ordinary argument that `target` reads (see `scan_operand()`).
    fn scan_argument(
        &mut self,
        value: &AnyRExpression,
        actual: &Actual,
        target: ResultUse,
        result: &mut Option<FlowValue>,
    ) -> Option<ScanPredecessor> {
        if !actual.uncertain {
            return self.scan_chosen_argument(value, actual, target, result);
        }
        // If another callee might receive a promise, its writes can outlive
        // this call. For a selected capture or deferred body whose syntax is
        // not visited now, also account for the alternate's named targets.
        if actual.is_unvisited_at_call() {
            self.veto_argument_writes(value);
        }
        self.visiting(Visit::promise, |this| {
            this.scan_chosen_argument(value, actual, ResultUse::Discarded, &mut None)
        })
    }

    fn scan_chosen_argument(
        &mut self,
        value: &AnyRExpression,
        actual: &Actual,
        target: ResultUse,
        result: &mut Option<FlowValue>,
    ) -> Option<ScanPredecessor> {
        let end = value.syntax().text_trimmed_range().end();
        let boundary = LoopVisitor::<Scan>::boundary_at_call(self, actual.return_boundary());
        match &actual.effect {
            // A delayed value has no scope of its own. Nested `source()`
            // calls still need to know their imports may never take effect.
            None => {
                let enter = |visit: Visit| visit.value(actual.delayed_value);
                self.visiting(enter, |this| {
                    LoopVisitor::<Scan>::in_region(
                        this,
                        Evaluation::PossibleArgument,
                        value,
                        |this| {
                            let (value, returned) = LoopVisitor::<Scan>::in_return_boundary(
                                this,
                                boundary,
                                end,
                                |this| this.scan_operand(value, target),
                            );
                            *result = value;
                            this.pass_on_argument_return(returned, actual)
                        },
                    )
                })
            },
            // Quoted argument: only the unquoted holes are live. Scan these,
            // suppress the rest.
            Some(ResolvedArgumentEffect::Quote { holes }) => {
                for hole in holes {
                    LoopVisitor::<Scan>::visit_hole(self, hole);
                }
                None
            },
            Some(ResolvedArgumentEffect::EvalQ { env, timing }) => match (env, timing) {
                // Calls like `evalq()`. `evalq(expr)` runs its body at
                // the call site in the current frame, so the body
                // continues the frame's statements. Its writes are the
                // frame's own and outlive the call, unlike those of
                // `local()`. The body catches `return()`, as `eval()`
                // does, but a `break` in it reaches a loop around the
                // call. An `on.exit()` hook registered in the body runs
                // when the evaluation returns (see
                // `invalidate_exit_hook_writes()`).
                //
                // Other shapes may select another environment, so
                // withhold reads inside and record that the write set may be incomplete.
                //
                // If a competing callee forces an ordinary argument,
                // `return()` leaves the enclosing target instead. Neither
                // treatment adds a frame to remove before forwarding.
                (EvalEnv::Current, EvalTiming::Eager) => {
                    let watermark = self.scan.deferred_bodies.len();
                    LoopVisitor::<Scan>::in_region(
                        self,
                        actual.evaluation(*env, *timing),
                        value,
                        |this| {
                            let ((), mut returned) = LoopVisitor::<Scan>::in_return_boundary(
                                this,
                                boundary,
                                end,
                                |this| this.scan_expression(value),
                            );
                            this.invalidate_exit_hook_writes(
                                watermark,
                                returned.as_mut().map(|returned| &mut returned.bindings),
                            );
                            this.pass_on_argument_return(returned, actual)
                        },
                    )
                },

                // Calls like `on_load()`. Its body runs later and binds
                // into the owner scope, so we queue it and scan it at the
                // end of this scan unit, once the owner's lexical
                // environment is fully known. See `scan_deferred_bodies()`.
                // Withhold inherited values because names may be rebound
                // before execution. Preserve the call site's evaluation order.
                (EvalEnv::Current, EvalTiming::Lazy) => {
                    let entry = self.body_scan(value.syntax());
                    self.scan.deferred_bodies.push(DeferredBody {
                        dead: self.scan.cursor.dead,
                        body: value.clone(),
                        entry,
                        visit: self.scan.visit,
                    });
                    None
                },

                // Calls like `local()`. Its body runs eagerly at the call
                // site. The scan pushes a child frame onto `bound_so_far`
                // so lookup can continue in the caller's frame for names
                // the body doesn't bind. The walk gets the body's binding
                // sites from `eager_bindings`.
                // No `record_enclosing_flow()`: eager `Nested` bodies are
                // never scanned at walk time, so nothing would read it.
                //
                // A fresh child frame can read the caller's bindings without
                // overwriting them. `leave_block()` drops private writes but
                // invalidates caller values that `<<-` or another untracked
                // write may have changed.
                //
                // Otherwise the block may run in the caller's frame.
                // `leave_shared_block()` then invalidates even values an
                // ordinary `<-` in the block may have overwritten. If the
                // environment is unidentified, the scan also withholds
                // values inside the block.
                (EvalEnv::Nested, EvalTiming::Eager) => {
                    let fresh_frame =
                        actual.placement == ActualPlacement::Selected && !actual.uncertain;
                    let range = value.syntax().text_trimmed_range();
                    // Even a block that may share the caller's frame has
                    // its own written scope, in which the walk indexes its
                    // bindings.
                    let id = self.scan.frames.fresh();
                    self.scan
                        .bound_so_far
                        .push_frame(fresh_frame, id, WrittenScope::Block(range));
                    self.scan.write_summaries.push(NameSet::default());

                    let watermark = self.scan.deferred_bodies.len();
                    self.scan.open_scopes.push(OpenScope {
                        kind: actual.placement.nested_scope(EvalTiming::Eager),
                        bindings: BindingSites::new(),
                        frame: fresh_frame.then_some(range),
                    });
                    // Join the block's returns before running exit hooks.
                    // If a competing callee forces an ordinary argument,
                    // keep a copy for the enclosing target. It must include
                    // the hooks' effects but not the block's frame.
                    let returned = LoopVisitor::<Scan>::in_region(
                        self,
                        actual.evaluation(*env, *timing),
                        value,
                        |this| {
                            let ((), mut returned) = LoopVisitor::<Scan>::in_return_boundary(
                                this,
                                boundary,
                                end,
                                |this| this.scan_expression(value),
                            );

                            // Drain deferred bodies before popping this frame
                            // so their bindings belong to it, not its parent.
                            this.scan_deferred_bodies_reaching(
                                watermark,
                                returned.as_mut().map(|returned| &mut returned.bindings),
                            );
                            returned
                        },
                    );

                    let returned = if fresh_frame {
                        stdext::soft_assert!(returned.is_none());
                        self.leave_block();
                        None
                    } else {
                        let returned = self.leave_shared_block(
                            actual.placement == ActualPlacement::Unidentified,
                            returned,
                        );
                        self.pass_on_return(returned, actual)
                    };
                    if let Some(scope) = self.scan.open_scopes.pop() {
                        // A block whose environment Oak doesn't identify may
                        // run in the caller's frame, so each name it binds is
                        // a possible binding of the caller, with its site as
                        // evidence for ambiguity diagnostics.
                        if actual.placement == ActualPlacement::Unidentified {
                            for (name, site, competitor) in scope.bindings.sites() {
                                self.record_sites(name.clone(), site, competitor);
                            }
                        }
                        self.records.eager_bindings.insert(range, scope.bindings);
                    }
                    returned
                },

                // Calls like `reactive()`. Its body runs at an unknown
                // later time, so it's a child scope scanned when the walk
                // enters it. Record the names it inherits for its callee
                // resolution, same as a function body.
                (EvalEnv::Nested, EvalTiming::Lazy) => {
                    self.record_enclosing_flow(value.syntax());
                    None
                },
            },
        }
    }

    /// Forward a disputed return to the enclosing target unless the body's
    /// environment is unidentified. In that case [`Self::scan_call_arguments()`]
    /// must first invalidate the values the body may have overwritten.
    fn pass_on_return(
        &mut self,
        returned: Option<ScanPredecessor>,
        actual: &Actual,
    ) -> Option<ScanPredecessor> {
        let returned = returned?;
        if actual.placement == ActualPlacement::Unidentified {
            return Some(returned);
        }
        self.forward_return(returned);
        None
    }

    /// Send a copy of the returns from a disputed argument to the enclosing
    /// target. The scan doesn't keep the values the copied paths return, so
    /// the helper being evaluated returns an unknown value on them.
    fn forward_return(&mut self, returned: ScanPredecessor) {
        self.include_returned_value(FlowValue::unknown());
        LoopVisitor::<Scan>::forward_return(self, returned);
    }

    /// Whether a value returned here reaches the return target of the
    /// helper being evaluated. An isolated region such as a hook replaces
    /// the target without opening one, and a nested target sets the values
    /// aside (see `open_return_target()`).
    fn collects_returned_values(&mut self) -> bool {
        self.scan.returned_values.is_some() &&
            !self.scan.cursor.dead &&
            LoopVisitor::<Scan>::has_return_target(self)
    }

    fn include_returned_value(&mut self, value: FlowValue) {
        if !self.collects_returned_values() {
            return;
        }
        if let Some(returned) = &mut self.scan.returned_values {
            returned.include(value);
        }
    }

    /// For a call, use its visit's result so its effects run only once.
    /// Read an identifier at its visit too, after the arguments written
    /// before it have run: in `h(g(), p)`, `p` sees what `g()` writes.
    /// Read any other argument, such as a constant or a function literal,
    /// at the start of the call.
    ///
    /// In `source(h(function() ...))` the argument's writes are delayed,
    /// but the literal still captures the caller's frame. If invoked, its
    /// body runs under that frame. In contrast, an assignment identifies
    /// a literal only in an ordered frame (see `assignment_value()`).
    pub(super) fn read_actual(&mut self, value: &AnyRExpression) -> ActualValue {
        match strip_parentheses(value.clone()) {
            AnyRExpression::RCall(call) => ActualValue::Visited(call.syntax().text_trimmed_range()),
            AnyRExpression::RIdentifier(identifier) => {
                ActualValue::VisitedName(identifier.syntax().text_trimmed_range())
            },
            AnyRExpression::RFunctionDefinition(function) => {
                ActualValue::Read(FlowValue::Function(KnownFunction {
                    range: function.syntax().text_trimmed_range(),
                    frame: self.scan.bound_so_far.current_frame(),
                }))
            },
            value => ActualValue::Read(self.assignment_value(&value)),
        }
    }

    /// The value of `actual`. An actual the arguments didn't visit as an
    /// operand, because it may not run at the call, gives an unknown value.
    /// An identifier's read counts here, where its value is used.
    pub(super) fn take_actual(
        &mut self,
        actual: ActualValue,
        operands: &mut VisitedOperands,
    ) -> FlowValue {
        let range = match actual {
            ActualValue::Read(value) => return value,
            ActualValue::Visited(range) => {
                return operands.take(range).unwrap_or_else(FlowValue::unknown);
            },
            ActualValue::VisitedName(range) => range,
        };
        let value = operands.take(range).unwrap_or_else(FlowValue::unknown);
        #[cfg(feature = "testing")]
        if let FlowValue::Static(data) = &value {
            ScanBindings::new(self).record_static_read(range, data.value());
        }
        value
    }

    /// Inside a possible argument, even a return that [`Self::pass_on_return()`]
    /// defers must count as a transfer so the unforced path survives.
    fn pass_on_argument_return(
        &mut self,
        returned: Option<ScanPredecessor>,
        actual: &Actual,
    ) -> Option<ScanPredecessor> {
        let deferred = self.pass_on_return(returned, actual);
        if deferred.is_some() {
            LoopVisitor::<Scan>::defer_forward(self);
        }
        deferred
    }

    /// Flag a `library()`/`require()` attach whose package doesn't resolve.
    /// Its NSE annotations, if it has any, can't be looked up, so effect
    /// ambiguity diagnostics for calls it would have annotated go silent
    /// instead of firing; this stands in for that missing signal.
    fn record_uninstalled_package(&mut self, package: String, call_range: TextRange) {
        self.records
            .diagnostics
            .push(SemanticDiagnostic::UninstalledPackage {
                package,
                range: call_range,
            });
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

    /// R runs `on.exit()` hooks when a `Current + Eager` evaluation such as
    /// `evalq()` returns. Oak scans them at the end of the scan unit (see
    /// [`Self::scan_deferred_bodies()`]). Until then, treat names written by
    /// live hooks queued since `watermark` as possible writes in the current
    /// frame. A hook's `<-` writes only that frame. Marking it untracked as
    /// [`Self::invalidate_value()`] does would invalidate the name outside
    /// the function too.
    ///
    /// The queue doesn't distinguish exit hooks from later work such as
    /// `on_load()`, so both can cost us an exact value here. Conversely,
    /// `frame_writes()` sees only syntax. It misses computed targets such as
    /// `assign(nm, v)` and package attaches, so Oak may still trust a value
    /// or callee the hook changes.
    ///
    /// Apply the same writes to `forwarded`. If a competing callee forces
    /// an ordinary argument, its return reaches the enclosing target, and
    /// the hooks run on that path too.
    fn invalidate_exit_hook_writes(&mut self, watermark: usize, forwarded: Option<&mut FlowState>) {
        let mut writes = NameSet::default();
        for hook in self
            .scan
            .deferred_bodies
            .get(watermark..)
            .unwrap_or_default()
        {
            if !hook.dead {
                writes.extend(frame_writes(&hook.body, &self.resolver));
            }
        }
        self.possible_writes(&writes);
        if let Some(forwarded) = forwarded {
            std::mem::swap(&mut self.scan.bound_so_far, forwarded);
            self.possible_writes(&writes);
            std::mem::swap(&mut self.scan.bound_so_far, forwarded);
        }
    }

    fn possible_writes(&mut self, writes: &NameSet) {
        if writes.is_incomplete() {
            self.unknown_write();
        }
        for name in writes.names() {
            self.possible_write_in(TrackedFrame::Current, name);
        }
    }

    /// Scan a binary operator for an assign effect (e.g. magrittr's `x %<>% f()`)
    fn scan_operator_assign(&mut self, bin: &RBinaryExpression) {
        let (bindings, disputed) = match self.resolve_operator_assign(bin) {
            None => return,
            Some(AssignOutcome::Unplaced) => {
                self.unknown_write();
                return;
            },
            Some(AssignOutcome::MaybeTarget) => {
                self.invalidate_target(bin.left().ok().as_ref());
                return;
            },
            Some(AssignOutcome::Placed(bindings, disputed)) => (bindings, disputed),
        };
        self.record_assignments(bin.syntax().text_trimmed_range(), bindings, disputed);
    }

    /// A competing callee can leave the entry binding intact. Keep the
    /// assignment for navigation without making it a definite overwrite.
    ///
    /// With [`AssignBinding::inherits`], the write may reach an enclosing
    /// frame. Mark it untracked so each block it escapes invalidates the
    /// name on exit. [`Self::note_assign_target()`] reports the name as a
    /// `<<-` target.
    fn record_assignments(
        &mut self,
        range: TextRange,
        bindings: Vec<AssignBinding>,
        disputed: bool,
    ) {
        let coverage = (!disputed).then_some(PathCoverage::Full);
        for binding in bindings {
            if disputed {
                self.possible_write_in(TrackedFrame::Current, &binding.name);
                if !self.scan.cursor.dead {
                    self.record_binding_site(binding.name.clone(), EffectSite::Unconfirmed);
                }
            } else {
                self.record_binding(binding.name.clone(), range, |_| FlowValue::unknown());
            }
            if binding.inherits {
                self.mark_untracked(&binding.name);
            }
            self.records
                .call_records
                .entry(range)
                .or_default()
                .assign
                .push((binding, coverage));
        }
    }

    /// Report where an `Assign` call may write `name`, whether or not it
    /// publishes a binding. A call that selects the global environment
    /// writes there, and one whose environment the scan can't identify
    /// writes an unplaced frame. Any target but the caller's frame makes the
    /// name a `<<-` target, as for a literal name in
    /// `super_targets::collect()`, which can't evaluate `nm` in `nm <- "p";
    /// assign(nm, v, envir = environment(), inherits = TRUE)`. The scan
    /// withholds the value of `p` from here on, and a file sourcing this one
    /// privately learns that the write may land outside its frame even if
    /// this file later binds `p` itself.
    fn note_assign_target(&mut self, name: Option<&str>, target: AssignTarget) {
        match target {
            AssignTarget::Global => self.note_global_write(name),
            AssignTarget::Unknown => {
                if name.is_none() {
                    self.count_unnamed_unplaced_write();
                }
                self.note_unplaced_write(name);
            },
            AssignTarget::Caller | AssignTarget::Enclosing => {},
        }
        if target == AssignTarget::Caller || self.scan.cursor.dead {
            return;
        }
        if let Some(name) = name {
            self.scan.super_targets.insert(name);
        }
    }

    /// Record which package binds a `<<-` target, for the walk's locked
    /// check. Use the site's attach context: inherited attaches plus
    /// those earlier in this scan unit. Attaches in other lazy units are
    /// excluded because their execution order relative to `<<-` is unknown.
    ///
    /// This runs for every `<<-`, even though the walk only consults the
    /// answer when no lexical target is found. Which ancestor binding is the
    /// target is only decided in the walk.
    fn scan_super_binding_package(&mut self, name: &str, range: TextRange) {
        let attached = self.scan.attach_search_path();
        if let Some(package) = self.resolver.binding_package(name, &attached) {
            self.records.super_binding_packages.insert(range, package);
        }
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

    /// Resolve one path and apply each target's effects in load order.
    /// A file yields at most one target, a directory one per indexed R
    /// file. An unresolved path or a deferred reload of the file being
    /// indexed yields no targets. The flag is `true` for a file and
    /// `false` for a directory, regardless of the number of targets.
    fn scan_source_call(
        &mut self,
        sourced: &SourcePath,
        source_range: TextRange,
        env: SelectedEnv,
        destination: SourceDestination,
        coverage: Option<PathCoverage>,
    ) -> (Vec<SourcedTarget>, bool) {
        // A function can source its own file without creating a load-time
        // cycle. Evaluating a helper doesn't imply a load-time call. The
        // scan can also enter a helper inside an uncalled function.
        let context = if self.in_eager_attach_flow() {
            SourceContext::Loading
        } else {
            SourceContext::Deferred
        };

        // FileOrDir prefers a file. A directory with only one entry is
        // still a directory, not a direct call of that file. Only a missing
        // file falls back to a directory: a deferred reload names this file.
        let (resolutions, is_file) = match sourced.target {
            SourceTarget::Dir(walk) => {
                (self.resolver.resolve_source_dir(&sourced.path, walk), false)
            },
            SourceTarget::File | SourceTarget::FileOrDir(_) => {
                match self.resolver.resolve_source(&sourced.path, context) {
                    Ok(resolution) => (vec![resolution], true),
                    Err(SourceMiss::DeferredSelf) => {
                        log::trace!(
                            "Source call at {source_range:?}: {:?} reloads the file being indexed from deferred code, which isn't followed",
                            sourced.path
                        );
                        self.scan.deferred_self_reload.get_or_insert(source_range);
                        return (Vec::new(), true);
                    },
                    Err(SourceMiss::NotFound) => match sourced.target {
                        SourceTarget::FileOrDir(walk) => {
                            (self.resolver.resolve_source_dir(&sourced.path, walk), false)
                        },
                        _ => (Vec::new(), true),
                    },
                }
            },
        };
        if resolutions.is_empty() {
            log::trace!(
                "Source call at {source_range:?}: no indexed R file resolved for {:?}",
                sourced.path
            );
        }

        let targets = resolutions
            .into_iter()
            .map(|resolution| {
                self.note_sourced_global_writes(&resolution, env);
                self.record_source_resolution(resolution, source_range, env, destination, coverage)
            })
            .collect();
        (targets, is_file)
    }

    /// The body's own scan may not resolve a path that a helper call did.
    /// Add those files as possible imports at `range`, a `source()` or a
    /// call that entered a helper. Oak may not have seen every call, so an
    /// observation cannot replace an earlier binding or establish a value
    /// or callee kind. Files this scan already resolved at the call, or
    /// imported through a helper it entered there, keep their ordinary
    /// coverage.
    ///
    /// The destination must match the body's global view or the same private
    /// frame (see [`Self::current_frame_identity()`]). If this scan found no
    /// destination, as for `source(path)` with an unknown `path`, use each
    /// observed destination the scan can identify. An explicitly untracked
    /// destination accepts no observations. Keep the observations for later
    /// visits in a loop.
    fn scan_observed_imports(&mut self, range: TextRange) {
        let Some(observations) = self.scan.observed_calls.get(&range) else {
            return;
        };
        if observations.imports.is_empty() || self.scan.invocation.is_some() {
            return;
        }
        let any_global = observations
            .imports
            .keys()
            .any(|file| file.frame == ObservedFrame::Global);
        let destination = self
            .records
            .call_records
            .get(&range)
            .and_then(|record| record.destination);
        // The evaluation found the global frame only where the file frame
        // is global, so the check here adds no dependency on loader
        // membership.
        let global = match destination {
            Some(SourceDestination::DeferredGlobal) => true,
            None => any_global && self.in_body_blocks() && self.resolver.file_frame_is_global(),
            Some(_) => false,
        };
        let private = match destination {
            Some(SourceDestination::Current) | None => self.current_frame_identity(),
            Some(_) => None,
        };
        let placement = |frame: ObservedFrame| match frame {
            ObservedFrame::Global => global.then_some(TrackedFrame::File),
            ObservedFrame::Private(frame) => {
                (private == Some(frame)).then_some(TrackedFrame::Current)
            },
        };

        // Fetch again: `file_frame_is_global()` above takes `&mut self`, and
        // calling it before the first fetch would read loader membership for
        // calls with no global observation.
        let Some(observations) = self.scan.observed_calls.get(&range) else {
            return;
        };
        let record = self.records.call_records.entry(range).or_default();
        let resolved: FxHashSet<_> = record
            .source
            .iter()
            .filter_map(|file| file.target.as_ref().map(|target| &target.url))
            .collect();
        // A helper this scan entered at the call imports into the same
        // global frame as the observed evaluations. A name it imports from
        // the same file at its exit needs no possible import. Any other
        // name still does, even from a file the helper sourced, since an
        // evaluation may source the file again after a later import
        // replaced that name.
        let entered: FxHashSet<(&Url, &str)> = match &record.invocation {
            Some(invocation) if global => invocation.exit_imports(),
            _ => FxHashSet::default(),
        };
        let added: Vec<ObservedImport> = observations
            .imports
            .iter()
            .filter(|(file, _)| placement(file.frame).is_some() && !resolved.contains(&file.url))
            .filter_map(|(file, names)| ObservedImport::without_global(file, names, &entered))
            .collect();

        let site = EffectSite::Witness(range);
        let kind = CalleeKind::Unknown;
        for import in &added {
            let Some(tracked) = placement(import.file.frame) else {
                continue;
            };
            for name in import.names.iter() {
                self.note_write_in(tracked, name);
                self.scan.bound_so_far.possible_write(
                    tracked,
                    name,
                    kind,
                    site,
                    Lookups::default(),
                );
                self.record_sites_in(
                    tracked,
                    name.clone(),
                    site,
                    kind.competes(UseKind::Function).then_some(site),
                );
            }
        }
        self.records
            .call_records
            .entry(range)
            .or_default()
            .observed_imports = added;
    }

    /// Match a private `source()` destination across a helper evaluation
    /// and the body's own scan by the range of the innermost open scope
    /// that owns bindings (see [`OpenScope::frame`]). With no such scope,
    /// use the function scope's range, which is [`frame_identity()`]. File scope and blocks whose frame may be
    /// shared or unidentified have no private frame identity.
    pub(super) fn current_frame_identity(&self) -> Option<TextRange> {
        let innermost = self
            .scan
            .open_scopes
            .iter()
            .rev()
            .find(|scope| scope.kind.owns_bindings());
        match innermost {
            Some(scope) => scope.frame,
            None => {
                let scope = &self.scopes[self.current_scope];
                (scope.kind == ScopeKind::Function).then_some(scope.range)
            },
        }
    }

    /// Where the selected environment is relative to the frame being scanned.
    fn source_destination(&self, env: SelectedEnv) -> SourceDestination {
        if env.is_caller(self.scan_scope_is_global()) {
            SourceDestination::Current
        } else if self.in_file_blocks() && self.resolver.file_frame_is_global() {
            SourceDestination::FileFrame
        } else if self.in_body_blocks() && self.resolver.file_frame_is_global() {
            SourceDestination::DeferredGlobal
        } else {
            SourceDestination::Untracked
        }
    }

    /// Whether only eager `Nested` blocks separate the call from file scope.
    /// A disputed block qualifies. If a global `source()` runs in it, the
    /// destination is still global. Coverage records whether the import is
    /// definite, independently of where it belongs.
    ///
    /// An unidentified environment, as in `with(e, ...)`, doesn't qualify
    /// because its scope is the distinct `ScopeKind::UnidentifiedNested`
    /// variant, not `ScopeKind::Nse(EvalEnv::Nested, _)`.
    fn in_file_blocks(&self) -> bool {
        self.current_scope == ScopeId::from(0) && self.in_eager_nested_blocks()
    }

    /// Whether only eager `Nested` blocks separate the call from the
    /// function body being scanned, as [`Self::in_file_blocks()`] requires
    /// for file scope. A helper evaluated in the body qualifies too: its
    /// body is scanned as such a block in the body's flow.
    fn in_body_blocks(&self) -> bool {
        self.scopes[self.current_scope].kind == ScopeKind::Function && self.in_eager_nested_blocks()
    }

    fn in_eager_nested_blocks(&self) -> bool {
        self.scan
            .open_scopes
            .iter()
            .all(|scope| scope.kind == ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager))
    }

    /// Whether a scope between the function body being scanned and the
    /// file scope may bind `name`, earlier or later than the body's
    /// definition. A lookup from the body then finds that binding before
    /// the global one.
    fn inherited_local_may_bind(&self, name: &str) -> bool {
        self.ancestor_scope_ids(self.current_scope)
            .skip(1)
            .take_while(|scope| *scope != ScopeId::from(0))
            .any(|scope| self.scope_binds_anywhere(scope, name))
    }

    /// Both forms of `source()` forward the file's [`WriteKinds::GLOBAL`]
    /// targets. A global `source()` also makes the file's own frame global,
    /// so its exports, non-exported writes and delayed writes count too.
    /// Calls in function bodies don't contribute to [`WriteKinds::GLOBAL`].
    fn note_sourced_global_writes(&mut self, resolution: &SourceResolution, env: SelectedEnv) {
        if self.scan.cursor.dead || self.current_scope != ScopeId::from(0) {
            return;
        }
        let writes = &resolution.writes;
        let kinds = match env {
            SelectedEnv::Global => {
                for (name, _) in &resolution.exports {
                    self.scan.global_writes.insert(name);
                }
                WriteKinds::NON_EXPORTED
                    .union(WriteKinds::LAZY)
                    .union(WriteKinds::GLOBAL)
            },
            SelectedEnv::Caller => WriteKinds::GLOBAL,
        };
        for (name, target_kinds) in writes.targets() {
            if target_kinds.intersects(kinds) {
                self.scan.global_writes.insert(name);
            }
        }
        if writes.incomplete().intersects(kinds) {
            self.scan.global_writes.mark_incomplete();
        }
    }

    /// `None` makes the global write report incomplete without discarding
    /// any known targets.
    fn note_global_write(&mut self, name: Option<&str>) {
        if self.scan.cursor.dead || self.current_scope != ScopeId::from(0) {
            return;
        }
        self.scan.escaping_effects += 1;
        match name {
            Some(name) => self.scan.global_writes.insert(name),
            None => self.scan.global_writes.mark_incomplete(),
        }
    }

    /// Note a write the scan can't place, which may land in any frame (see
    /// [`WriteKinds::UNPLACED`]). `None` stands for names the scan can't
    /// identify, without discarding any known targets.
    ///
    /// Every caller that an evaluation has suspended takes the write when it
    /// resumes (see `resume_caller()`), whatever scope makes it. Only
    /// top-level writes join the file's report: as for global writes, calls
    /// in function bodies don't contribute.
    fn note_unplaced_write(&mut self, name: Option<&str>) {
        if self.scan.cursor.dead {
            return;
        }
        for suspended in &mut self.scan.suspended_writes {
            match name {
                Some(name) => suspended.insert(name),
                None => suspended.mark_incomplete(),
            }
        }
        if self.current_scope != ScopeId::from(0) {
            return;
        }
        match name {
            Some(name) => self.scan.unplaced_writes.insert(name),
            None => self.scan.unplaced_writes.mark_incomplete(),
        }
    }

    /// Note the writes of code that runs, or that a competing callee may
    /// run, in an environment the scan can't identify.
    fn note_unplaced_writes(&mut self, names: &NameSet) {
        if names.is_incomplete() {
            self.count_unnamed_unplaced_write();
            self.note_unplaced_write(None);
        }
        for name in names.names() {
            self.note_unplaced_write(Some(name));
        }
    }

    /// An unplaced write to a name the scan can't identify may escape the
    /// frame (see `consume_entry_skip()`). The other unplaced writes already
    /// count: a named target where the scan invalidates it
    /// (`mark_untracked()`), and an unnamed write a sourced file reports
    /// through `escapes_unnamed` in `record_source_resolution()`.
    fn count_unnamed_unplaced_write(&mut self) {
        if !self.scan.cursor.dead {
            self.scan.escaping_effects += 1;
        }
    }

    /// Apply what running a sourced file writes. Its top-level code may
    /// modify some names and binds its exports, establishing the constants
    /// they hold when it ends. Its closures may assign their `<<-` targets at
    /// any later time, so these join the file's own `<<-` targets. Its
    /// delayed writes may assign their targets at any later time in the frame
    /// it runs in, so they veto those names there. A file with dynamic
    /// exports may bind any name, without invalidating known bindings.
    ///
    /// Constants describe the frame the sourced code runs in, so they are
    /// established only when the scan tracks that frame (see
    /// [`SourceDestination`]).
    ///
    /// When the file runs in a private frame, [`WriteKinds::GLOBAL`] marks
    /// names it may write elsewhere. The report doesn't say whether it also
    /// binds those names privately. The scan therefore treats each as a
    /// possible write in both frames and trusts no constant for either.
    ///
    /// Trust a constant or callee kind marked [`ExportFact::requires_global_frame`]
    /// only when the imports reach this file's frame and that frame is global.
    /// Keep the requirement on the imported fact. A call that selects the
    /// global environment, such as `source(p)`, adds the same requirement
    /// because its writes would bypass a private file frame.
    fn record_source_resolution(
        &mut self,
        resolution: SourceResolution,
        source_range: TextRange,
        env: SelectedEnv,
        destination: SourceDestination,
        coverage: Option<PathCoverage>,
    ) -> SourcedTarget {
        let SourceResolution {
            url,
            mut exports,
            packages,
            writes,
            constants,
            mut callees,
        } = resolution;
        // The scan treats file scope as global here. Only a source into
        // a nested caller needs separate handling for global writes.
        let private = destination == SourceDestination::Current && !self.scan_scope_is_global();
        // In a function body, `TrackedFrame::File` is the inherited frame,
        // which stands for the global frame as well as the frames between.
        let frame = match destination {
            SourceDestination::FileFrame | SourceDestination::DeferredGlobal => TrackedFrame::File,
            SourceDestination::Current | SourceDestination::Untracked => TrackedFrame::Current,
        };
        // A frame the scan doesn't track may still be reached by lookups
        // from here, so a delayed write landing there vetoes its target
        // file-wide, as a `<<-` target does.
        let (super_kinds, veto_kinds) = match destination {
            SourceDestination::Current |
            SourceDestination::FileFrame |
            SourceDestination::DeferredGlobal => (WriteKinds::SUPER, WriteKinds::LAZY),
            SourceDestination::Untracked => (
                WriteKinds::SUPER.union(WriteKinds::LAZY),
                WriteKinds::empty(),
            ),
        };
        let own_kinds = WriteKinds::NON_EXPORTED
            .union(WriteKinds::SUPER)
            .union(WriteKinds::LAZY)
            .union(WriteKinds::UNPLACED);
        let frame_kinds = if private {
            own_kinds
        } else {
            own_kinds.union(WriteKinds::GLOBAL)
        };
        // `note_sourced_global_writes()` reports a forwarded global write
        // as `GLOBAL`. When the frame write needs no summary to reach its
        // frame, keep a write that is only global out of the summary, so it
        // isn't also reported as `NON_EXPORTED`: a file sourcing this one
        // privately would then invalidate frames the write can't reach.
        let summarized_kinds =
            if destination != SourceDestination::Untracked && self.in_file_blocks() {
                own_kinds
            } else {
                frame_kinds
            };
        // An unplaced write, as in `assign("p", v, envir = e)` or
        // `evalq(p <- v, e)`, may land in the current frame or any frame
        // enclosing it, wherever the file runs. With a `FileFrame` or
        // `DeferredGlobal` destination, apply it to the current frame too.
        // On block exit, invalidate the values it could have changed in an
        // enclosing frame.
        //
        // With a `FileFrame` or `DeferredGlobal` destination, every other
        // kind lands in the global frame: the file runs in the global
        // environment, so its `<<-` and `inherits = TRUE` writes reach no
        // other frame. With a `Current` destination, `<<-` from the file's
        // closures and from its `local()` blocks, which `NON_EXPORTED`
        // includes, can reach frames enclosing the current one, so these
        // escape too. Delayed writes veto the name in the frame the file
        // runs in. Global writes are handled separately. With an untracked
        // destination, any of these writes could escape.
        let global_destination = matches!(
            destination,
            SourceDestination::FileFrame | SourceDestination::DeferredGlobal
        );
        let escape_kinds = match destination {
            SourceDestination::Current => WriteKinds::NON_EXPORTED
                .union(WriteKinds::SUPER)
                .union(WriteKinds::UNPLACED),
            SourceDestination::FileFrame | SourceDestination::DeferredGlobal => {
                WriteKinds::UNPLACED
            },
            SourceDestination::Untracked => frame_kinds,
        };
        for (name, kinds) in writes.targets() {
            if kinds.intersects(super_kinds) {
                self.scan.super_targets.insert(name);
            }
            if kinds.intersects(veto_kinds) {
                self.scan.bound_so_far.veto(frame, name);
            }
            if kinds.intersects(summarized_kinds) {
                self.possible_write_in(frame, name);
            } else if kinds.intersects(frame_kinds) {
                self.possible_write_unsummarized(frame, name);
            }
            if global_destination && kinds.contains(WriteKinds::UNPLACED) {
                self.possible_write_in(TrackedFrame::Current, name);
            }
            if kinds.contains(WriteKinds::UNPLACED) {
                self.note_unplaced_write(Some(name));
            }
            if kinds.intersects(escape_kinds) {
                self.mark_untracked(name);
            }
            if private && kinds.contains(WriteKinds::GLOBAL) {
                self.possible_write_in(TrackedFrame::Current, name);
                self.possible_global_write(name, kinds.contains(WriteKinds::LAZY));
            }
        }
        if writes.incomplete().intersects(super_kinds) {
            self.scan.super_targets.mark_incomplete();
        }
        if writes.incomplete().intersects(veto_kinds) {
            self.scan.bound_so_far.veto_all(frame);
        }
        if writes.incomplete().contains(WriteKinds::UNPLACED) {
            self.note_unplaced_write(None);
        }
        // A write the report can't name may escape the frame like the
        // named targets above.
        let escapes_unnamed = writes.incomplete().intersects(escape_kinds) ||
            (private && writes.incomplete().contains(WriteKinds::GLOBAL));
        if escapes_unnamed && !self.scan.cursor.dead {
            self.scan.escaping_effects += 1;
        }

        // Checking whether the file frame is global makes the index depend
        // on loader membership. Avoid that dependency here unless an imported
        // constant or callee kind needs the check.
        let qualified = constants
            .values()
            .any(|constant| constant.requires_global_frame) ||
            callees.values().any(|callee| callee.requires_global_frame);
        let global_frame = qualified &&
            match destination {
                SourceDestination::FileFrame | SourceDestination::DeferredGlobal => true,
                SourceDestination::Current => {
                    self.scan_scope_is_global() && self.resolver.file_frame_is_global()
                },
                SourceDestination::Untracked => false,
            };
        let selects_global = env == SelectedEnv::Global;

        // Sourced names originate in another file, so they have no binding site
        // here. Anchor the overwrite range at the `source()` call instead.
        // Cache caller-relative coverage so the walk uses the same decision.
        for (name, export_coverage) in &mut exports {
            let in_doubt = private && writes.kinds(name).contains(WriteKinds::GLOBAL);
            // A binding between the body and the global frame hides the
            // import from the body without undoing it, so the name stays
            // bound but neither its value nor its callee kind holds.
            let shadowed = destination == SourceDestination::DeferredGlobal &&
                self.inherited_local_may_bind(name);
            let tracked = destination != SourceDestination::Untracked && !in_doubt && !shadowed;
            let callee = callees.get(name).copied().unwrap_or_default();
            let kind = if tracked &&
                !self.is_vetoed_in(frame, name) &&
                self.scan.visit.order == ScanOrder::AtSite &&
                self.scan.visit.write_timing == EvalTiming::Eager
            {
                callee.holds_in(global_frame).copied().unwrap_or_default()
            } else {
                CalleeKind::Unknown
            };
            let kind_lookups =
                Lookups::requiring_global_frame(selects_global || callee.requires_global_frame);
            if destination == SourceDestination::Untracked {
                self.mark_untracked(name);
            }
            if !kind.skips(UseKind::Function) {
                callees.remove(name);
            }
            // Even full coverage in the sourced file can't rule out an
            // earlier binding here if the export may be global instead.
            *export_coverage = if in_doubt {
                None
            } else {
                compose_source_coverage(coverage, *export_coverage)
            };
            if *export_coverage != Some(PathCoverage::Full) {
                let site = EffectSite::from_coverage(*export_coverage, source_range);
                self.note_write_in(frame, name);
                self.scan
                    .bound_so_far
                    .possible_write(frame, name, kind, site, kind_lookups);
                self.record_sites_in(
                    frame,
                    name.clone(),
                    site,
                    kind.competes(UseKind::Function).then_some(site),
                );
                continue;
            }
            let constant = if tracked && self.scan.visit.order == ScanOrder::AtSite {
                constants.get(name).and_then(|constant| {
                    let value = constant.holds_in(global_frame)?;
                    Some((value, constant.requires_global_frame))
                })
            } else {
                None
            };
            let value = match constant {
                Some((value, requires_global_frame)) => FlowValue::Static(StaticValue::sourced(
                    value.clone(),
                    selects_global || requires_global_frame,
                )),
                None => FlowValue::Other(kind, kind_lookups),
            };
            self.record_binding_in(frame, name.clone(), source_range, |_| value);
        }

        if writes.has_dynamic_exports() {
            self.unknown_write();
        }

        let mut attaches = Vec::with_capacity(packages.len());
        for package in packages {
            // A function or lazy NSE scope has no pinned caller. Its
            // forwarded packages can mask a callee but cannot establish a
            // new declaration. File hooks share the file's arena scope.
            let mask_only = coverage == Some(PathCoverage::Full) &&
                self.scopes[self.current_scope].kind.is_lazy();
            // Full coverage applies only to paths that reach the call. A
            // forwarded attach can still end at the close of an `if` arm.
            let occurrence = self.record_attach(&package, source_range, coverage);
            if mask_only {
                self.scan.mask_only_attaches.insert(occurrence);
                self.scan.attached_so_far.include(AttachSite {
                    package: package.clone(),
                    range: source_range,
                    occurrence,
                });
            }
            attaches.push(AttachedPackage {
                package: package.into_boxed_str(),
                occurrence,
            });
        }
        SourcedTarget {
            url,
            exports,
            callees,
            attaches,
        }
    }

    /// Account for a global write reported by a file sourced into a private
    /// frame. If only eager blocks separate the call from a global file
    /// frame, the write can change that frame but not the intervening ones.
    /// This holds even for disputed blocks (see [`Self::source_destination()`]).
    /// In a function body of a script, the write changes the inherited
    /// frame, which stands for the global frame (see
    /// [`SourceDestination::DeferredGlobal`]).
    /// If the file frame is global but the scan can't update it directly,
    /// as in a hook, propagate the invalidation on each block exit. Without
    /// a tracked destination, a delayed write must veto the name file-wide.
    ///
    /// [`Self::note_sourced_global_writes()`] already reports the write as
    /// [`WriteKinds::GLOBAL`]. Adding it to the file frame's summary could
    /// also report it as [`WriteKinds::NON_EXPORTED`], making importers
    /// invalidate intervening frames the global write can't reach.
    fn possible_global_write(&mut self, name: &str, lazy: bool) {
        if !self.scan.cursor.dead {
            self.scan.escaping_effects += 1;
        }
        let in_blocks = self.in_file_blocks() || self.in_body_blocks();
        if in_blocks && self.resolver.file_frame_is_global() {
            self.possible_write_unsummarized(TrackedFrame::File, name);
            if lazy {
                self.scan.bound_so_far.veto(TrackedFrame::File, name);
            }
            return;
        }
        if self.current_scope == ScopeId::from(0) && self.resolver.file_frame_is_global() {
            self.mark_untracked(name);
        }
        if lazy {
            self.scan.super_targets.insert(name);
        }
    }

    /// Only fully covered attaches join the chosen order (see
    /// [`Self::replayed_attach_region()`]). An unconfirmed
    /// attach can still mask a callee but cannot witness a diagnostic, and
    /// it may attach a package other than `package`. An attach of a package
    /// already attached on every path leaves it in place, so it cannot
    /// change which function a later call finds.
    ///
    /// The returned ID links this evaluation to its `Attach` slot if the
    /// walk emits one.
    fn record_attach(
        &mut self,
        package: &str,
        range: TextRange,
        coverage: Option<PathCoverage>,
    ) -> AttachOccurrence {
        let status = if coverage.is_none() {
            AttachStatus::Unconfirmed
        } else if self
            .attached_before_here()
            .any(|attached| attached == package)
        {
            AttachStatus::Noop
        } else {
            AttachStatus::Confirmed
        };
        let occurrence = AttachOccurrence(self.scan.next_attach_occurrence);
        self.scan.next_attach_occurrence += 1;
        self.scan.attach_status.insert(occurrence, status);
        if !self.scopes[self.current_scope].kind.is_lazy() {
            self.scan.attached_anywhere.push(FileAttach {
                package: package.to_owned(),
                site: EffectSite::from_coverage(coverage, range),
                occurrence,
            });
        }
        let site = AttachSite {
            package: package.to_owned(),
            range,
            occurrence,
        };
        if coverage == Some(PathCoverage::Full) {
            self.scan
                .attached_so_far
                .push(site, &mut self.scan.chosen_chains);
        } else {
            self.scan.attached_so_far.unconfirmed(site);
        }
        occurrence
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

    /// Record a definite binding on the paths reaching this statement.
    ///
    /// `bound_so_far` always learns the name, so a later eager callee in this
    /// scope sees it shadowed. The name also routes into an owning scope's
    /// `bound_anywhere`, matching `add_definition`'s routing during the walk. It
    /// goes to the innermost open frame that owns its bindings (an eager
    /// `Nested` body like `local()`); a lazy frame owns nothing, so its names
    /// skip past it to the owner below. With no owning frame open, it lands in
    /// the arena `current_scope`, which always owns its bindings at scan time
    /// (the same invariant `scan_scope()` relies on).
    ///
    /// Plain assignments evaluate values, and sourced exports can supply
    /// constants. Other bindings pass `FlowValue::unknown()`.
    fn record_binding(
        &mut self,
        name: String,
        range: TextRange,
        evaluate: impl FnOnce(&mut Self) -> FlowValue,
    ) -> FlowValue {
        self.record_binding_in(TrackedFrame::Current, name, range, evaluate)
    }

    fn record_binding_in(
        &mut self,
        frame: TrackedFrame,
        name: String,
        range: TextRange,
        evaluate: impl FnOnce(&mut Self) -> FlowValue,
    ) -> FlowValue {
        if self.scan.cursor.dead {
            return FlowValue::unknown();
        }
        if names_unknown_binding(&name) {
            self.unknown_write();
        }
        // Register any outstanding write first. Assignment and source imports
        // then use the same rule; neither needs a separate write permission.
        self.note_write_in(frame, &name);
        let value = if self.binding_accepts_value_in(frame, &name) {
            evaluate(self)
        } else {
            FlowValue::unknown()
        };
        let site = if self.scan.visit.enclosing_selection == EffectSelection::Disputed {
            EffectSite::Unconfirmed
        } else {
            EffectSite::Witness(range)
        };
        self.scan
            .bound_so_far
            .bind(frame, name.clone(), value.clone(), site);
        let competitor = (value.kind().competes(UseKind::Function) || !value.lookups().is_empty())
            .then_some(site);
        self.record_sites_in(frame, name, site, competitor);
        value
    }

    fn record_binding_site(&mut self, name: String, site: EffectSite) {
        self.record_sites(name, site, Some(site));
    }

    fn record_sites(&mut self, name: String, site: EffectSite, competitor: Option<EffectSite>) {
        self.record_sites_in(TrackedFrame::Current, name, site, competitor);
    }

    /// The site must belong to the same scope as the definition. For a
    /// global `source()` in a script block, [`Self::walk_source_call()`]
    /// records the import in file scope, not in the block.
    ///
    /// In a function body, a tracked global import binds neither a local
    /// nor a name at file load time. Record it in `body_globals` instead of
    /// `bound_anywhere` so the walk can build the body's `GlobalView`. A
    /// function defined in the body can run after the import, so its scan
    /// still finds the import as a lazy shadow there.
    fn record_sites_in(
        &mut self,
        frame: TrackedFrame,
        name: String,
        site: EffectSite,
        competitor: Option<EffectSite>,
    ) {
        if frame == TrackedFrame::File {
            if self.in_file_blocks() {
                self.scan.bound_anywhere[ScopeId::from(0)].add(name, site, competitor);
            } else {
                stdext::soft_assert!(self.in_body_blocks());
                self.scan
                    .body_globals
                    .entry(self.current_scope)
                    .or_insert_with(BindingSites::new)
                    .add(name, site, competitor);
            }
            return;
        }
        for frame in self.scan.open_scopes.iter_mut().rev() {
            if frame.kind.owns_bindings() {
                frame.bindings.add(name, site, competitor);
                return;
            }
        }
        self.scan.bound_anywhere[self.current_scope].add(name, site, competitor);
    }

    /// Invalidate `name` without making it definitely bound. Use this when
    /// the scan can't confine a write to one tracked frame, as with `x <<- v`,
    /// `x[1] <<- v` or a write in an unidentified environment. The scan also
    /// treats writes with no indexed binding (`"x"[1] <- v`) this way.
    fn invalidate_value(&mut self, name: &str) {
        self.possible_write_in(TrackedFrame::Current, name);
        self.mark_untracked(name);
    }

    /// Each block the write may escape must invalidate `name` on exit
    /// (see [`Self::leave_block()`]). Don't mark a write that only changes
    /// or vetoes a binding in a known frame, even if that frame is outside
    /// the block.
    fn mark_untracked(&mut self, name: &str) {
        if self.scan.cursor.dead {
            return;
        }
        self.scan.escaping_effects += 1;
        self.scan.bound_so_far.mark_untracked(name);
    }

    /// A write of an unknown value that may bind `name` in `frame`.
    fn possible_write_in(&mut self, frame: TrackedFrame, name: &str) {
        if self.scan.cursor.dead {
            return;
        }
        self.summarize_write_in(frame, name);
        self.possible_write_unsummarized(frame, name);
    }

    /// Like [`Self::possible_write_in()`], but omit the write from the frame's
    /// summary when the file already reports it under another kind.
    fn possible_write_unsummarized(&mut self, frame: TrackedFrame, name: &str) {
        if self.scan.cursor.dead {
            return;
        }
        if names_unknown_binding(name) {
            self.unknown_write();
        }
        self.veto_delayed_write_in(frame, name);
        self.scan.bound_so_far.possible_write(
            frame,
            name,
            CalleeKind::Unknown,
            EffectSite::Unconfirmed,
            Lookups::default(),
        );
    }

    /// Invalidate the values of `names`, each as `invalidate_value()` does,
    /// and record an unknown write if the target list is incomplete.
    ///
    /// The scan couldn't place these writes, so they may also reach a
    /// caller an evaluation has set aside. Each such caller takes them when
    /// it resumes (see `resume_caller()`).
    fn invalidate_writes(&mut self, names: &NameSet) {
        if !self.scan.cursor.dead {
            for suspended in &mut self.scan.suspended_writes {
                suspended.extend(names.clone());
            }
        }
        if names.is_incomplete() {
            self.unknown_write();
        }
        for name in names.names() {
            self.invalidate_value(name);
        }
    }

    /// Record incomplete write information for consumers of the file's
    /// exports. Only named writes change lexical bindings and values.
    fn unknown_write(&mut self) {
        if self.scan.cursor.dead {
            return;
        }
        if let Some(summary) = self.scan.write_summaries.last_mut() {
            summary.mark_incomplete();
        }
        if self.scan.visit.write_timing == EvalTiming::Lazy {
            self.scan.bound_so_far.veto_all(TrackedFrame::Current);
        }
    }

    /// The argument may run after later assignments, so its possible writes
    /// veto those names rather than only invalidating their current values.
    fn veto_argument_writes(&mut self, value: &AnyRExpression) {
        if self.scan.cursor.dead {
            return;
        }
        let mut writes = frame_writes(value, &self.resolver);
        if writes.names().any(names_unknown_binding) {
            writes.mark_incomplete();
        }
        self.invalidate_writes(&writes);
        self.scan.bound_so_far.veto_names(writes);
    }

    /// Record the names `value` may bind, a lazy block whose environment Oak
    /// doesn't identify, as possible bindings of the current frame. The walk
    /// publishes the block's definitions to that frame when it reaches the
    /// block (see `add_possible_caller_definition()`), after the closures
    /// the frame defines before the block. Such a closure watches a name
    /// only when the frame binds it anywhere (`scope_binds_anywhere()`), so
    /// the scan records the names from the block's syntax.
    fn record_unplaced_lazy_bindings(&mut self, value: &AnyRExpression) {
        if self.scan.cursor.dead {
            return;
        }
        for name in frame_writes(value, &self.resolver).names() {
            self.record_binding_site(name.to_string(), EffectSite::Unconfirmed);
        }
    }

    /// Pass the write of `name` up and veto it if required. The caller
    /// updates its boundness.
    fn note_write(&mut self, name: &str) {
        self.note_write_in(TrackedFrame::Current, name);
    }

    /// A write to the file frame must bypass the block's summary because
    /// [`Self::leave_block()`] discards private writes.
    fn note_write_in(&mut self, frame: TrackedFrame, name: &str) {
        self.summarize_write_in(frame, name);
        self.veto_delayed_write_in(frame, name);
    }

    fn summarize_write_in(&mut self, frame: TrackedFrame, name: &str) {
        // In a lazy unit, `TrackedFrame::File` is the inherited seed, not the
        // file's frame, and the first summary is the unit's own. A global
        // write from a function body changes neither the body's frame nor a
        // block's, which are the frames its summaries describe.
        stdext::soft_assert!(
            frame == TrackedFrame::Current || self.in_file_blocks() || self.in_body_blocks()
        );
        if frame == TrackedFrame::File && !self.in_file_blocks() {
            return;
        }
        let summary = match frame {
            TrackedFrame::Current => self.scan.write_summaries.last_mut(),
            TrackedFrame::File => self.scan.write_summaries.first_mut(),
        };
        if let Some(summary) = summary {
            summary.insert(name);
        }
    }

    /// Forcing a promise can overwrite even a later assignment, so forgetting
    /// the current value alone isn't enough.
    fn veto_delayed_write_in(&mut self, frame: TrackedFrame, name: &str) {
        if self.scan.visit.write_timing == EvalTiming::Lazy {
            self.scan.bound_so_far.veto(frame, name);
        }
    }

    /// A hook starts from its own seed, not the owner's final bindings.
    /// Restore those bindings before applying the hook's possible writes
    /// to the owner's frame (see [`Self::leave_shared_frame()`]).
    ///
    /// Keep vetoes, possibly bound names and the hook-order uncertainty.
    /// Apply these to `forwarded` too, since the scan saved that return
    /// before running the hooks. The enclosing summary is a set, so it
    /// counts each write only once.
    fn leave_region(&mut self, outer: FlowState, forwarded: Option<&mut FlowState>) {
        let summary = self.scan.write_summaries.pop().unwrap_or_default();
        let inner = std::mem::replace(&mut self.scan.bound_so_far, outer);
        self.scan.bound_so_far.absorb(&inner);
        self.leave_shared_frame(&summary, inner.frame(TrackedFrame::Current), true);
        if let Some(forwarded) = forwarded {
            std::mem::swap(&mut self.scan.bound_so_far, forwarded);
            self.scan.bound_so_far.absorb(&inner);
            self.leave_shared_frame(&summary, inner.frame(TrackedFrame::Current), true);
            std::mem::swap(&mut self.scan.bound_so_far, forwarded);
        }
    }

    /// An eager block such as a disputed `local()` may run in the caller's
    /// frame. Pop only the block's frame. Restoring the caller's entry state
    /// would undo writes made directly to an enclosing frame, such as a
    /// global `source()` writing to the file frame.
    ///
    /// Set `may_share_callees` for an unidentified environment so the
    /// block's callee bindings count as possible bindings of the caller.
    ///
    /// The enclosing return target has no block frame. Remove it from
    /// `returned` as well as from the live state, preserving writes to
    /// outer frames in both. The enclosing summary is a set, so applying
    /// the same writes twice doesn't duplicate them.
    ///
    /// Both paths use the whole block's write summary. In a disputed
    /// `local({ if (k) return(1); p <- 2 })`, the scan invalidates `p`
    /// even on the return path, which skips the assignment.
    fn leave_shared_block(
        &mut self,
        may_share_callees: bool,
        returned: Option<ScanPredecessor>,
    ) -> Option<ScanPredecessor> {
        let summary = self.scan.write_summaries.pop().unwrap_or_default();
        let returned = returned.map(|mut returned| {
            let live = std::mem::replace(&mut self.scan.bound_so_far, returned.bindings);
            self.pop_shared_frame(&summary, may_share_callees);
            returned.bindings = std::mem::replace(&mut self.scan.bound_so_far, live);
            returned
        });
        self.pop_shared_frame(&summary, may_share_callees);
        returned
    }

    fn pop_shared_frame(&mut self, summary: &NameSet, may_share_callees: bool) {
        let frame = self.scan.bound_so_far.pop_frame();
        self.scan.bound_so_far.absorb_frame(&frame);
        self.leave_shared_frame(summary, &frame, may_share_callees);
    }

    /// Invalidate caller values the region may have overwritten and pass
    /// those writes to the enclosing region's summary. Use `summary` rather
    /// than just the final bindings so a branch dropped at a join can't
    /// leave a stale value in the caller.
    ///
    /// An untracked write such as `p <<- v` may reach beyond the caller,
    /// so it stays untracked. A veto alone doesn't imply escape. A delayed
    /// write can target the region's frame or the caller's, and the caller
    /// has already inherited the veto. Both cases count as possible writes
    /// without a known callee kind.
    fn leave_shared_frame(
        &mut self,
        summary: &NameSet,
        frame: &FrameBindings,
        share_callees: bool,
    ) {
        if summary.is_incomplete() {
            self.unknown_write();
        }
        for name in summary.names() {
            if frame.untracked_writes.has_named_target(name) {
                self.invalidate_value(name);
                continue;
            }
            if self.is_vetoed(name) {
                self.possible_write_in(TrackedFrame::Current, name);
                continue;
            }
            self.note_write(name);
            self.scan.bound_so_far.invalidate(name);
            if share_callees {
                if let Some(binding) = frame.callees.get(name) {
                    self.scan.bound_so_far.include_callee(name, binding.clone());
                }
            }
        }
    }

    /// Private bindings and their vetoes end with the block. An untracked
    /// write may have changed the caller's binding, and a delayed one may
    /// still overwrite a later assignment. Incomplete target lists also
    /// propagate so the file doesn't report all writes as known.
    fn leave_block(&mut self) {
        let summary = self.scan.write_summaries.pop().unwrap_or_default();
        let frame = self.scan.bound_so_far.pop_frame();
        if summary.is_incomplete() {
            self.unknown_write();
        }
        if frame.lazy_targets.is_incomplete() {
            self.scan.bound_so_far.veto_all(TrackedFrame::Current);
        }
        for name in frame.untracked_writes.names() {
            self.invalidate_value(name);
            if frame.lazy_targets.has_named_target(name) {
                self.scan.bound_so_far.veto(TrackedFrame::Current, name);
            }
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

    fn is_vetoed(&self, name: &str) -> bool {
        self.is_vetoed_in(TrackedFrame::Current, name)
    }

    fn is_vetoed_in(&self, frame: TrackedFrame, name: &str) -> bool {
        self.scan.bound_so_far.is_vetoed_in(frame, name) ||
            self.scan.super_targets.has_named_target(name)
    }

    /// For a name not definitely bound here, determine whether writes may
    /// make a bare call reach a different function than imports lookup finds.
    /// Unordered hooks and file-wide `<<-` targets prevent trusting the
    /// imported function, as does a region whose code may run again after
    /// a rebinding or in an environment the scan can't identify.
    ///
    /// A `true` result also keeps a call from entering a known helper, whose
    /// name is definitely bound here. A `false` result alone doesn't allow
    /// entry (see [`Self::plan_helper_entry()`]).
    pub(super) fn has_ordinary_rebinding(&self, sym: &str) -> bool {
        let state = &self.scan.bound_so_far;
        self.scan.visit.order != ScanOrder::AtSite ||
            state.is_vetoed_on_path(sym) ||
            state.has_unordered_hooks() ||
            self.scan.super_targets.has_named_target(sym)
    }
}

/// Escaped names retain their source spelling in the scan. For example,
/// `"\x70" <- v` writes `p`, not the name the scan records, and
/// `` `\x70` `` reads `p`. Such a spelling never holds a value, and writing
/// it is an unknown write.
fn names_unknown_binding(name: &str) -> bool {
    name.contains('\\')
}

/// The range that identifies a call frame of `function`. The walk gives
/// the function scope this range, so `current_frame_identity()` in the
/// body's own scan and a helper evaluation of the body agree on the frame.
pub(super) fn frame_identity(function: &RFunctionDefinition) -> TextRange {
    function.syntax().text_trimmed_range()
}

/// A static value past the folding budget keeps only its lookups.
fn within_value_budget(value: FlowValue) -> FlowValue {
    match value {
        FlowValue::Static(data) if !within_budget(data.value()) => {
            FlowValue::Other(CalleeKind::NonFunction, data.into_lookups())
        },
        value => value,
    }
}

/// Whether Oak treats the operands as ordinary call arguments, as in
/// `1 + g()` and `` `+`(1, g()) ``.
///
/// `~` captures its operands. R parses `g() |> h()` as `h(g())`, so `h()`
/// may force `g()` or capture it like `quote()` does. Oak doesn't match
/// the left side of the pipe to a parameter of `h()`.
fn applies_to_operands(operator: RSyntaxToken) -> bool {
    !matches!(operator.kind(), RSyntaxKind::TILDE | RSyntaxKind::PIPE)
}

/// The calls and identifiers among `call`'s arguments, by their ranges
/// without parentheses, when the selected callee declares a result that
/// folds its arguments. Their visits supply the values the fold reads
/// (see [`ScopeContext::visited_operand()`]).
fn folded_operands(call: &RCall, resolution: &CalleeResolution) -> impl Iterator<Item = TextRange> {
    let folds = resolution.handler().is_some_and(Declaration::has_value);
    call.arguments()
        .ok()
        .filter(|_| folds)
        .into_iter()
        .flat_map(|arguments| arguments.items().iter())
        .flatten()
        .filter_map(|argument| argument.value())
        .map(strip_parentheses)
        .filter(|value| {
            matches!(
                value,
                AnyRExpression::RCall(_) | AnyRExpression::RIdentifier(_)
            )
        })
        .map(|value| value.syntax().text_trimmed_range())
}

/// The treatment of `quoted`'s arguments when an enclosing `eval()` runs
/// `block`, the expression `quoted` returns, in the caller's frame. The
/// other arguments are ordinary.
pub(super) fn evaluated_block_arguments(
    quoted: &RCall,
    block: TextRange,
) -> Option<Vec<ArgumentEffect>> {
    let arguments = quoted.arguments().ok()?;
    let arguments = arguments
        .items()
        .iter()
        .map(|item| {
            let is_block = item
                .ok()
                .and_then(|arg| arg.value())
                .is_some_and(|value| value.syntax().text_trimmed_range() == block);
            ArgumentEffect {
                uncertain: false,
                delayed_value: false,
                effect: is_block.then_some(ResolvedArgumentEffect::EvalQ {
                    env: EvalEnv::Current,
                    timing: EvalTiming::Eager,
                }),
                elsewhere: false,
                unplaced: false,
                order: ArgumentOrder::Written,
                competitor_catches_return: false,
                also_captured: false,
            }
        })
        .collect();
    Some(arguments)
}

/// The walk takes the scan's whole record before visiting the arguments
/// so it knows which expressions to index and where. `walk_semantic_call()`
/// applies the call's own effects only after the arguments' writes.
///
/// - `arguments`: the per-argument evaluation effects the call resolved to,
///   filled in flow order and consumed once by the walk.
/// - `attach`: the package a `library()`/`require()` call attaches, recognized
///   shadow-aware on the resolve path. The walk reads it back to emit a scoped
///   `SemanticCall::Attach`.
/// - `source`: one entry per resolved file in load order, plus an entry for
///   each unresolved path in its original position.
/// - `assign`: the bindings `assign()`-like calls create in the current scope.
/// - `lookups`: the function lookups the callee adds at its arguments, taken
///   once by the walk.
#[derive(Default)]
pub(super) struct CallRecord {
    pub(super) continuation: CalleeContinuation,
    pub(super) arguments: ArgumentEffects,
    pub(super) attach: Option<(AttachedPackage, Option<PathCoverage>)>,
    pub(super) source: Vec<SourcedFile>,
    /// All targets of a load-time `source()` call share this attach input.
    pub(super) operation_input: Option<OperationInput>,
    pub(super) single_file: bool,
    /// Where the scan placed the code of a resolved `source()` call, so the
    /// walk binds its imports in the same frame.
    pub(super) destination: Option<SourceDestination>,
    pub(super) assign: Vec<(AssignBinding, Option<PathCoverage>)>,
    pub(super) lookups: Vec<PublishedLookup>,
    /// The environment arguments read to decide where the lookups read.
    pub(super) frame_reads: FrameReads,
    /// Whether the call may or must leave its target after its arguments
    /// and other effects. The walk uses the scan's decision even in dead
    /// code.
    pub(super) return_early: Option<Transfer>,
    /// Only a live call with a return target depends on the selected
    /// callee's early return. Use this flag, not `return_early`, to record
    /// the `CalleeUsage::Effects` dependency.
    pub(super) transfers_control: bool,
    /// The operations of a known helper the scan evaluated at this call,
    /// for the walk to replay here. Taken once by the walk.
    pub(super) invocation: Option<Box<InvocationRecord>>,
    /// The files that evaluations of the enclosing helper sourced at this
    /// `source()` call, or under the helper they entered at this call, and
    /// the scan added as possible imports (see `scan_observed_imports()`).
    pub(super) observed_imports: Vec<ObservedImport>,
}

impl CallRecord {
    /// Whether this call's decision relied on its callee's own effects: an
    /// attach, a `source()`, or a transfer of control. A sourcing file that
    /// masks the callee can undo each: if it masks `return()` with an
    /// ordinary function, code the scan treated as unreachable may run.
    pub(super) fn consumes_effects(&self) -> bool {
        self.attach.is_some() || !self.source.is_empty() || self.transfers_control
    }
}

/// A function lookup at an argument with proven placement, from
/// [`JoinedUses::published()`], for the walk to record. The site is the bare
/// identifier or the string, without parentheses.
pub(super) struct PublishedLookup {
    pub(super) name: String,
    pub(super) site: TextRange,
    pub(super) possible: bool,
}

/// A second visit must not mistake a consumed decision for ordinary evaluation.
#[derive(Default)]
pub(super) enum ArgumentEffects {
    #[default]
    Ordinary,
    /// The scan's decision for each argument, in call order.
    Scanned(Vec<Actual>),
    Walked,
}

/// Where the scan and walk place the imports of a resolved `source()` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SourceDestination {
    /// The scanned frame: `source(local = TRUE)`, or a global `source()`
    /// evaluated at the top level of the file.
    Current,
    /// A global `source()` inside an eager block of a standalone script
    /// writes to the script's frame, even if the block is disputed.
    FileFrame,
    /// A global `source()` in a function body of a standalone script, with
    /// only eager blocks in between, writes to the global frame when the
    /// body runs. The body's analysis tracks that frame as its inherited
    /// frame. The walk records the imports in the body's private view of
    /// the global frame, not in the script's flow (see `GlobalView`).
    DeferredGlobal,
    /// The scan can't locate the global environment from here, as in a
    /// lazy NSE body or a package file's `local()` block. It records the
    /// imports in the current frame without trusting their values.
    Untracked,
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

/// One entry per file, with the original `source()` path. Files from the
/// same directory share that path. If no file resolves, the scan keeps one
/// entry with `target` set to `None` for diagnostics.
#[derive(Clone)]
pub(super) struct SourcedFile {
    pub(super) coverage: Option<PathCoverage>,
    pub(super) path: String,
    pub(super) target: Option<SourcedTarget>,
}

/// The part of a [`SourceResolution`] the walk needs. Only the scan uses
/// the file's constants and write summary.
#[derive(Clone)]
pub(super) struct SourcedTarget {
    pub(super) url: Url,
    /// Each export's coverage at the `source()` call, not at the end of the
    /// sourced file.
    pub(super) exports: Vec<(String, Option<PathCoverage>)>,
    /// Only exports that a bare call can skip in the destination frame.
    pub(super) callees: FxHashMap<String, ExportFact<CalleeKind>>,
    /// Attach occurrences in load order, including repeated packages.
    pub(super) attaches: Vec<AttachedPackage>,
}

/// A package and the evaluation that attaches it. The name alone doesn't
/// identify the attach, since one call can attach a package several times.
#[derive(Clone)]
pub(super) struct AttachedPackage {
    // A helper's record holds one pair per attach. On 64-bit targets the
    // pair takes 24 bytes with `Box<str>` and 32 with `String`.
    pub(super) package: Box<str>,
    pub(super) occurrence: AttachOccurrence,
}

/// Backs a [`CallContext`]'s [`ScopeContext`] with live scan state. Resolving
/// a nested callee may mutate the imports cache, so this holds the builder
/// mutably.
///
/// [`CallContext`]: crate::effects::CallContext
pub(super) struct ScanBindings<'a, R: ImportsResolver> {
    pub(super) builder: &'a mut SemanticIndexBuilder<R>,
    /// The argument values of the call whose declared result is folded,
    /// if any (see [`ScopeContext::visited_operand()`]).
    pub(super) visited: Option<&'a VisitedOperands>,
}

impl<'a, R: ImportsResolver> ScanBindings<'a, R> {
    pub(super) fn new(builder: &'a mut SemanticIndexBuilder<R>) -> Self {
        Self {
            builder,
            visited: None,
        }
    }
}

impl<R: ImportsResolver> ScopeContext for ScanBindings<'_, R> {
    fn is_bound(&self, name: &str, inherits: bool) -> bool {
        if inherits {
            // The scan's `bound_so_far` carries the current scope's bindings plus
            // the inherited eager environment seeded at `begin_scan`, so it's
            // the lexical answer.
            return self.builder.scan.bound_so_far.is_bound(name);
        }
        self.builder.scan_scope_binds(name)
    }

    fn is_global(&self) -> bool {
        self.builder.scan_scope_is_global()
    }

    fn resolve_callee(&mut self, call: &RCall) -> CalleeResolution {
        self.builder.resolve_callee(call)
    }

    fn environment(&self, name: &str) -> Option<(SelectedEnv, Cow<'_, Lookups>)> {
        let scan = &self.builder.scan;
        if scan.visit.order != ScanOrder::AtSite || names_unknown_binding(name) {
            return None;
        }
        let (env, lookups) = match scan.bound_so_far.visible_value(name)? {
            Cow::Borrowed(FlowValue::Environment(env, lookups)) => (*env, Cow::Borrowed(lookups)),
            Cow::Owned(FlowValue::Environment(env, lookups)) => (env, Cow::Owned(lookups)),
            Cow::Borrowed(_) | Cow::Owned(_) => return None,
        };
        let selected = match env {
            ScanEnv::Frame(frame) if frame == scan.bound_so_far.current_frame() => {
                SelectedEnv::Caller
            },
            ScanEnv::Global => SelectedEnv::Global,
            ScanEnv::Frame(_) => return None,
        };
        Some((selected, lookups))
    }

    fn may_write(&self, expr: &AnyRExpression, name: &str) -> bool {
        // A sibling such as `source()` can replace the destination before
        // the reader forces it, even if its writes aren't visible here.
        let writes = frame_writes(expr, &self.builder.resolver);
        writes.is_incomplete() || writes.has_named_target(name)
    }

    fn static_value(&self, name: &str) -> Option<Result<Cow<'_, StaticValue>, Cow<'_, Lookups>>> {
        let scan = &self.builder.scan;
        scan.bound_so_far.static_value(name, scan.visit.order)
    }

    /// `scan_call()` asks the arguments to visit each call or identifier
    /// that a declared result folds (see `folded_operands()`). An argument
    /// that didn't run at the call has no visit, so the fold is withheld.
    fn visited_operand(
        &self,
        operand: &AnyRExpression,
    ) -> Option<Result<Cow<'_, StaticValue>, Cow<'_, Lookups>>> {
        let visited = self.visited?;
        if !matches!(
            operand,
            AnyRExpression::RCall(_) | AnyRExpression::RIdentifier(_)
        ) {
            return None;
        }
        let Some(value) = visited.get(operand.syntax().text_trimmed_range()) else {
            return Some(Err(Cow::Borrowed(Lookups::empty())));
        };
        Some(match value {
            FlowValue::Static(value) => Ok(Cow::Borrowed(value)),
            FlowValue::Other(_, lookups) | FlowValue::Environment(_, lookups) => {
                Err(Cow::Borrowed(lookups))
            },
            FlowValue::Function(_) => Err(Cow::Borrowed(Lookups::empty())),
        })
    }

    #[cfg(feature = "testing")]
    fn record_static_read(&mut self, range: TextRange, value: &Value) {
        self.builder
            .records
            .static_reads
            .push((range, value.clone()));
    }
}

/// Return the selected packages in reverse R lookup order after applying
/// `sites`. The first attach sets each package's position, with lower lookup
/// priority first. Repeated calls leave it there because `library()` returns
/// early for packages already on the search path.
fn search_order<'a>(sites: &'a [AttachSite], packages: &FxHashSet<&str>) -> Vec<&'a str> {
    let mut order: Vec<&str> = Vec::new();

    for site in sites {
        let package = site.package.as_str();
        if packages.contains(package) && !order.contains(&package) {
            order.push(package);
        }
    }

    order
}

/// The scan tracks each frame separately. A block can bind a name on some
/// paths and leave lookup to the caller on others. Keeping the value in each
/// frame lets a read join just the bindings it can reach.
///
/// It's the scan's own flow state, a coarse variant of the walk's use-def map,
/// which isn't built yet. `is_bound` answers "is this name definitely bound
/// here?" so the scan can tell whether a callee is shadowed and decide whether a
/// call is NSE. A conditional shadow drops out here, so it falls through to the
/// effect and the walk records the ambiguity. `static_value()` supplies
/// values and evaluation lookups for identifier reads.
///
/// Possibly bound names, vetoes and the hook-order uncertainty accumulate along
/// each path. Joins take their union. When a region may share the caller's
/// frame, the caller keeps these facts without assuming the region ran.
#[derive(Clone)]
pub(super) struct FlowState {
    /// Lookup starts at the last frame and works outward. The file scan
    /// starts with the file frame. A lazy body starts with its inherited
    /// bindings and an empty frame of its own. Each eager `Nested` block
    /// adds a frame.
    /// Snapshots share frames until a write copies the affected frame.
    chain: Vec<Rc<FrameBindings>>,
    /// Hook order is unknown, so a sibling hook may have rebound a callee.
    unordered_hooks: bool,
    /// The global writes of the helper being evaluated that reach this path
    /// (see [`WriteFlow`]). Keep them with the bindings so snapshots, swaps
    /// and joins carry both.
    pub(super) writes: WriteFlow,
}

impl Default for FlowState {
    fn default() -> Self {
        Self {
            chain: vec![Rc::default()],
            unordered_hooks: false,
            writes: WriteFlow::default(),
        }
    }
}

/// What the scan knows about the bindings of one frame.
#[derive(Clone, Default)]
struct FrameBindings {
    /// The frame a [`KnownFunction`] names when it was defined here. The
    /// level holding a lazy body's inherited bindings has the default id,
    /// which names no frame.
    id: FrameId,
    /// The scope to report in [`LocalLookup::skipped`]. A lazy body's
    /// inherited bindings share one level with no single scope. Their
    /// kinds are unknown, so lookup doesn't skip them.
    scope: Option<WrittenScope>,
    names: NameBoundness,
    /// Values on paths where this frame binds the name. A missing entry for
    /// a bound name means [`FlowValue::unknown()`], not that lookup should
    /// continue in the parent.
    values: FxHashMap<String, FlowValue>,
    /// Boundness alone can't settle a bare call. Lookup skips a known
    /// non-function and continues in the enclosing frame.
    callees: FxHashMap<String, CalleeBinding>,
    /// Names that hold no value for the rest of the frame, because a write
    /// to them may run later than the scan sees it. Unknown targets are
    /// recorded for export completeness, not as lexical vetoes.
    lazy_targets: NameSet,
    /// Names that may have been written outside this frame. Even a private
    /// block must invalidate these names in its parent when it ends.
    untracked_writes: NameSet,
}

/// A frame of the current scan unit that a write can land in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackedFrame {
    /// The innermost frame on the current path.
    Current,
    /// The outermost frame. In the file scan this is the destination of a
    /// global `source()` from a script block. In a lazy body it holds the
    /// inherited bindings, not the file's live state.
    File,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BindingStatus {
    /// Bound or written on some path reaching the current point.
    MaybeBound,
    /// Bound on every path reaching the current point.
    DefinitelyBound,
}

/// Whether each name is bound on some or every path reaching the current
/// point.
///
/// The state of the file tracks every name, and a name without an entry is
/// unbound. The state of a lazy body may instead track only a domain of
/// [`BodyNames`], the names that the body, or a lazy body enclosing it, can
/// ask about, so capturing its seed copies the boundness of these alone
/// rather than of every earlier name in the file (see
/// [`NameBoundness::seed()`]). Any other name without an entry may be bound:
/// the body inherits its boundness, which the seed does not know. This is
/// also the conservative answer. A callee through a possibly bound name is
/// uncertain, so the scan never trusts an imported function that an
/// inherited binding may shadow, nor treats an inherited binding as a
/// certain local function.
#[derive(Clone, Default)]
struct NameBoundness {
    /// Names bound or written on some path reaching the current point.
    entries: FxHashMap<String, BindingStatus>,
    /// The names tracked exactly, or every name for `None`.
    domain: Option<Rc<BodyNames>>,
}

/// A seed copies every entry of the enclosing state when its body has at
/// least this many bytes per entry, and otherwise collects the body's names
/// (see [`NameBoundness::seed()`]). Copying an entry allocates its name and
/// hashes it into a new table, while collecting reads every token of the
/// body and allocates each distinct name. The ratio is approximate: package
/// code indexes equally fast with ratios from 4 to 16.
const BODY_BYTES_PER_COPIED_ENTRY: usize = 8;

impl NameBoundness {
    fn get(&self, name: &str) -> Option<BindingStatus> {
        if let Some(boundness) = self.entries.get(name) {
            return Some(*boundness);
        }
        match &self.domain {
            Some(domain) if !domain.contains(name) => Some(BindingStatus::MaybeBound),
            _ => None,
        }
    }

    fn bind(&mut self, name: String) {
        self.entries.insert(name, BindingStatus::DefinitelyBound);
    }

    fn mark_possible(&mut self, name: &str) {
        if !self.entries.contains_key(name) {
            self.entries
                .insert(name.to_string(), BindingStatus::MaybeBound);
        }
    }

    /// The boundness the lazy `body` defined at the current point inherits.
    ///
    /// Copy every entry when there are few for the body's length, otherwise
    /// only those of the body's names. Either way a seed costs time at most
    /// proportional to its body's length, so capturing every seed of a file
    /// costs at most the summed length of its lazy bodies, where copying
    /// every entry would be quadratic in its number of definitions.
    fn seed(&self, body: &RSyntaxNode) -> NameBoundness {
        let body_len = usize::from(body.text_trimmed_range().len());
        if self.entries.len() * BODY_BYTES_PER_COPIED_ENTRY <= body_len {
            return self.clone();
        }
        self.restrict(Rc::new(BodyNames::collect(body)))
    }

    /// This boundness for only the names in `domain`.
    fn restrict(&self, domain: Rc<BodyNames>) -> NameBoundness {
        let entries = domain
            .iter()
            .filter_map(|name| Some((name.to_string(), self.get(name)?)))
            .collect();
        NameBoundness {
            entries,
            domain: Some(domain),
        }
    }

    /// Join another path's boundness in the same scan unit: a name stays
    /// definitely bound only if it is on both paths.
    fn join(&mut self, other: NameBoundness) {
        let mut other = other.entries;
        for (name, boundness) in &mut self.entries {
            if other.remove(name) != Some(BindingStatus::DefinitelyBound) {
                *boundness = BindingStatus::MaybeBound;
            }
        }
        self.entries.extend(
            other
                .into_keys()
                .map(|name| (name, BindingStatus::MaybeBound)),
        );
    }

    /// Mark as possibly bound every name `owner` may bind.
    fn inherit_possible(&mut self, owner: &NameBoundness) {
        for name in owner.entries.keys() {
            self.mark_possible(name);
        }

        // `owner` may also bind any name outside its domain.
        let Some(theirs) = &owner.domain else {
            return;
        };
        match self.domain.clone() {
            None => self.domain = Some(Rc::clone(theirs)),
            Some(mine) if Rc::ptr_eq(&mine, theirs) => {},
            Some(mine) => {
                for name in mine.iter().filter(|name| !theirs.contains(name)) {
                    self.mark_possible(name);
                }
            },
        }
    }
}

/// What a lazy body inherits from its definition point: the boundness of
/// each name it can ask about (see [`NameBoundness`]) and uncertainty about hook
/// order, which make callees uncertain in the body too.
///
/// Names may be rebound before the body runs, so it inherits no values.
/// It inherits no vetoes either. They come from writes that may run later in
/// the defining frame (call arguments, defaults), and a function body or
/// `reactive()` body runs in a frame of its own, whose local bindings those
/// writes can't reach. A hook that runs in the defining frame gets the
/// owner's vetoes back from `inherit_restrictions()`.
pub(super) struct InheritedBindings {
    names: NameBoundness,
    unordered_hooks: bool,
}

/// The bindings of one name that can reach this point in a single frame.
/// `definite` describes presence, not the kinds of the values when present.
#[derive(Clone)]
struct CalleeBinding {
    definite: bool,
    kind: CalleeKind,
    site: EffectSite,
    /// The last definite write, only if every path agrees on its site.
    last_write: Option<TextRange>,
    competitor: Option<EffectSite>,
    producers: Lookups,
}

impl CalleeBinding {
    fn new(kind: CalleeKind, site: EffectSite) -> Self {
        Self {
            definite: true,
            kind,
            site,
            last_write: None,
            competitor: kind.competes(UseKind::Function).then_some(site),
            producers: Lookups::default(),
        }
    }

    fn join(&mut self, other: Self) {
        self.competitor = EffectSite::prefer_witness(self.competitor, other.competitor);
        if self.site.witness().is_none() {
            self.site = other.site;
        }
        if self.last_write != other.last_write {
            self.last_write = None;
        }
        self.definite &= other.definite;
        self.kind = self.kind.join(other.kind);
        self.producers = std::mem::take(&mut self.producers).join(other.producers);
    }
}

impl FrameBindings {
    /// The frame holding what a lazy body inherits: each name with its
    /// boundness, of unknown kind and value.
    fn inherited(names: NameBoundness) -> Self {
        let callees = names
            .entries
            .iter()
            .map(|(name, status)| {
                let mut binding = CalleeBinding::new(CalleeKind::Unknown, EffectSite::Unconfirmed);
                binding.definite = *status == BindingStatus::DefinitelyBound;
                (name.clone(), binding)
            })
            .collect();
        Self {
            names,
            callees,
            ..Self::default()
        }
    }

    fn bind(&mut self, name: String, value: FlowValue, site: EffectSite) {
        let mut binding = CalleeBinding::new(value.kind(), site);
        binding.last_write = site.witness();
        if binding.kind.skips(UseKind::Function) {
            binding.producers = value.lookups().clone();
        }
        self.callees.insert(name.clone(), binding);
        self.write(name, value);
    }

    /// As in [`Self::bind()`], keep `producers` only when a bare call can
    /// skip this binding. The skip depends on the lookups that established
    /// `kind` even though the write itself is only possible.
    fn possible_write(
        &mut self,
        name: &str,
        kind: CalleeKind,
        site: EffectSite,
        producers: Lookups,
    ) {
        let mut binding = CalleeBinding::new(kind, site);
        if binding.kind.skips(UseKind::Function) {
            binding.producers = producers;
        }
        self.names.mark_possible(name);
        self.values.remove(name);
        self.include(name, binding);
    }

    fn write(&mut self, name: String, value: FlowValue) {
        if value.is_unknown() {
            self.values.remove(&name);
        } else {
            self.values.insert(name.clone(), value);
        }
        self.names.bind(name);
    }

    /// Join a possible overwrite with the previous alternatives. It cannot
    /// make a previously absent name definite or unbind an existing one.
    fn include(&mut self, name: &str, mut binding: CalleeBinding) {
        binding.last_write = None;
        if let Some(previous) = self.callees.get_mut(name) {
            binding.definite = true;
            previous.join(binding);
        } else {
            binding.definite = false;
            self.callees.insert(name.to_string(), binding);
        }
    }

    fn join(&mut self, other: FrameBindings) {
        let FrameBindings {
            id,
            scope,
            names,
            values,
            callees,
            lazy_targets,
            untracked_writes,
        } = other;
        stdext::soft_assert!(self.id == id);
        stdext::soft_assert!(self.scope == scope);
        self.join_values(&names, values);
        self.join_callees(callees);
        self.names.join(names);
        self.lazy_targets.extend(lazy_targets);
        self.untracked_writes.extend(untracked_writes);
    }

    /// An unbound path contributes no value to this frame. Lookup on that
    /// path continues in the parent at read time. A bound path with no
    /// recorded value contributes [`FlowValue::unknown()`] instead.
    ///
    /// Join `self` first because the union of lookups keeps the first
    /// record for each call site.
    fn join_values(
        &mut self,
        other_names: &NameBoundness,
        mut other: FxHashMap<String, FlowValue>,
    ) {
        self.values.retain(|name, value| {
            let other_value = match other.remove(name) {
                Some(other_value) => other_value,
                None if other_names.get(name).is_some() => FlowValue::unknown(),
                None => return true,
            };
            *value = std::mem::replace(value, FlowValue::unknown()).join(other_value);
            !value.is_unknown()
        });

        for (name, other_value) in other {
            let value = if self.names.get(&name).is_some() {
                FlowValue::unknown().join(other_value)
            } else {
                other_value
            };
            if !value.is_unknown() {
                self.values.insert(name, value);
            }
        }
    }

    fn join_callees(&mut self, mut other: FxHashMap<String, CalleeBinding>) {
        for (name, binding) in &mut self.callees {
            if let Some(right) = other.remove(name) {
                binding.join(right);
            } else {
                binding.definite = false;
                binding.last_write = None;
            }
        }
        for (name, mut binding) in other {
            binding.definite = false;
            binding.last_write = None;
            self.callees.insert(name, binding);
        }
    }
}

#[derive(Default)]
pub(super) struct LocalLookup {
    pub(super) coverage: FrameCoverage,
    pub(super) competitor: Option<EffectSite>,
    pub(super) producers: Lookups,
    /// For a bare call, the function it selects, if no nearer binding
    /// competes and the frame that ends the lookup holds this function on
    /// every path. The winning binding itself is recorded as a competitor
    /// because a function value has kind `CalleeKind::Unknown`, so only the
    /// frames before it can rule the function out.
    ///
    /// The frame that ends the lookup need not be the function's defining
    /// frame: an alias copies the value into another frame.
    pub(super) function: Option<KnownFunction>,
    /// The outermost scope where lookup skipped a non-function, even if
    /// it found no callee. The scan can recognize a non-function where
    /// typed lookup sees only `Unknown`.
    pub(super) skipped: Option<WrittenScope>,
}

impl FlowState {
    pub(super) fn lookup(&self, name: &str, kind: UseKind) -> LocalLookup {
        let mut lookup = LocalLookup::default();
        if !self.may_be_bound(name) {
            return lookup;
        }
        if !self.has_entry(name) {
            // The restricted seed cannot rule out names outside its domain.
            lookup.competitor = Some(EffectSite::Unconfirmed);
            return lookup;
        }
        for (index, frame) in self.chain.iter().enumerate().rev() {
            let nearer_competitor = lookup.competitor.is_some();
            let coverage = if let Some(binding) = frame.callees.get(name) {
                let skip = binding.kind.skips(kind);
                if skip {
                    lookup.producers = lookup.producers.join(binding.producers.clone());
                    // Frames are visited from the innermost out, so the last
                    // skipped frame is the outermost.
                    lookup.skipped = frame.scope.or(lookup.skipped);
                }
                let competitor = match kind {
                    UseKind::Function => binding.competitor,
                    UseKind::Value => Some(binding.site),
                };
                lookup.competitor = EffectSite::prefer_witness(lookup.competitor, competitor);
                FrameCoverage::default().advance(binding.definite, skip)
            } else {
                FrameCoverage::default()
            };
            if coverage.ends_path() || index == 0 {
                lookup.coverage = coverage;
                if coverage.ends_path() && kind == UseKind::Function && !nearer_competitor {
                    lookup.function = match frame.values.get(name) {
                        Some(FlowValue::Function(function)) => Some(*function),
                        _ => None,
                    };
                }
                break;
            }
        }
        lookup
    }

    fn from_seed(
        seed: InheritedBindings,
        frame: FrameId,
        scope: Option<WrittenScope>,
    ) -> FlowState {
        let own = FrameBindings {
            id: frame,
            scope,
            ..FrameBindings::default()
        };
        FlowState {
            chain: vec![Rc::new(FrameBindings::inherited(seed.names)), Rc::new(own)],
            unordered_hooks: seed.unordered_hooks,
            writes: WriteFlow::default(),
        }
    }

    /// A hook such as `on.exit()` has its own level on the lookup chain
    /// but runs in its owner's frame. Both levels use the same [`FrameId`].
    pub(super) fn current_frame(&self) -> FrameId {
        self.frame(TrackedFrame::Current).id
    }

    /// The innermost level of the chain that holds `frame`, if that frame
    /// is still live on this path.
    fn level_of(&self, frame: FrameId) -> Option<usize> {
        self.chain.iter().rposition(|level| level.id == frame)
    }

    /// Set aside the levels above `level`, so that lookup from a function
    /// defined at `level` can't see them. The levels move without copying
    /// their bindings. [`Self::resume_levels()`] puts them back.
    fn suspend_above(&mut self, level: usize) -> Vec<Rc<FrameBindings>> {
        self.chain.split_off(level + 1)
    }

    fn resume_levels(&mut self, suspended: Vec<Rc<FrameBindings>>) {
        self.chain.extend(suspended);
    }

    fn frame(&self, frame: TrackedFrame) -> &FrameBindings {
        let frame = match frame {
            TrackedFrame::Current => self.chain.last(),
            TrackedFrame::File => self.chain.first(),
        };
        match frame {
            Some(frame) => frame,
            None => panic!("A flow state has at least one frame"),
        }
    }

    fn frame_mut(&mut self, frame: TrackedFrame) -> &mut FrameBindings {
        let frame = match frame {
            TrackedFrame::Current => self.chain.last_mut(),
            TrackedFrame::File => self.chain.first_mut(),
        };
        match frame {
            Some(frame) => Rc::make_mut(frame),
            None => panic!("A flow state has at least one frame"),
        }
    }

    /// Enter a frame whose parent is the current one. A region that may
    /// share the caller's frame keeps the caller's vetoes, because a
    /// delayed write to the caller's binding may then overwrite its own.
    fn push_frame(&mut self, fresh: bool, id: FrameId, scope: WrittenScope) {
        let frame = FrameBindings {
            id,
            scope: Some(scope),
            lazy_targets: if fresh {
                NameSet::default()
            } else {
                self.frame(TrackedFrame::Current).lazy_targets.clone()
            },
            ..FrameBindings::default()
        };
        self.chain.push(Rc::new(frame));
    }

    /// Leave the current frame, which must not be the bottom one.
    fn pop_frame(&mut self) -> Rc<FrameBindings> {
        stdext::soft_assert!(self.chain.len() > 1);
        if self.chain.len() == 1 {
            return Rc::default();
        }
        self.chain.pop().unwrap_or_default()
    }

    /// A loop checks for overwrites in its own frame even when the scan
    /// has entered a nested block (see [`BackEdge::reaches()`]).
    pub(super) fn depth(&self) -> usize {
        self.chain.len() - 1
    }

    /// A definite binding in any one frame suffices. Possible bindings in
    /// several frames don't prove that every path binds `name`.
    fn status(&self, name: &str) -> Option<BindingStatus> {
        let mut status = None;
        for frame in self.chain.iter().rev() {
            match frame.names.get(name) {
                Some(BindingStatus::DefinitelyBound) => {
                    return Some(BindingStatus::DefinitelyBound)
                },
                Some(BindingStatus::MaybeBound) => status = Some(BindingStatus::MaybeBound),
                None => {},
            }
        }
        status
    }

    /// Whether some frame records `name` itself, rather than only leaving it
    /// possible outside a restricted domain.
    fn has_entry(&self, name: &str) -> bool {
        self.chain
            .iter()
            .any(|frame| frame.names.entries.contains_key(name))
    }

    /// Whether `name` is bound on every path reaching the current point.
    pub(super) fn is_bound(&self, name: &str) -> bool {
        self.status(name) == Some(BindingStatus::DefinitelyBound)
    }

    fn may_be_bound(&self, name: &str) -> bool {
        self.status(name).is_some()
    }

    pub(super) fn has_unordered_hooks(&self) -> bool {
        self.unordered_hooks
    }

    /// Whether a delayed write may assign `name` in `frame`, so a value
    /// written there now cannot be trusted later.
    fn is_vetoed_in(&self, frame: TrackedFrame, name: &str) -> bool {
        self.frame(frame).lazy_targets.has_named_target(name)
    }

    /// Check the current frame and all its parents, even those a nearer
    /// binding may hide.
    fn is_vetoed_on_path(&self, name: &str) -> bool {
        self.chain
            .iter()
            .any(|frame| frame.lazy_targets.has_named_target(name))
    }

    /// The file frame's delayed write targets. Read where the file ends,
    /// when the file frame is the only one.
    fn lazy_targets(&self) -> &NameSet {
        &self.frame(TrackedFrame::File).lazy_targets
    }

    /// What a read of `name` sees: the join of what each frame holds when it
    /// binds the name, from the current frame down to the first frame that
    /// binds it on every path. `None` if a path may find no binding, so the
    /// read may reach an import.
    ///
    /// Usually a single frame supplies the value, which is then borrowed.
    fn visible_value(&self, name: &str) -> Option<Cow<'_, FlowValue>> {
        let mut joined: Option<Cow<'_, FlowValue>> = None;
        for frame in self.chain.iter().rev() {
            let Some(status) = frame.names.get(name) else {
                continue;
            };
            let value = match frame.values.get(name) {
                Some(value) => Cow::Borrowed(value),
                None => Cow::Owned(FlowValue::unknown()),
            };
            joined = Some(match joined {
                None => value,
                Some(above) => Cow::Owned(above.into_owned().join(value.into_owned())),
            });
            if status == BindingStatus::DefinitelyBound {
                return joined;
            }
        }
        None
    }

    fn alias(&self, name: &str, order: ScanOrder) -> FlowValue {
        match self.visible_value(name) {
            Some(value) if matches!(*value, FlowValue::Environment(..)) => value.into_owned(),
            Some(value) if order == ScanOrder::AtSite && !names_unknown_binding(name) => {
                value.into_owned()
            },
            _ => FlowValue::unknown(),
        }
    }

    /// What `name` holds, for a name bound on every path (see
    /// [`ScopeContext::static_value()`]).
    fn static_value(
        &self,
        name: &str,
        order: ScanOrder,
    ) -> Option<Result<Cow<'_, StaticValue>, Cow<'_, Lookups>>> {
        if order != ScanOrder::AtSite || names_unknown_binding(name) {
            return None;
        }
        Some(match self.visible_value(name)? {
            Cow::Borrowed(value) => match value {
                FlowValue::Static(value) => Ok(Cow::Borrowed(value)),
                FlowValue::Other(_, lookups) | FlowValue::Environment(_, lookups) => {
                    Err(Cow::Borrowed(lookups))
                },
                FlowValue::Function(_) => Err(Cow::Borrowed(Lookups::empty())),
            },
            Cow::Owned(value) => match value {
                FlowValue::Static(value) => Ok(Cow::Owned(value)),
                FlowValue::Other(_, lookups) | FlowValue::Environment(_, lookups) => {
                    Err(Cow::Owned(lookups))
                },
                FlowValue::Function(_) => Err(Cow::Borrowed(Lookups::empty())),
            },
        })
    }

    /// The names the file frame binds on every path that hold a value static
    /// evaluation found exactly, with that value. Read where the file ends.
    fn static_values(&self) -> impl Iterator<Item = (String, StaticValue)> + '_ {
        let frame = self.frame(TrackedFrame::File);
        frame.values.iter().filter_map(|(name, value)| match value {
            FlowValue::Static(value)
                if frame.names.get(name) == Some(BindingStatus::DefinitelyBound) =>
            {
                Some((name.clone(), value.clone()))
            },
            FlowValue::Static(_) |
            FlowValue::Other(..) |
            FlowValue::Environment(..) |
            FlowValue::Function(_) => None,
        })
    }

    /// The callee bindings of the file frame. Read where the file ends.
    fn file_callees(&self) -> &FxHashMap<String, CalleeBinding> {
        &self.frame(TrackedFrame::File).callees
    }

    pub(super) fn names_covered_by(&self, names: &NameSet) -> bool {
        self.chain.iter().all(|frame| {
            frame
                .names
                .entries
                .keys()
                .all(|name| names.has_named_target(name))
        })
    }

    pub(super) fn possible_competitors(&self) -> NameSet {
        self.chain
            .iter()
            .flat_map(|frame| frame.callees.keys())
            .filter(|name| self.lookup(name, UseKind::Function).competitor.is_some())
            .map(String::as_str)
            .collect()
    }

    pub(super) fn possible_binding_names(&self) -> NameSet {
        self.chain
            .iter()
            .flat_map(|frame| frame.names.entries.keys())
            .map(String::as_str)
            .collect()
    }

    fn snapshot(&self) -> FlowState {
        self.clone()
    }

    /// Capture what the lazy `body` defined at the current point inherits.
    fn body_seed(&self, body: &RSyntaxNode) -> InheritedBindings {
        InheritedBindings {
            names: self.seed_names(body),
            unordered_hooks: self.unordered_hooks,
        }
    }

    /// Collapse the enclosing frames into one inherited frame. As in
    /// [`NameBoundness::seed()`], restrict the result to the body's names
    /// when copying all entries would cost too much for a short body.
    fn seed_names(&self, body: &RSyntaxNode) -> NameBoundness {
        let [bottom, above @ ..] = &self.chain[..] else {
            return NameBoundness::default();
        };
        if above.is_empty() {
            return bottom.names.seed(body);
        }
        let body_len = usize::from(body.text_trimmed_range().len());
        let entries: usize = self
            .chain
            .iter()
            .map(|frame| frame.names.entries.len())
            .sum();
        if entries * BODY_BYTES_PER_COPIED_ENTRY > body_len {
            let domain = Rc::new(BodyNames::collect(body));
            let entries = domain
                .iter()
                .filter_map(|name| Some((name.to_string(), self.status(name)?)))
                .collect();
            return NameBoundness {
                entries,
                domain: Some(domain),
            };
        }
        let mut names = bottom.names.clone();
        for frame in above {
            for (name, status) in &frame.names.entries {
                match status {
                    BindingStatus::DefinitelyBound => names.bind(name.clone()),
                    BindingStatus::MaybeBound => names.mark_possible(name),
                }
            }
        }
        names
    }

    /// Inherit the owner's vetoes and hook-order uncertainty, and mark its names
    /// as possibly bound. Do not copy its values or definite boundness.
    fn inherit_restrictions(&mut self, owner: &FlowState) {
        let unrecorded: Vec<String> = owner
            .chain
            .iter()
            .flat_map(|frame| frame.names.entries.keys())
            .filter(|name| !self.has_entry(name))
            .cloned()
            .collect();
        let current = self.frame_mut(TrackedFrame::Current);
        for name in unrecorded {
            current.include(
                &name,
                CalleeBinding::new(CalleeKind::Unknown, EffectSite::Unconfirmed),
            );
        }
        for frame in &owner.chain {
            current.lazy_targets.extend(frame.lazy_targets.clone());
        }
        // The inherited frame holds the domain of a restricted seed.
        let inherited = self.frame_mut(TrackedFrame::File);
        for frame in &owner.chain {
            inherited.names.inherit_possible(&frame.names);
        }
        self.unordered_hooks |= owner.unordered_hooks;
    }

    /// Join another path's state at a branch or loop join, frame by frame:
    /// a name stays definitely bound in a frame only if it is on both paths,
    /// so a binding made on just one path becomes possible.
    fn merge(&mut self, mut other: FlowState) {
        let writes = std::mem::take(&mut other.writes);
        self.merge_frames(other);
        self.writes.merge(writes);
    }

    /// [`Self::merge()`] without the helper evaluation's writes, for a
    /// state whose writes are joined some other way, as at a loop exit
    /// (see `leave_loop()`).
    fn merge_frames(&mut self, other: FlowState) {
        stdext::soft_assert!(self.chain.len() == other.chain.len());
        for (mine, theirs) in self.chain.iter_mut().zip(other.chain) {
            if Rc::ptr_eq(mine, &theirs) {
                continue;
            }
            Rc::make_mut(mine).join(Rc::unwrap_or_clone(theirs));
        }
        self.unordered_hooks |= other.unordered_hooks;
    }

    /// The region may share the caller's frame. Keep its vetoes and hook
    /// order uncertainty, but don't assume its assignments ran. A hook starts
    /// from its own seed, so any frame it doesn't share with the owner may
    /// contribute new bindings or vetoes.
    fn absorb(&mut self, inner: &FlowState) {
        for (index, frame) in inner.chain.iter().enumerate() {
            if self
                .chain
                .get(index)
                .is_some_and(|mine| Rc::ptr_eq(mine, frame))
            {
                continue;
            }
            self.absorb_frame(frame);
        }
        self.unordered_hooks |= inner.unordered_hooks;
    }

    /// A delayed write in `frame` may overwrite a later assignment in the
    /// caller, so keep its vetoes. Names absent from the caller's entire
    /// chain become possible bindings in the current frame.
    fn absorb_frame(&mut self, frame: &FrameBindings) {
        let unrecorded: Vec<&String> = frame
            .names
            .entries
            .keys()
            .filter(|name| !self.has_entry(name))
            .collect();
        let current = self.frame_mut(TrackedFrame::Current);
        for name in unrecorded {
            current.names.mark_possible(name);
        }
        current.lazy_targets.extend(frame.lazy_targets.clone());
    }

    fn bind(&mut self, frame: TrackedFrame, name: String, value: FlowValue, site: EffectSite) {
        self.frame_mut(frame).bind(name, value, site);
    }

    fn possible_write(
        &mut self,
        frame: TrackedFrame,
        name: &str,
        kind: CalleeKind,
        site: EffectSite,
        producers: Lookups,
    ) {
        self.frame_mut(frame)
            .possible_write(name, kind, site, producers);
    }

    /// Forget the value but keep a possible binding. Removing the name
    /// could expose a parent value that the write shadows.
    fn invalidate(&mut self, name: &str) {
        let current = self.frame_mut(TrackedFrame::Current);
        current.names.mark_possible(name);
        current.values.remove(name);
    }

    fn mark_untracked(&mut self, name: &str) {
        self.frame_mut(TrackedFrame::Current)
            .untracked_writes
            .insert(name);
    }

    fn include_callee(&mut self, name: &str, binding: CalleeBinding) {
        self.frame_mut(TrackedFrame::Current).include(name, binding);
    }

    fn veto(&mut self, frame: TrackedFrame, name: &str) {
        self.frame_mut(frame).lazy_targets.insert(name);
    }

    fn veto_all(&mut self, frame: TrackedFrame) {
        self.frame_mut(frame).lazy_targets.mark_incomplete();
    }

    fn veto_names(&mut self, names: NameSet) {
        self.frame_mut(TrackedFrame::Current)
            .lazy_targets
            .extend(names);
    }

    fn mark_unordered_hooks(&mut self) {
        self.unordered_hooks = true;
    }

    /// Start a scan with no inherited bindings or restrictions.
    fn clear(&mut self, frame: FrameId, scope: WrittenScope) {
        *self = FlowState::default();
        let bottom = self.frame_mut(TrackedFrame::File);
        bottom.id = frame;
        bottom.scope = Some(scope);
    }
}

/// A scope ID can't identify a frame. The walk hasn't allocated scopes for
/// eager bodies yet, and two calls to the same helper need distinct frames.
#[derive(Default)]
pub(super) struct FrameIds(usize);

impl FrameIds {
    fn fresh(&mut self) -> FrameId {
        self.0 += 1;
        FrameId(self.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FrameId(usize);

/// A scope in the source, identified by kind and range. The scan can
/// enter it before the walk allocates a scope ID, and each execution
/// gets a different [`FrameId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WrittenScope {
    File,
    /// A function body, by the range of its definition ([`frame_identity()`]).
    Function(TextRange),
    /// An NSE body, by the range of its argument.
    Block(TextRange),
}

impl WrittenScope {
    pub(super) fn of(kind: ScopeKind, range: TextRange) -> Self {
        match kind {
            ScopeKind::File => Self::File,
            ScopeKind::Function => Self::Function(range),
            ScopeKind::Nse(..) | ScopeKind::UnidentifiedNested(_) => Self::Block(range),
        }
    }

    /// Both scopes must lie on the same lexical chain.
    pub(super) fn outermost(self, other: Self) -> Self {
        if self.encloses(other) {
            self
        } else {
            other
        }
    }

    /// In `local(function(p) p())`, the block encloses the function even
    /// though both have the same range.
    fn encloses(self, other: Self) -> bool {
        match (self, other) {
            (Self::File, _) => true,
            (_, Self::File) => false,
            (Self::Function(outer), Self::Block(inner)) => {
                outer != inner && outer.contains_range(inner)
            },
            (Self::Block(outer), Self::Function(inner)) |
            (Self::Function(outer), Self::Function(inner)) |
            (Self::Block(outer), Self::Block(inner)) => outer.contains_range(inner),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScanEnv {
    Frame(FrameId),
    Global,
}

/// What a name holds on the paths where a frame binds it, as far as the scan
/// can tell. Whether every path binds it is recorded separately (see
/// [`FrameBindings::names`]): in `local({ if (k) p <- "a.R"; ... })`, the
/// block's `p` holds `"a.R"` when present, and a read joins it with the
/// parent's value on the paths where it's absent.
#[derive(Clone, Debug)]
pub(super) enum FlowValue {
    /// Bound to a value static evaluation found exactly.
    Static(StaticValue),
    /// A frame identified on every path reaching this binding.
    Environment(ScanEnv, Lookups),
    /// Bound without a single statically known value, not necessarily an
    /// unknown type. Keep evaluation lookups so an effect reading the binding
    /// records the same dependencies as evaluating its expression directly.
    Other(CalleeKind, Lookups),
    /// Every reaching path supplies the same function literal evaluated in
    /// the same frame of this scan. Its callee kind is `CalleeKind::Unknown`,
    /// the same as for a function value without an identity, so losing the
    /// identity at a join changes no callee decision.
    Function(KnownFunction),
}

/// A function's identity within one scan pairs the literal's range with
/// its defining frame. The range distinguishes literals with identical
/// text. The frame distinguishes closures over the same literal, as in
/// `make(1)` and `make(2)` for `make <- function(x) function() x`.
///
/// Each scan and each block frame gets a fresh `FrameId`. Neither part of
/// the identity is valid outside the scan that recorded it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KnownFunction {
    range: TextRange,
    frame: FrameId,
}

impl KnownFunction {
    pub(super) fn range(&self) -> TextRange {
        self.range
    }
}

impl FlowValue {
    /// No evaluation determines the binding's current value, so earlier
    /// evaluation lookups no longer apply.
    pub(super) fn unknown() -> FlowValue {
        FlowValue::Other(CalleeKind::Unknown, Lookups::default())
    }

    /// Keep the result's lookups, but don't carry function identities or
    /// `ScanEnv::Frame` values across a helper return. An interrupted
    /// evaluation also gives an unknown result, even if all completed
    /// paths agree.
    pub(super) fn into_helper_result(self, interrupted: bool) -> FlowValue {
        match self {
            value @ (FlowValue::Function(_) | FlowValue::Environment(ScanEnv::Frame(_), _)) => {
                FlowValue::Other(CalleeKind::Unknown, value.into_lookups())
            },
            value if interrupted => FlowValue::Other(CalleeKind::Unknown, value.into_lookups()),
            value => value,
        }
    }

    /// The same value, also depending on `lookups`. A function keeps no
    /// lookups, so it becomes unknown.
    pub(super) fn with_lookups(self, lookups: Lookups) -> FlowValue {
        match self {
            FlowValue::Static(value) => FlowValue::Static(value.join_lookups(lookups)),
            FlowValue::Environment(env, own) => FlowValue::Environment(env, own.join(lookups)),
            FlowValue::Other(kind, own) => FlowValue::Other(kind, own.join(lookups)),
            FlowValue::Function(_) => FlowValue::Other(CalleeKind::Unknown, lookups),
        }
    }

    fn is_unknown(&self) -> bool {
        matches!(self, FlowValue::Other(CalleeKind::Unknown, lookups) if lookups.is_empty())
    }

    fn kind(&self) -> CalleeKind {
        match self {
            Self::Static(_) | Self::Environment(..) => CalleeKind::NonFunction,
            Self::Other(kind, _) => *kind,
            Self::Function(_) => CalleeKind::Unknown,
        }
    }

    fn join(self, other: FlowValue) -> FlowValue {
        match (self, other) {
            (FlowValue::Static(value), FlowValue::Static(other)) => match value.join(other) {
                Ok(value) => Self::Static(value),
                Err(lookups) => Self::Other(CalleeKind::NonFunction, lookups),
            },
            (FlowValue::Environment(env, lookups), FlowValue::Environment(other, more))
                if env == other =>
            {
                FlowValue::Environment(env, lookups.join(more))
            },
            (FlowValue::Function(function), FlowValue::Function(other)) if function == other => {
                FlowValue::Function(function)
            },
            (left, right) => Self::Other(
                left.kind().join(right.kind()),
                left.into_lookups().join(right.into_lookups()),
            ),
        }
    }

    fn lookups(&self) -> &Lookups {
        match self {
            Self::Static(value) => value.lookups(),
            Self::Other(_, lookups) | Self::Environment(_, lookups) => lookups,
            Self::Function(_) => Lookups::empty(),
        }
    }

    fn into_lookups(self) -> Lookups {
        match self {
            Self::Static(value) => value.into_lookups(),
            Self::Other(_, lookups) | Self::Environment(_, lookups) => lookups,
            Self::Function(_) => Lookups::default(),
        }
    }
}

impl From<Result<StaticValue, Lookups>> for FlowValue {
    fn from(evaluation: Result<StaticValue, Lookups>) -> Self {
        match evaluation {
            Ok(value) => FlowValue::Static(value),
            Err(lookups) => FlowValue::Other(CalleeKind::Unknown, lookups),
        }
    }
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

    /// Oak doesn't enter `g()` in `1 + (y ~ g())` or `g() |> quote()`
    /// (see [`applies_to_operands()`]). In `h(y ~ g())` and `h(g() |> quote())`,
    /// the operands stay part of the live argument, so Oak can enter `g()`
    /// even though R doesn't call it.
    fn unapplied_operand(self) -> Self {
        self.live(
            self.live_promise
                .filter(|live| matches!(live, LivePromise::Argument)),
        )
        .promise()
    }
}

/// Can a lexical lookup use this point in source order? A repeated loop
/// header, a default forced later, and an unidentified environment cannot.
/// None of those by itself installs an outstanding write.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ScanOrder {
    AtSite,
    Unordered,
}

/// The selected treatment for one actual, including whether the evaluation
/// could take place outside the frame selected for indexing.
pub(super) struct Actual {
    uncertain: bool,
    pub(super) delayed_value: bool,
    /// See [`ArgumentEffect::unplaced`].
    unplaced: bool,
    /// Visit this inert argument before the code it places.
    before_code: bool,
    pub(super) effect: Option<ResolvedArgumentEffect>,
    pub(super) placement: ActualPlacement,
    /// See `ArgumentEffect::competitor_catches_return`.
    competitor_catches_return: bool,
    /// See `ArgumentEffect::also_captured`.
    pub(super) also_captured: bool,
}

impl Actual {
    pub(super) fn treatment(&self) -> Treatment {
        Treatment {
            placement: self.placement,
            also_captured: self.also_captured,
        }
    }

    pub(super) fn evaluation(&self, env: EvalEnv, timing: EvalTiming) -> Evaluation {
        Evaluation::evalq(env, timing, self.uncertain, self.placement)
    }

    /// After `if (k) evalq <- identity`, a `return()` in the argument
    /// ends the evaluation under `base::evalq()` but leaves the enclosing
    /// target under `identity()`. Both passes keep both destinations,
    /// regardless of which treatment supplies the scope or where the
    /// argument runs. An unidentified environment alone doesn't make the
    /// argument ordinary.
    pub(super) fn return_boundary(&self) -> ReturnBoundary {
        match &self.effect {
            None if self.competitor_catches_return => ReturnBoundary::Disputed,
            None | Some(ResolvedArgumentEffect::Quote { .. }) => ReturnBoundary::Passes,
            Some(ResolvedArgumentEffect::EvalQ {
                timing: EvalTiming::Eager,
                ..
            }) if self.uncertain => ReturnBoundary::Disputed,
            // A deferred body has its own target. It can run after the
            // enclosing evaluation has ended.
            Some(ResolvedArgumentEffect::EvalQ { .. }) => ReturnBoundary::Catches,
        }
    }

    /// The scan can use the visit's result only if all candidates treat
    /// the argument as ordinary and Oak places it at this call.
    fn supplies_operand(&self) -> bool {
        !self.uncertain &&
            !self.delayed_value &&
            self.effect.is_none() &&
            self.placement == ActualPlacement::Selected
    }

    /// Under the selected callee, neither quoted code nor a deferred body
    /// runs at the call, so neither pass visits a `return()` in it as part
    /// of the enclosing evaluation. Only the holes of a quote run during
    /// the call, and each catches its own `return()`.
    fn is_unvisited_at_call(&self) -> bool {
        matches!(
            self.effect,
            Some(
                ResolvedArgumentEffect::Quote { .. } |
                    ResolvedArgumentEffect::EvalQ {
                        timing: EvalTiming::Lazy,
                        ..
                    }
            )
        )
    }

    /// Keep the decisions in source order for syntax lookups. Both passes
    /// visit inert environments first: even a name must see the bindings
    /// and attached packages from before the block runs.
    pub(super) fn in_order<'a>(
        items: &'a RArgumentList,
        actuals: &'a [Self],
    ) -> impl Iterator<Item = (AnyRExpression, &'a Self)> + 'a {
        assert_eq!(items.len(), actuals.len(), "missing argument treatment");
        let passes: &[bool] = if actuals.iter().any(|actual| actual.before_code) {
            &[true, false]
        } else {
            &[false]
        };
        passes.iter().flat_map(move |&early| {
            items
                .iter()
                .zip(actuals)
                .filter(move |(_, actual)| actual.before_code == early)
                .filter_map(|(item, actual)| Some((item.ok()?.value()?, actual)))
        })
    }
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
/// `~` and `|>` live (see [`Visit::unapplied_operand()`]).
#[derive(Clone, Copy)]
pub(super) enum LivePromise {
    /// An ordinary argument, as in `h({ g() })` (see
    /// [`ResultUse::runs_at_call()`]).
    Argument,
    /// An operator operand outside a live argument, as in `1 + g()`.
    /// In `h(1 + g())`, both operands stay part of the live argument.
    Operand,
}

/// What the expression around a call or branch does with its value.
#[derive(Clone, Copy)]
pub(super) enum ResultUse<'a> {
    /// Nothing reads the value, as for a statement that isn't last.
    Discarded,
    /// An assignment binds the value to this name.
    Binding(&'a str),
    /// The value is the result of a helper body the scan is evaluating.
    Consumed,
    /// The value is a call's actual that an effect or a helper's formal
    /// reads (see `scan_call_effects()`).
    Operand,
    /// In `print(g())` the scan doesn't need the value of `g()`, but it
    /// still enters the helper for its effects, just as it would apply a
    /// direct `source()` in that argument.
    Argument,
    /// The call itself is the replacement target. In `f(x) <- v`, R calls
    /// `` `f<-`() ``, not `f()`. The scan visits the arguments without
    /// planning entry into `f()`. Counting this as a refusal would make
    /// an enclosing helper's result unknown.
    Replaced,
}

impl ResultUse<'_> {
    fn is_used(self) -> bool {
        !matches!(self, Self::Discarded | Self::Argument | Self::Replaced)
    }

    /// Whether `scan_operand()` makes the argument visit live, so that a
    /// helper called in it may be entered although the argument's own
    /// writes are delayed, as in a promise.
    pub(super) fn runs_at_call(self) -> bool {
        matches!(self, Self::Operand | Self::Argument)
    }
}

/// Argument values for one call's effects and helper entry, keyed by the
/// range of each argument call or identifier without surrounding
/// parentheses. Each is the value where the argument ran. Discard the set
/// with the enclosing call so a later visit to the same syntax can't reuse
/// an earlier result.
#[derive(Default)]
pub(super) struct VisitedOperands(FxHashMap<TextRange, FlowValue>);

impl VisitedOperands {
    fn insert(&mut self, range: TextRange, value: FlowValue) {
        self.0.insert(range, value);
    }

    pub(super) fn take(&mut self, range: TextRange) -> Option<FlowValue> {
        self.0.remove(&range)
    }

    fn get(&self, range: TextRange) -> Option<&FlowValue> {
        self.0.get(&range)
    }
}

/// An argument's value at the start of the call, or the site of a call or
/// identifier whose visit supplies the value.
pub(super) enum ActualValue {
    Read(FlowValue),
    /// A call, matched by its range without parentheses.
    Visited(TextRange),
    /// An identifier, matched by its range without parentheses. Taking
    /// its value records the read (see `take_actual()`).
    VisitedName(TextRange),
}

impl ActualValue {
    pub(super) fn visited(&self) -> Option<TextRange> {
        match self {
            Self::Read(_) => None,
            Self::Visited(range) | Self::VisitedName(range) => Some(*range),
        }
    }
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

/// An attach evaluated outside a lazy scope and tracked across the file.
/// The range in `site`, when present, tells diagnostics where to point.
/// Only `occurrence` identifies the evaluation.
pub(super) struct FileAttach {
    pub(super) package: String,
    pub(super) site: EffectSite,
    pub(super) occurrence: AttachOccurrence,
}

/// What one attach evaluation establishes about its package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AttachStatus {
    /// The package was already attached on every path that reached the
    /// site, so the site cannot move it.
    Noop,
    /// The site attaches the package.
    Confirmed,
    /// The site may not attach the package, or may attach a package other
    /// than the one it names.
    Unconfirmed,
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

/// All definitions in a scope, collected by the scan pass before the
/// walk. Skips child-scope bodies (nested functions and `Nested` NSE bodies).
///
/// Keeps the earliest witnessed binding site. An unconfirmed import still
/// registers lazy watchers and prevents trusting a later invocation.
pub(super) struct BindingSites {
    by_name: FxHashMap<String, BindingEvidence>,
}

struct BindingEvidence {
    site: EffectSite,
    competitor: Option<EffectSite>,
}

impl BindingSites {
    pub(super) fn new() -> Self {
        Self {
            by_name: FxHashMap::default(),
        }
    }

    pub(super) fn binds(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    pub(super) fn site(&self, name: &str, kind: UseKind) -> Option<EffectSite> {
        let evidence = self.by_name.get(name)?;
        match kind {
            UseKind::Value => Some(evidence.site),
            UseKind::Function => evidence.competitor,
        }
    }

    pub(super) fn names(&self) -> impl Iterator<Item = &String> {
        self.by_name.keys()
    }

    fn sites(&self) -> impl Iterator<Item = (&String, EffectSite, Option<EffectSite>)> {
        self.by_name
            .iter()
            .map(|(name, evidence)| (name, evidence.site, evidence.competitor))
    }

    fn add(&mut self, name: String, site: EffectSite, competitor: Option<EffectSite>) {
        let entry = self
            .by_name
            .entry(name)
            .or_insert(BindingEvidence { site, competitor });
        if matches!(entry.site, EffectSite::Unconfirmed) {
            entry.site = site;
        }
        entry.competitor = EffectSite::prefer_witness(entry.competitor, competitor);
    }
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

/// Both the call and the export must execute. Two partial coverages alone
/// establish nothing about whether their paths overlap.
fn compose_source_coverage(
    call: Option<PathCoverage>,
    export: Option<PathCoverage>,
) -> Option<PathCoverage> {
    match (call, export) {
        (Some(PathCoverage::Full), other) | (other, Some(PathCoverage::Full)) => other,
        _ => None,
    }
}

#[derive(Clone, Default)]
pub(super) struct ScanPredecessor {
    bindings: FlowState,
    attaches: FlowAttaches,
}

impl Snapshot for ScanPredecessor {
    fn join_bindings(&mut self, other: Self) {
        self.bindings.merge(other.bindings);
    }

    fn join(&mut self, other: Self) {
        let prefix = self.attaches.common_prefix(&other.attaches);
        if prefix != self.attaches.len() ||
            prefix != other.attaches.len() ||
            !self.attaches.same_evidence(&other.attaches)
        {
            let first = self.attaches.clone();
            self.attaches.truncate(prefix);
            self.attaches.join_candidates(prefix, [
                (&first, &self.bindings),
                (&other.attaches, &other.bindings),
            ]);
        }
        self.bindings.merge(other.bindings);
    }
}

/// A named write can dispute a call before the first traversal reaches
/// the write. Only the actual back edge can supply a diagnostic witness.
pub(super) struct BackEdge {
    writes: NameSet,
    range: TextRange,
    depth: usize,
    pub(super) calls: Vec<DeferredCall>,
}

impl BackEdge {
    /// Is the call at `call_range` inside this loop? The back edge can only
    /// supply a witness for such a call. A lookup replayed from a stored
    /// value may belong to a call outside the loop that is open at replay.
    pub(super) fn contains(&self, call_range: TextRange) -> bool {
        self.range.contains_range(call_range)
    }

    pub(super) fn reaches(&self, name: &str, state: &FlowState) -> bool {
        if !self.writes.has_named_target(name) {
            return false;
        }
        // A definite write earlier in this iteration kills the back edge
        // only in the frame that owns the loop, not in an eager child.
        state
            .chain
            .get(self.depth)
            .and_then(|frame| frame.callees.get(name))
            .and_then(|binding| binding.last_write)
            .is_none_or(|site| !self.range.contains_range(site))
    }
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

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use aether_parser::parse;
    use aether_parser::RParserOptions;
    use aether_syntax::RFunctionDefinition;
    use biome_rowan::AstNode;
    use biome_rowan::TextRange;

    use super::compose_source_coverage;
    use super::CalleeKind;
    use super::FlowState;
    use super::FlowValue;
    use super::FrameId;
    use super::Lookups;
    use super::PathCoverage;
    use super::ScanEnv;
    use super::ScanOrder;
    use super::StaticValue;
    use super::TrackedFrame;
    use super::UseKind;
    use super::WrittenScope;
    use crate::semantic_index::builder::body_names::tests::first_function;
    use crate::semantic_index::builder::super_targets;
    use crate::semantic_index::builder::SemanticIndexBuilder;
    use crate::stubs::bundled_declarations;
    use crate::value::Value;
    use crate::NoopImportsResolver;

    #[test]
    fn source_coverage_composition() {
        let full = Some(PathCoverage::Full);
        let partial = Some(PathCoverage::Partial);
        for coverage in [full, partial, None] {
            assert_eq!(compose_source_coverage(full, coverage), coverage);
            assert_eq!(compose_source_coverage(coverage, full), coverage);
            assert_eq!(compose_source_coverage(None, coverage), None);
            assert_eq!(compose_source_coverage(coverage, None), None);
        }
        assert_eq!(compose_source_coverage(partial, partial), None);
    }

    fn state_binding(names: &[&str]) -> FlowState {
        let mut state = FlowState::default();
        for name in names {
            write(&mut state, name, FlowValue::unknown());
        }
        state
    }

    fn write(state: &mut FlowState, name: &str, value: FlowValue) {
        state
            .frame_mut(TrackedFrame::Current)
            .write(name.to_string(), value);
    }

    #[test]
    fn test_alias_requires_a_lookup_point() {
        let mut state = FlowState::default();
        let value = FlowValue::Static(StaticValue::without_lookups(Value::Null));
        write(&mut state, "p", value.clone());
        assert!(matches!(
            state.alias("p", ScanOrder::AtSite),
            FlowValue::Static(_)
        ));
        assert!(state.alias("p", ScanOrder::Unordered).is_unknown());

        // Even a stored value can't supply an undecodable or unbound read.
        write(&mut state, r"\x70", value.clone());
        state
            .frame_mut(TrackedFrame::Current)
            .values
            .insert("unbound".into(), value);
        assert!(state.alias(r"\x70", ScanOrder::AtSite).is_unknown());
        assert!(state.alias("unbound", ScanOrder::AtSite).is_unknown());
    }

    #[test]
    fn test_static_read_of_a_frame_keeps_its_lookups() {
        let mut state = FlowState::default();
        write(
            &mut state,
            "e",
            FlowValue::Environment(ScanEnv::Frame(FrameId(1)), Lookups::default()),
        );
        let Some(FlowValue::Environment(_, lookups)) =
            state.frame(TrackedFrame::Current).values.get("e")
        else {
            panic!("missing frame")
        };
        assert!(matches!(
            state.static_value("e", ScanOrder::AtSite),
            Some(Err(Cow::Borrowed(read))) if std::ptr::eq(read, lookups)
        ));
    }

    /// The read gets the block's value on one path and the file's on the
    /// other. It stays exact only when the two values agree.
    #[test]
    fn test_read_joins_the_frames_that_may_bind_it() {
        let path = |path: &str| {
            FlowValue::Static(StaticValue::without_lookups(Value::Character(vec![Some(
                path.to_string(),
            )])))
        };
        let read = |state: &FlowState| match state.static_value("p", ScanOrder::AtSite) {
            Some(Ok(value)) => Some(value.value().clone()),
            _ => None,
        };
        let mut state = FlowState::default();
        write(&mut state, "p", path("a.R"));
        state.push_frame(
            true,
            FrameId::default(),
            WrittenScope::Block(TextRange::default()),
        );
        assert!(matches!(
            state.static_value("p", ScanOrder::AtSite),
            Some(Ok(Cow::Borrowed(_)))
        ));

        // Both arms agree on the value, though only one binds the name in
        // the block's frame.
        let mut arm = state.clone();
        write(&mut arm, "p", path("a.R"));
        let mut same = state.clone();
        same.merge(arm);
        assert_eq!(read(&same), read(&state));

        let mut arm = state.clone();
        write(&mut arm, "p", path("b.R"));
        state.merge(arm);
        assert_eq!(read(&state), None);
        assert!(state.is_bound("p"));

        state.pop_frame();
        assert_eq!(
            read(&state),
            Some(Value::Character(vec![Some("a.R".to_string())]))
        );
    }

    #[test]
    fn test_body_seed_answers_possibly_bound_outside_its_names() {
        // Three entries are too many to copy for this short body.
        let outer = state_binding(&["x", "y", "w"]);
        let body = FlowState::from_seed(
            outer.body_seed(&first_function("function() x + u")),
            FrameId::default(),
            None,
        );

        assert!(body.is_bound("x"));
        assert!(!body.may_be_bound("u"));
        // The seed doesn't know the boundness of names the body doesn't use.
        assert!(!body.is_bound("y"));
        assert!(body.may_be_bound("y"));
        assert!(body.may_be_bound("z"));
    }

    #[test]
    fn test_body_seed_copies_few_entries() {
        let outer = state_binding(&["y"]);
        let body = FlowState::from_seed(
            outer.body_seed(&first_function("function() x + u")),
            FrameId::default(),
            None,
        );

        assert!(body.is_bound("y"));
        assert!(!body.may_be_bound("z"));
    }

    #[test]
    fn test_bind_is_bound() {
        let mut state = FlowState::default();
        write(&mut state, "x", FlowValue::unknown());
        assert!(state.is_bound("x"));
    }

    #[test]
    fn test_merge_one_branch_binding_drops() {
        // `if (c) x <- 1`: the else path is empty, the if path binds `x`, so
        // `x` isn't on every path and drops at the join.
        let mut else_path = FlowState::default();
        let mut if_path = FlowState::default();
        write(&mut if_path, "x", FlowValue::unknown());
        else_path.merge(if_path);
        assert!(!else_path.is_bound("x"));
    }

    #[test]
    fn test_merge_both_branches_binding_persists() {
        // `if (c) x <- 1 else x <- 2`: both paths bind `x`, so it persists.
        let mut else_path = FlowState::default();
        write(&mut else_path, "x", FlowValue::unknown());
        let mut if_path = FlowState::default();
        write(&mut if_path, "x", FlowValue::unknown());
        else_path.merge(if_path);
        assert!(else_path.is_bound("x"));
    }

    #[test]
    fn test_merge_keeps_pre_branch_binding() {
        // `x <- 1; if (c) y <- 1`: `x` is bound before, `y` only in the branch.
        let mut pre = FlowState::default();
        write(&mut pre, "x", FlowValue::unknown());
        let mut if_path = pre.clone();
        write(&mut if_path, "y", FlowValue::unknown());
        let mut else_path = pre;
        else_path.merge(if_path);
        assert!(else_path.is_bound("x"));
        assert!(!else_path.is_bound("y"));
    }

    #[test]
    fn test_merge_loop_body_binding_drops() {
        // `for (i in xs) z <- 1`: `i` is bound before the body, `z` only inside,
        // so `z` drops when the body merges with the pre-loop state.
        let mut pre_body = FlowState::default();
        write(&mut pre_body, "i", FlowValue::unknown());
        let mut post_body = pre_body.clone();
        write(&mut post_body, "z", FlowValue::unknown());
        post_body.merge(pre_body);
        assert!(post_body.is_bound("i"));
        assert!(!post_body.is_bound("z"));
    }

    /// Scan `source` as `build_index()` does, without the walk. Return its
    /// flow state where the file ends and the range of each function literal,
    /// in source order.
    fn scan_exit(source: &str) -> (FlowState, Vec<TextRange>) {
        let tree = parse(source, RParserOptions::default()).tree();
        let mut builder = SemanticIndexBuilder::new(
            tree.syntax().text_trimmed_range(),
            NoopImportsResolver::new(bundled_declarations()),
        );
        builder.scan.super_targets = super_targets::collect(&tree, &builder.resolver);
        builder.scan_file(&tree.statements());
        let literals = tree
            .syntax()
            .descendants()
            .filter_map(RFunctionDefinition::cast)
            .map(|function| function.syntax().text_trimmed_range())
            .collect();
        (builder.scan.bound_so_far, literals)
    }

    fn held_function(state: &FlowState, name: &str) -> Option<TextRange> {
        match state.visible_value(name).as_deref() {
            Some(FlowValue::Function(function)) => Some(function.range),
            _ => None,
        }
    }

    /// Whether `name` is bound on every path, and its callee kind.
    fn callee(state: &FlowState, name: &str) -> Option<(bool, CalleeKind)> {
        let binding = state.file_callees().get(name)?;
        Some((binding.definite, binding.kind))
    }

    #[test]
    fn test_top_level_function_follows_aliases() {
        let (state, literals) = scan_exit("f <- function() 1\ng <- f\nh <- (g)");
        let [literal] = literals[..] else {
            panic!("Expected one literal")
        };
        for name in ["f", "g", "h"] {
            assert_eq!(held_function(&state, name), Some(literal));
            // The identity keeps the callee kind of any other function value.
            assert_eq!(callee(&state, name), Some((true, CalleeKind::Unknown)));
        }
    }

    #[test]
    fn test_rebinding_the_source_keeps_the_alias() {
        for rebinding in ["f <- identity", "f <- 1"] {
            let (state, literals) =
                scan_exit(&format!("f <- function() 1\ng <- f\n{rebinding}\nh <- f"));
            let [literal] = literals[..] else {
                panic!("Expected one literal")
            };
            assert_eq!(held_function(&state, "g"), Some(literal));
            assert_eq!(held_function(&state, "f"), None);
            assert_eq!(held_function(&state, "h"), None);
        }
    }

    #[test]
    fn test_branches_supplying_the_same_function_keep_it() {
        let (state, literals) =
            scan_exit("f <- function() 1\nif (cond) g <- f else { h <- f; g <- h }\nk <- g");
        let [literal] = literals[..] else {
            panic!("Expected one literal")
        };
        assert_eq!(held_function(&state, "g"), Some(literal));
        assert_eq!(held_function(&state, "k"), Some(literal));
        assert_eq!(callee(&state, "g"), Some((true, CalleeKind::Unknown)));
    }

    #[test]
    fn test_distinct_functions_with_the_same_text_are_lost_at_a_join() {
        let (state, literals) = scan_exit(
            "a <- function() 1\nb <- function() 1\n\
             if (cond) g <- a else g <- b\n\
             if (cond) f <- function() 1 else f <- function() 1\n\
             k <- g",
        );
        let [a, b, ..] = literals[..] else {
            panic!("Expected four literals")
        };
        assert_eq!(held_function(&state, "a"), Some(a));
        assert_eq!(held_function(&state, "b"), Some(b));
        for name in ["g", "f", "k"] {
            assert_eq!(held_function(&state, name), None);
            assert!(state
                .visible_value(name)
                .is_some_and(|value| value.is_unknown()));
            assert_eq!(callee(&state, name), Some((true, CalleeKind::Unknown)));
        }
    }

    #[test]
    fn test_missing_arm_loses_the_function() {
        let (state, literals) = scan_exit(
            "f <- function() 1\nif (cond) g <- f\n\
             if (cond) h <- function() 2\nk <- h\n\
             m <- 1\nif (cond) m <- f",
        );
        assert_eq!(literals.len(), 2);
        for name in ["g", "h"] {
            assert_eq!(held_function(&state, name), None);
            assert_eq!(callee(&state, name), Some((false, CalleeKind::Unknown)));
        }
        // `h` may be unbound, so its read supplies no value.
        assert_eq!(held_function(&state, "k"), None);
        // A non-function on one path and a function on the other.
        assert!(matches!(
            state.visible_value("m").as_deref(),
            Some(FlowValue::Other(CalleeKind::Mixed, _))
        ));
        assert_eq!(callee(&state, "m"), Some((true, CalleeKind::Mixed)));
    }

    #[test]
    fn test_vetoed_names_supply_no_function() {
        // A closure may assign `f` with `<<-` at any time, so `f` never holds
        // a value and `g` copies none.
        let (state, literals) =
            scan_exit("f <- function() 1\ng <- f\nset <- function() f <<- identity");
        assert_eq!(held_function(&state, "f"), None);
        assert_eq!(held_function(&state, "g"), None);
        assert_eq!(held_function(&state, "set"), literals.last().copied());

        // The promise may assign `f` later. That vetoes `f` from the call on,
        // but cannot change the closure that `g` already holds.
        let (state, literals) = scan_exit("f <- function() 1\ng <- f\nfoo(f <- identity)\nh <- f");
        let [literal] = literals[..] else {
            panic!("Expected one literal")
        };
        assert!(state.is_vetoed_in(TrackedFrame::Current, "f"));
        assert_eq!(held_function(&state, "f"), None);
        assert_eq!(held_function(&state, "h"), None);
        assert_eq!(held_function(&state, "g"), Some(literal));
    }

    #[test]
    fn test_closure_from_a_factory_has_no_identity() {
        let (state, literals) = scan_exit("make <- function(x) function() x\nh <- make(1)");
        let [outer, _inner] = literals[..] else {
            panic!("Expected two literals")
        };
        assert_eq!(held_function(&state, "make"), Some(outer));
        assert_eq!(held_function(&state, "h"), None);
    }

    /// The block's frame is the literal's defining environment, not the
    /// file's, even when the literal leaves the block as its result.
    #[test]
    fn test_literal_created_in_a_block_has_no_identity() {
        for source in [
            "h <- local(function() 1)",
            "h <- local({ f <- function() 1; f })",
            "f <- function() 1\nh <- local({ f <- function() 2; f })",
        ] {
            let (state, _) = scan_exit(source);
            assert_eq!(held_function(&state, "h"), None);
        }
        // A file-frame literal keeps its identity across the block.
        let (state, literals) = scan_exit("f <- function() 1\nlocal({ g <- f })\nh <- f");
        assert_eq!(held_function(&state, "h"), literals.first().copied());
    }

    #[test]
    fn test_restricted_seed_and_owner_changes() {
        let owner = state_binding(&["assign", "c", "x", "y", "z"]);
        let body = FlowState::from_seed(
            owner.body_seed(&first_function("function() x")),
            FrameId::default(),
            None,
        );
        assert!(body.may_be_bound("assign"));
        let mut hook = FlowState::default();
        hook.inherit_restrictions(&owner);
        assert!(hook.may_be_bound("c"));
        assert_eq!(
            (
                body.lookup("assign", UseKind::Function)
                    .competitor
                    .is_some(),
                hook.lookup("c", UseKind::Function).competitor.is_some()
            ),
            (true, true)
        );
    }
}
