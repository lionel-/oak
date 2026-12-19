//! The scan pass: NSE decisions, bound-name collection and the values names
//! hold, in flow order, ahead of the walk. See the module docs on [`super`]
//! for the scan/walk split.

use std::rc::Rc;

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRParameterName;
use aether_syntax::AnyRValue;
use aether_syntax::RArgumentList;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RForStatement;
use aether_syntax::RIfStatement;
use aether_syntax::RParameters;
use aether_syntax::RStatementList;
use aether_syntax::RSyntaxNode;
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

use super::assignment_name;
use super::assignment_root;
use super::attaches::FlowAttaches;
use super::attaches::PossibleAttaches;
use super::body_names::BodyNames;
use super::control::ActualPlacement;
use super::control::Cursor;
use super::control::Evaluation;
use super::control::LoopVisitor;
use super::control::Scan;
use super::control::Snapshot;
use super::effects::AssignOutcome;
use super::effects::CallEffects;
use super::effects::DeferredCall;
use super::effects::EffectSelection;
use super::effects::EvaluatedExpr;
use super::for_variable_name;
use super::frame_writes;
use super::function_head;
use super::insert_call_writes;
use super::is_super_assignment;
use super::replacement_root;
use super::CallHead;
use super::SemanticIndexBuilder;
use crate::effects::ArgumentEffect;
use crate::effects::ArgumentOrder;
use crate::effects::AssignBinding;
use crate::effects::CallContext;
use crate::effects::CallEnv;
use crate::effects::CalleeResolution;
use crate::effects::EffectSite;
use crate::effects::Effects;
use crate::effects::FrameReads;
use crate::effects::JoinedUses;
use crate::effects::Lookups;
use crate::effects::ResolvedArgumentEffect;
use crate::effects::ScopeContext;
use crate::effects::SelectedEnv;
use crate::effects::SourceEffect;
use crate::effects::SourcePath;
use crate::effects::SourceTarget;
use crate::effects::StaticValue;
use crate::name_set::NameSet;
use crate::resolver::ImportsResolver;
use crate::resolver::SourceResolution;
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
        self.scan.frames.enter();
        self.scan.cursor = Cursor::default();
        self.scan.cursor.dead = self.walk.cursor.dead;
        let range = self.scopes[self.current_scope].range;
        self.scan.attach_entry = self.scan.attached_so_far.len();
        self.scan.order = ScanOrder::AtSite;
        self.scan.write_timing = EvalTiming::Eager;
        self.scan.write_summaries.clear();

        // Each lazy body is scanned once, so its entry can be consumed.
        match self.records.body_scans.remove(&range) {
            // The file scope has no entry: nothing is inherited, so start clean.
            None => {
                self.scan.bound_so_far.clear();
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
                self.scan.bound_so_far = FlowState::from_seed(seed);
                self.scan.attached_inherited = attached_inherited;
                self.scan.attached_on_entry = attached_on_entry;
            },
        }

        for (_id, symbol) in self.walk.symbol_tables[self.current_scope].iter() {
            if symbol.flags().contains(SymbolFlags::IS_BOUND) {
                self.scan.bound_so_far.bind(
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
        if self.scan.import_dependent_write {
            writes.mark_incomplete();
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
                    .callees
                    .bindings
                    .iter()
                    .filter(|(_, binding)| {
                        binding.kind != CalleeKind::Unknown && binding.producers.is_empty()
                    })
                    .map(|(name, binding)| (name.clone(), binding.kind))
                    .collect()
            },
            lazy_targets: self.scan.bound_so_far.lazy_targets().clone(),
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
    /// records the decision in `call_resolutions` for the walk to reuse, and adds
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
    /// - A `Nested + Eager` body is descended into with a save/restore of
    ///   `bound_so_far`, and the names it binds are staged as
    ///   `eager_bindings` for the walk to install without re-scanning.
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
                    self.with_promise_writes(|this| {
                        if let Ok(lhs) = bin.left() {
                            this.scan_expression(&lhs);
                        }
                        if let Ok(rhs) = bin.right() {
                            this.scan_expression(&rhs);
                        }
                    });
                    self.scan_operator_assign(bin);
                }
            },

            AnyRExpression::RCall(call) => {
                self.scan_call(call, None);
            },

            AnyRExpression::RIfStatement(stmt) => {
                self.scan_if(stmt, None);
            },

            _ => {
                self.with_promise_writes(|this| this.scan_descendants(expr.syntax()));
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
            Some((name, _)) if !is_super_assignment(bin) => self.scan_rhs(value, name),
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
                self.invalidate_value(&name);
                FlowValue::unknown()
            },
            Some((name, range)) => {
                let assigned = self.record_binding(name, range, |this| {
                    if this.scan.order == ScanOrder::Unordered {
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
                self.with_promise_writes(|this| this.scan_expression(&target));
                self.scan_replacement(bin, &target);
                FlowValue::unknown()
            },
        }
    }

    /// A branch result belongs to the arm's state, not the joined state.
    /// Leave simple operands for `record_binding()` to evaluate only if the
    /// target can hold a value.
    fn scan_rhs(&mut self, value: &AnyRExpression, target: &str) -> Option<FlowValue> {
        match value {
            AnyRExpression::RBinaryExpression(inner) if inner.is_assignment() => {
                Some(self.scan_assignment(inner))
            },
            AnyRExpression::RCall(call) => Some(self.scan_call(call, Some(target))),
            AnyRExpression::RIfStatement(stmt) => Some(self.scan_if(stmt, Some(target))),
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

    fn scan_result(&mut self, value: AnyRExpression, target: &str) -> FlowValue {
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
    fn can_store_result(&self, name: &str) -> bool {
        !self.scan.cursor.dead &&
            self.scan.order == ScanOrder::AtSite &&
            self.binding_accepts_value(name)
    }

    /// `record_binding()` and `can_store_result()` both require an eager write
    /// to a known, unvetoed name to keep a value. Only `can_store_result()`
    /// checks scan order: at an unordered point, `record_binding()` can still
    /// record that a literal is not a function.
    fn binding_accepts_value(&self, name: &str) -> bool {
        self.scan.write_timing == EvalTiming::Eager &&
            !names_unknown_binding(name) &&
            !self.is_vetoed(name)
    }

    /// An alias shares the binding's value and lookups.
    fn assignment_value(&mut self, value: &AnyRExpression) -> FlowValue {
        match value {
            AnyRExpression::RIdentifier(identifier) => {
                let name = identifier.name_text();
                let value = self.scan.bound_so_far.alias(&name, self.scan.order);
                if let FlowValue::Static(data) = &value {
                    #[cfg(feature = "testing")]
                    ScanBindings { builder: self }
                        .record_static_read(identifier.syntax().text_trimmed_range(), data.value());
                    if !within_budget(data.value()) {
                        return FlowValue::Other(CalleeKind::NonFunction, value.into_lookups());
                    }
                }
                value
            },
            AnyRExpression::RFunctionDefinition(function) if self.in_eager_file_frame() => {
                FlowValue::Function(TopLevelFunction(function.syntax().text_trimmed_range()))
            },
            _ => match literal_value(value).filter(within_budget) {
                Some(value) => FlowValue::Static(StaticValue::without_lookups(value)),
                None => FlowValue::unknown(),
            },
        }
    }

    /// Whether code scanned here runs in the file's top-level frame, in the
    /// order the scan visits it. `scan_scope_is_global()` is not enough: it
    /// also holds in a lazy region such as an `on.exit()` hook, which binds in
    /// the file's frame but runs at a time the scan does not order with the
    /// file's statements. It is false in a `local()` body, which has a frame
    /// of its own.
    fn in_eager_file_frame(&self) -> bool {
        self.scan_scope_is_global() &&
            !self
                .scan
                .open_scopes
                .iter()
                .any(|scope| scope.kind.is_lazy())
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
            replacement_root(target, &self.records.call_resolutions)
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

    /// Index a promise in place for editor lookup, but register its actual
    /// writes on the paths where they occur. Captured syntax never gets here.
    fn with_promise_writes<T>(&mut self, scan: impl FnOnce(&mut Self) -> T) -> T {
        let outer = std::mem::replace(&mut self.scan.write_timing, EvalTiming::Lazy);
        let result = scan(self);
        self.scan.write_timing = outer;
        result
    }

    fn without_lookup_point<T>(&mut self, scan: impl FnOnce(&mut Self) -> T) -> T {
        let outer = std::mem::replace(&mut self.scan.order, ScanOrder::Unordered);
        let result = scan(self);
        self.scan.order = outer;
        result
    }

    /// Only file-level eager flow publishes point-specific candidates.
    /// Lazy lookup must also consider later writes in enclosing scans.
    pub(super) fn in_eager_attach_flow(&self) -> bool {
        self.current_scope == ScopeId::from(0) &&
            !self
                .scan
                .open_scopes
                .iter()
                .any(|scope| scope.kind.is_lazy())
    }

    fn scan_if(&mut self, stmt: &RIfStatement, target: Option<&str>) -> FlowValue {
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
        target: Option<&str>,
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
        let (alternative_end, right_value) = if target.is_some() && omitted {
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
            // intervals cannot span the sibling that was indexed in between.
            let sites = first.attaches.sites_since(watermark).collect();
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
        target: Option<&str>,
    ) -> (Option<TextSize>, FlowValue) {
        let Some(region) = region else {
            return (None, FlowValue::unknown());
        };
        let end = region.syntax().text_trimmed_range().end();
        let value = if let Some(target) = target {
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
        let attached_in_consequence = |site: &AttachSite| {
            consequence
                .iter()
                .any(|other| other.package == site.package)
        };
        let (rejoined, dropped): (Vec<_>, Vec<_>) =
            alternative.into_iter().partition(attached_in_consequence);

        self.record_attach_order_ambiguity(&consequence, &rejoined, range);

        // A lazy source on one arm and a direct attach on the other
        // cover the join, but only the direct attach can select a handler.
        // Keeping the else site for coverage must not promote it to a
        // supplier when the other arm only contributes a mask.
        if !self.scan.mask_only_attaches.is_empty() {
            for site in &rejoined {
                if !consequence.iter().any(|other| {
                    other.package == site.package &&
                        !self.scan.mask_only_attaches.contains(&other.range)
                }) {
                    self.scan.mask_only_attaches.insert(site.range);
                }
            }
        }

        self.end_attach_effects(consequence, consequence_end);
        self.end_attach_effects(dropped, alternative_end);

        for site in rejoined {
            self.scan.attached_so_far.push(site.package, site.range);
        }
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
        if rejoined.len() < 2 {
            return;
        }

        // Packages attached on entry to the arms keep their positions when
        // `library()` repeats them, so they cannot cause an order disagreement.
        // `join_attaches()` adds `rejoined` to `attached_so_far` after this
        // check, so `attached_before_here()` holds only attaches before the
        // `if`.
        let before_if: FxHashSet<&str> = self
            .attached_before_here()
            .map(|(package, _)| package.as_str())
            .collect();

        // `File::diagnostics()` excludes packages attached before the file runs
        // to avoid an indexing cycle (see `SemanticDiagnostic::AmbiguousAttachOrder`).
        // Equal orders remain equal after that filtering, so returning early
        // here cannot suppress a diagnostic that would survive it.
        let packages: FxHashSet<&str> = rejoined
            .iter()
            .map(|site| site.package.as_str())
            .filter(|package| !before_if.contains(package))
            .collect();
        if packages.len() < 2 {
            return;
        }
        let kept = search_order(rejoined, &packages);
        let consequence = search_order(consequence, &packages);
        if consequence == kept {
            return;
        }

        self.records
            .diagnostics
            .push(SemanticDiagnostic::AmbiguousAttachOrder {
                packages: kept.into_iter().map(String::from).collect(),
                consequence_packages: consequence.into_iter().map(String::from).collect(),
                range,
            });
    }

    /// Packages that can supply declarations on every path so far:
    /// the unit's `attached_on_entry` and its own attaches. Earlier entries
    /// in `attached_so_far` can include attaches made after this body runs.
    fn attached_before_here(&self) -> impl Iterator<Item = (&String, TextRange)> {
        let own = self.scan.lookup_sites_since(self.scan.attach_entry);
        self.scan
            .attached_on_entry
            .iter()
            .map(|site| (&site.package, site.range))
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
                .entry(site.range.start())
                .or_default()
                .push((site.package, end));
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
    /// determines both the effects and the result. The fold reads operands
    /// after all arguments have been scanned. It relies on writes preventing
    /// a fold: an operand that writes a name has no static value.
    fn scan_call(&mut self, call: &RCall, target: Option<&str>) -> FlowValue {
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
        let resolution = self.resolve_head(&head, Some(call));
        let (uses, frame_reads) = self.join_argument_uses(call, &resolution);
        self.record_argument_lookups(call, &resolution, &uses, frame_reads);
        let effects = self.resolve_effects(call, &head, &resolution, &uses);
        self.scan_call_effects(call, effects);

        // `` `<-`(p, v) `` writes `p` like `p <- v`, but the scan
        // records no definition for it. Invalidate the target's value
        // without treating it as definitely bound.
        if head.assignment_operator().is_some() {
            self.invalidate_target(call.argument_value(0).as_ref());
        }

        if !target.is_some_and(|name| self.can_store_result(name)) {
            return FlowValue::unknown();
        }
        self.call_result(call, &resolution)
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
            .call_resolutions
            .entry(call.syntax().text_trimmed_range())
            .or_default();
        entry.lookups = lookups;
        entry.frame_reads = frame_reads;
        entry.continuation = resolution.continuation;
    }

    fn call_result(&mut self, call: &RCall, resolution: &CalleeResolution) -> FlowValue {
        let frame = self.scan.frames.current;
        let mut bindings = ScanBindings { builder: self };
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
    fn scan_call_effects(&mut self, call: &RCall, effects: CallEffects) {
        let CallEffects {
            effects:
                Effects {
                    arguments: arg_effects,
                    attach,
                    source,
                    assign,
                },
            evaluated_expr,
            dynamic_source,
            dynamic_attach,
            attach_candidates,
            unknown_write,
            possible_write,
            selection,
            target_lookups,
            continuation,
        } = effects;
        if source.is_some() || attach.is_some() {
            self.records
                .call_resolutions
                .entry(call.syntax().text_trimmed_range())
                .or_default()
                .continuation = continuation;
        }
        // A placed `eval(quote(...))` returns before ordinary call effects.
        if !self.scan.cursor.dead {
            self.scan.import_dependent_write |= target_lookups;
        }
        let quoted_writes = match evaluated_expr {
            Some(EvaluatedExpr::InCaller {
                quoted,
                expr,
                argument,
            }) => {
                self.scan_evaluated_in_caller(call, &quoted, &expr, argument);
                return;
            },
            Some(EvaluatedExpr::Possible(writes)) => Some(writes),
            None => None,
        };

        // Eager argument bodies must not see the enclosing call's attach,
        // source, or assign effects. For example, `local()` in
        // `assign("local", local({ ... }))` resolves before the new binding.
        let enclosing = self.scan.enclosing_selection;
        let effect_selection = selection.max(enclosing);
        self.scan_call_arguments(call, arg_effects, selection);

        // Keep the assignment-site marker even when the call cannot publish
        // a binding. The walk uses it for navigation within the dead code.
        if let Some(bindings) = assign {
            let range = call.syntax().text_trimmed_range();
            self.record_assignments(range, bindings, selection == EffectSelection::Disputed);
        }

        if self.scan.cursor.dead {
            return;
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
                self.record_attach(&package, call_range, None);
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
            self.record_attach(&package, call_range, coverage);
            self.records
                .call_resolutions
                .entry(call_range)
                .or_default()
                .attach = Some((package, coverage));
        }

        // Cache each recognized path with its resolution. The walk reads them
        // back to emit one `Source` semantic call per file. `scan_source_call()`
        // applies what each file writes as it goes, so a later callee in this
        // scope sees the sourced names.
        let mut unresolved_source = false;
        if let Some(SourceEffect { paths, env }) = source {
            let range = call.syntax().text_trimmed_range();
            let destination = self.source_destination(env);
            // Source imports additionally establish bindings and values. Keep
            // their existing veto in repeated or unidentified frames.
            let coverage =
                (effect_selection == EffectSelection::Settled).then_some(PathCoverage::Full);
            // The pinned view needs the same reaching candidates as a use
            // in this branch, including calls with a qualified head.
            if !self.scan.cursor.dead && self.in_eager_attach_flow() {
                self.scan
                    .attached_so_far
                    .record_candidates(range.start(), &mut self.records.attach_candidates);
            }
            let single_path = paths.len() == 1;
            for sourced in paths {
                let (resolutions, is_file) =
                    self.scan_source_call(&sourced, range, destination, coverage);
                let call = self.records.call_resolutions.entry(range).or_default();
                call.single_file = single_path && is_file;
                let entries = &mut call.source;

                // Nothing resolved, so keep the path as written for a consumer
                // to report. A directory that holds no scanned R files lands
                // here too.
                if resolutions.is_empty() {
                    log::trace!(
                        "Source call at {range:?}: no indexed R file resolved for {:?}",
                        sourced.path
                    );
                    unresolved_source = true;
                    entries.push(SourcedFile {
                        path: sourced.path,
                        coverage,
                        resolution: None,
                    });
                    continue;
                }

                entries.extend(resolutions.into_iter().map(|resolution| SourcedFile {
                    path: sourced.path.clone(),
                    coverage,
                    resolution: Some(resolution),
                }));
            }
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
            if let Some(name) = &possible_write {
                writes.insert(name);
            }
            self.invalidate_writes(&writes);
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
    }

    /// Scan an `Eval` call whose expression, `expr`, is returned as syntax by
    /// `quoted`, the call's `argument`, and evaluated in the caller's frame,
    /// as in `eval(quote(x <- 1), environment())`. `quoted` is recorded as a
    /// block that runs in the current frame, so the walk indexes `expr`
    /// there.
    ///
    /// The other arguments are inert (`CallMatch::evaluates_in_caller()`),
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
                effect: None,
                placement: ActualPlacement::Selected,
                before_code: item
                    .ok()
                    .and_then(|arg| arg.value())
                    .is_some_and(|value| value.syntax().text_trimmed_range() != argument),
            })
            .collect();
        for (value, actual) in Actual::in_order(&items, &actuals) {
            if actual.before_code {
                self.scan_ordinary_argument(&value);
            } else {
                self.scan_quoted_block_in_caller(quoted, expr);
            }
        }
        self.records
            .call_resolutions
            .entry(call.syntax().text_trimmed_range())
            .or_default()
            .arguments = ArgumentEffects::Scanned(actuals);
    }

    fn scan_quoted_block_in_caller(&mut self, quoted: &RCall, expr: &AnyRExpression) {
        let Ok(quoted_args) = quoted.arguments() else {
            return;
        };
        let block = expr.syntax().text_trimmed_range();
        let arguments = quoted_args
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
                    order: ArgumentOrder::Written,
                }
            })
            .collect();
        self.scan_call_arguments(quoted, Some(arguments), EffectSelection::Settled);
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
    /// no values.
    ///
    /// Where candidates disagree, treat eager bodies as ordinary arguments.
    /// Quoted or deferred bodies may instead execute at an unknown time, so
    /// veto the names they may write.
    fn scan_call_arguments(
        &mut self,
        call: &RCall,
        arguments: Option<Vec<ArgumentEffect>>,
        selection: EffectSelection,
    ) {
        let Ok(args) = call.arguments() else { return };
        let items = args.items();
        let string_sites: Vec<_> = self
            .records
            .call_resolutions
            .get(&call.syntax().text_trimmed_range())
            .map(|resolution| {
                resolution
                    .lookups
                    .iter()
                    .map(|lookup| lookup.site)
                    .collect()
            })
            .unwrap_or_default();
        let Some(arguments) = arguments else {
            for arg in items.iter().flatten() {
                if let Some(value) = arg.value() {
                    self.scan_ordinary_argument(&value);
                    self.record_string_lookup(&value, &string_sites);
                }
            }
            return;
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
                    effect: argument.effect,
                    placement,
                    before_code: !argument.uncertain && argument.order == ArgumentOrder::BeforeCode,
                }
            })
            .collect();
        for (value, actual) in Actual::in_order(&items, &actuals) {
            let enclosing = self.scan.enclosing_selection;
            if actual.uncertain {
                // Only a disagreement about this actual can make its nested
                // effects less certain. A dispute about another argument or
                // the call's own effects does not change how this one runs.
                self.scan.enclosing_selection = enclosing.max(selection);
            }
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
            LoopVisitor::<Scan>::in_actual(self, actual.placement, &value, |this| {
                if elsewhere {
                    this.without_lookup_point(|this| this.scan_argument(&value, actual));
                    if unplaced_eager_body {
                        this.unknown_write();
                    }
                    if unplaced_lazy_body {
                        this.veto_argument_writes(&value);
                        this.record_unplaced_lazy_bindings(&value);
                    }
                } else {
                    this.scan_argument(&value, actual);
                    // The walk records lookups only at ordinary arguments.
                    if actual.effect.is_none() {
                        this.record_string_lookup(&value, &string_sites);
                    }
                }
            });
            self.scan.enclosing_selection = enclosing;
        }
        let resolution = self
            .records
            .call_resolutions
            .entry(call.syntax().text_trimmed_range())
            .or_default();
        resolution.arguments = ArgumentEffects::Scanned(actuals);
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

    fn scan_ordinary_argument(&mut self, value: &AnyRExpression) {
        LoopVisitor::<Scan>::in_region(self, Evaluation::PossibleArgument, value, |this| {
            this.with_promise_writes(|this| this.scan_expression(value))
        });
    }

    fn scan_argument(&mut self, value: &AnyRExpression, actual: &Actual) {
        if !actual.uncertain {
            return self.scan_chosen_argument(value, actual);
        }
        // If another callee might receive a promise, its writes can outlive
        // this call. For a selected capture or deferred body whose syntax is
        // not visited now, also account for the alternate's named targets.
        if matches!(
            actual.effect,
            Some(
                ResolvedArgumentEffect::Quote { .. } |
                    ResolvedArgumentEffect::EvalQ {
                        timing: EvalTiming::Lazy,
                        ..
                    }
            )
        ) {
            self.veto_argument_writes(value);
        }
        self.with_promise_writes(|this| this.scan_chosen_argument(value, actual));
    }

    fn scan_chosen_argument(&mut self, value: &AnyRExpression, actual: &Actual) {
        match &actual.effect {
            None => self.scan_ordinary_argument(value),
            // Quoted argument: only the unquoted holes are live. Scan these,
            // suppress the rest.
            Some(ResolvedArgumentEffect::Quote { holes }) => {
                for hole in holes {
                    LoopVisitor::<Scan>::visit_hole(self, hole);
                }
            },
            Some(ResolvedArgumentEffect::EvalQ { env, timing }) => match (env, timing) {
                // Calls like `evalq()`. `evalq(expr)` runs its body at
                // the call site in the current frame, so the body
                // continues the frame's statements. Its writes are the
                // frame's own and outlive the call, unlike those of
                // `local()`. NSE code is assumed not to reach past the
                // call with `return()` or `on.exit()`.
                //
                // Other shapes may select another environment, so
                // withhold reads inside and record that the write set may be incomplete.
                (EvalEnv::Current, EvalTiming::Eager) => {
                    LoopVisitor::<Scan>::in_region(
                        self,
                        actual.evaluation(*env, *timing),
                        value,
                        |this| this.scan_expression(value),
                    );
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
                        order: self.scan.order,
                        write_timing: self.scan.write_timing,
                        enclosing_selection: self.scan.enclosing_selection,
                    });
                },

                // Calls like `local()`. Its body runs eagerly at the call
                // site, so its environment IS the current `bound_so_far`.
                // Descend now and save the names in `eager_bindings` so the
                // walk has access to them. No `bound_so_far` reset: the child
                // sees exactly what `begin_scan()` would have seeded.
                // No `record_enclosing_flow()`: eager `Nested` bodies are
                // never scanned at walk time, so nothing would read it.
                //
                // A fresh child of the caller can inherit values. In an
                // unidentified environment, withhold reads inside and
                // invalidate only identified writes afterwards.
                //
                // Even a fresh child can write the outer frame through
                // `assign(..., inherits = TRUE)` or a global `source()`.
                // Invalidate every name it may write when leaving it.
                (EvalEnv::Nested, EvalTiming::Eager) => {
                    let outer = self.scan.bound_so_far.snapshot();
                    self.scan.bound_so_far.callees.enter();
                    self.scan.write_summaries.push(NameSet::default());

                    let range = value.syntax().text_trimmed_range();
                    let watermark = self.scan.deferred_bodies.len();
                    let owner = self.scan.frames.enter();
                    self.scan.open_scopes.push(OpenScope {
                        kind: actual.placement.nested_scope(EvalTiming::Eager),
                        bindings: BindingSites::new(),
                    });
                    LoopVisitor::<Scan>::in_region(
                        self,
                        actual.evaluation(*env, *timing),
                        value,
                        |this| {
                            this.scan_expression(value);

                            // Drain deferred bodies before popping this frame
                            // so their bindings belong to it, not its parent.
                            this.scan_deferred_bodies(watermark);
                        },
                    );

                    self.scan.frames.current = owner;
                    self.leave_region(outer, actual.placement == ActualPlacement::Unidentified);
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
                },

                // Calls like `reactive()`. Its body runs at an unknown
                // later time, so it's a child scope scanned when the walk
                // enters it. Record the names it inherits for its callee
                // resolution, same as a function body.
                (EvalEnv::Nested, EvalTiming::Lazy) => {
                    self.record_enclosing_flow(value.syntax());
                },
            },
        }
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
                order,
                write_timing,
                enclosing_selection,
            } in batch
            {
                let owner =
                    std::mem::replace(&mut self.scan.bound_so_far, FlowState::from_seed(seed));
                let old_selection =
                    std::mem::replace(&mut self.scan.enclosing_selection, enclosing_selection);
                let old_order = std::mem::replace(&mut self.scan.order, order);
                let old_timing = std::mem::replace(&mut self.scan.write_timing, write_timing);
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
                });

                LoopVisitor::<Scan>::in_region(self, Evaluation::Isolated, &body, |this| {
                    this.scan.cursor.dead = dead;
                    this.scan_expression(&body)
                });

                self.scan.open_scopes.pop();
                self.scan.order = old_order;
                self.scan.write_timing = old_timing;
                self.scan.enclosing_selection = old_selection;
                self.leave_region(owner, true);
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
    fn record_assignments(
        &mut self,
        range: TextRange,
        bindings: Vec<AssignBinding>,
        disputed: bool,
    ) {
        let coverage = (!disputed).then_some(PathCoverage::Full);
        for binding in bindings {
            if disputed {
                self.invalidate_value(&binding.name);
                if !self.scan.cursor.dead {
                    self.record_binding_site(binding.name.clone(), EffectSite::Unconfirmed);
                }
            } else {
                self.record_binding(binding.name.clone(), range, |_| FlowValue::unknown());
            }
            self.records
                .call_resolutions
                .entry(range)
                .or_default()
                .assign
                .push((binding, coverage));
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
        self.without_lookup_point(|this| {
            this.with_promise_writes(|this| {
                for param in params.items().iter() {
                    let Ok(param) = param else { continue };
                    let Some(default) = param.default() else {
                        continue;
                    };
                    if let Ok(value) = default.value() {
                        this.scan_expression(&value);
                    }
                }
            })
        });
    }

    /// Resolve one `sourced` path, bind the names it brings in, and return its
    /// resolutions and whether it names a file. A directory yields one per R file
    /// in it, in load order; a file yields at most one. Empty when the resolver
    /// can't locate the target.
    fn scan_source_call(
        &mut self,
        sourced: &SourcePath,
        source_range: TextRange,
        destination: SourceDestination,
        coverage: Option<PathCoverage>,
    ) -> (Vec<SourceResolution>, bool) {
        // FileOrDir prefers a file. A directory with only one entry is
        // still a directory, not a direct call of that file.
        let (mut resolutions, is_file) = match sourced.target {
            SourceTarget::File => (
                self.resolver
                    .resolve_source(&sourced.path)
                    .into_iter()
                    .collect(),
                true,
            ),
            SourceTarget::Dir(walk) => {
                (self.resolver.resolve_source_dir(&sourced.path, walk), false)
            },
            SourceTarget::FileOrDir(walk) => match self.resolver.resolve_source(&sourced.path) {
                Some(resolution) => (vec![resolution], true),
                None => (self.resolver.resolve_source_dir(&sourced.path, walk), false),
            },
        };

        for resolution in &mut resolutions {
            self.record_source_resolution(resolution, source_range, destination, coverage);
        }
        (resolutions, is_file)
    }

    /// Where the selected environment is relative to the frame being scanned.
    fn source_destination(&self, env: SelectedEnv) -> SourceDestination {
        if env.is_caller(self.scan_scope_is_global()) {
            SourceDestination::CurrentFrame
        } else {
            SourceDestination::GlobalFromChild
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
    /// established only when the code certainly runs in the current frame
    /// (see [`SourceDestination`]).
    fn record_source_resolution(
        &mut self,
        resolution: &mut SourceResolution,
        source_range: TextRange,
        destination: SourceDestination,
        coverage: Option<PathCoverage>,
    ) {
        let writes = &resolution.writes;
        self.scan.super_targets.extend(writes.super_targets.clone());
        // A child frame's scan doesn't track the global environment, so a
        // delayed write landing there vetoes its target file-wide, as a `<<-`
        // target does.
        match destination {
            SourceDestination::CurrentFrame => {
                self.scan
                    .bound_so_far
                    .veto_names(writes.lazy_targets.clone());
            },
            SourceDestination::GlobalFromChild => {
                self.scan.super_targets.extend(writes.lazy_targets.clone());
            },
        }
        let written = writes
            .non_exported_targets
            .names()
            .chain(writes.super_targets.names());
        for name in written.chain(writes.lazy_targets.names()) {
            self.invalidate_value(name);
        }

        // Sourced names originate in another file, so they have no binding site
        // here. Anchor the overwrite range at the `source()` call instead.
        // Cache caller-relative coverage so the walk uses the same decision.
        for (name, export_coverage) in &mut resolution.exports {
            let kind = if matches!(destination, SourceDestination::CurrentFrame) &&
                !self.is_vetoed(name) &&
                self.scan.order == ScanOrder::AtSite &&
                self.scan.write_timing == EvalTiming::Eager
            {
                resolution.callees.get(name).copied().unwrap_or_default()
            } else {
                CalleeKind::Unknown
            };
            if matches!(destination, SourceDestination::GlobalFromChild) {
                self.scan.bound_so_far.callees.untracked_writes.insert(name);
            }
            if !kind.skips(UseKind::Function) {
                resolution.callees.remove(name);
            }
            *export_coverage = compose_source_coverage(coverage, *export_coverage);
            if *export_coverage != Some(PathCoverage::Full) {
                let site = EffectSite::from_coverage(*export_coverage, source_range);
                self.note_write(name);
                self.scan.bound_so_far.possible_write(name, kind, site);
                self.record_sites(
                    name.clone(),
                    site,
                    kind.competes(UseKind::Function).then_some(site),
                );
                continue;
            }
            let constant = if matches!(destination, SourceDestination::CurrentFrame) &&
                self.scan.order == ScanOrder::AtSite
            {
                resolution.constants.get(name)
            } else {
                None
            };
            let value = match constant {
                Some(value) => FlowValue::Static(StaticValue::sourced(value.clone())),
                None => FlowValue::Other(kind, Lookups::default()),
            };
            self.record_binding(name.clone(), source_range, |_| value);
        }

        if writes.has_dynamic_exports() {
            self.unknown_write();
        }

        for package in &resolution.packages {
            // A function or lazy NSE scope has no pinned caller. Its
            // forwarded packages can mask a callee but cannot establish a
            // new declaration. File hooks share the file's arena scope.
            if coverage == Some(PathCoverage::Full) &&
                self.scopes[self.current_scope].kind.is_lazy()
            {
                self.scan.mask_only_attaches.insert(source_range);
                self.scan.attached_so_far.include(AttachSite {
                    package: package.clone(),
                    range: source_range,
                });
            }
            // Even a fully covered source needs an interval: the call can
            // be inside one arm of an `if`.
            self.record_attach(package, source_range, coverage);
        }
    }

    /// Only a fully covered attach joins the current order. An unconfirmed
    /// attach can still mask a callee but cannot witness a diagnostic, and
    /// it may attach a package other than `package`. An attach of a package
    /// already attached on every path leaves it in place, so it cannot
    /// change which function a later call finds.
    fn record_attach(&mut self, package: &str, range: TextRange, coverage: Option<PathCoverage>) {
        let status = if coverage.is_none() {
            AttachStatus::Unconfirmed
        } else if self
            .attached_before_here()
            .any(|(attached, _)| attached == package)
        {
            AttachStatus::Noop
        } else {
            AttachStatus::Confirmed
        };
        let sites = self.scan.attach_status.entry(range).or_default();
        match sites.iter_mut().find(|(site, _)| site == package) {
            Some((_, recorded)) => *recorded = (*recorded).max(status),
            None => sites.push((package.to_owned(), status)),
        }
        if !self.scopes[self.current_scope].kind.is_lazy() {
            self.scan.attached_anywhere.push((
                package.to_owned(),
                EffectSite::from_coverage(coverage, range),
            ));
        }
        if coverage == Some(PathCoverage::Full) {
            self.scan.attached_so_far.push(package.to_owned(), range);
        } else {
            self.scan.attached_so_far.unconfirmed(package, range);
        }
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
            attached_on_entry: self
                .attached_before_here()
                .map(|(package, range)| AttachSite {
                    package: package.clone(),
                    range,
                })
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
        if self.scan.cursor.dead {
            return FlowValue::unknown();
        }
        if names_unknown_binding(&name) {
            self.unknown_write();
        }
        // Register any outstanding write first. Assignment and source imports
        // then use the same rule; neither needs a separate write permission.
        self.note_write(&name);
        let value = if self.binding_accepts_value(&name) {
            evaluate(self)
        } else {
            FlowValue::unknown()
        };
        let site = if self.scan.enclosing_selection == EffectSelection::Disputed {
            EffectSite::Unconfirmed
        } else {
            EffectSite::Witness(range)
        };
        self.scan
            .bound_so_far
            .bind(name.clone(), value.clone(), site);
        let competitor = (value.kind().competes(UseKind::Function) || !value.lookups().is_empty())
            .then_some(site);
        self.record_sites(name, site, competitor);
        value
    }

    fn record_binding_site(&mut self, name: String, site: EffectSite) {
        self.record_sites(name, site, Some(site));
    }

    fn record_sites(&mut self, name: String, site: EffectSite, competitor: Option<EffectSite>) {
        for frame in self.scan.open_scopes.iter_mut().rev() {
            if frame.kind.owns_bindings() {
                frame.bindings.add(name, site, competitor);
                return;
            }
        }
        self.scan.bound_anywhere[self.current_scope].add(name, site, competitor);
    }

    /// Invalidate `name`'s value without making it definitely bound. Used for
    /// writes whose frame is not tracked separately (`x <<- v`, `x[1] <<- v`)
    /// and writes the index records no binding for (`"x"[1] <- v`).
    fn invalidate_value(&mut self, name: &str) {
        if self.scan.cursor.dead {
            return;
        }
        if names_unknown_binding(name) {
            self.unknown_write();
        }
        self.note_write(name);
        self.scan
            .bound_so_far
            .possible_write(name, CalleeKind::Unknown, EffectSite::Unconfirmed);
        self.scan.bound_so_far.callees.untracked_writes.insert(name);
    }

    /// Invalidate the values of `names`, each as `invalidate_value()` does,
    /// and record an unknown write if the target list is incomplete.
    fn invalidate_writes(&mut self, names: &NameSet) {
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
        if self.scan.write_timing == EvalTiming::Lazy {
            self.scan.bound_so_far.veto_all();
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
        if let Some(summary) = self.scan.write_summaries.last_mut() {
            summary.insert(name);
        }
        if self.scan.write_timing == EvalTiming::Lazy {
            self.scan.bound_so_far.veto(name);
        }
    }

    /// Restore the outer bindings, then invalidate values the region may
    /// have overwritten, including writes from branches dropped at a join.
    /// Restoring alone could revive a stale value after an escaping write
    /// such as `local(assign("p", v, inherits = TRUE))`.
    ///
    /// Keep vetoes, possibly bound names and the hook-order uncertainty.
    /// Propagate invalidations to the enclosing region's write summary.
    fn leave_region(&mut self, outer: FlowState, may_share_frame: bool) {
        let summary = self.scan.write_summaries.pop().unwrap_or_default();
        let mut inner = std::mem::replace(&mut self.scan.bound_so_far, outer);
        let mut callees = std::mem::take(&mut inner.callees);
        self.scan.bound_so_far.absorb(inner);

        // The hook-order uncertainty, if the region set it, came back through
        // `absorb()`.
        if summary.is_incomplete() {
            self.unknown_write();
        }
        for name in summary.names() {
            // Preserve the ordinary value veto, but a private assignment
            // cannot change the callee in the parent frame.
            if callees.untracked_writes.has_named_target(name) || self.is_vetoed(name) {
                self.invalidate_value(name);
                continue;
            }
            self.note_write(name);
            self.scan.bound_so_far.invalidate(name);
            if may_share_frame {
                if let Some(binding) = callees.bindings.remove(name) {
                    self.scan.bound_so_far.callees.include(name, binding);
                }
            }
        }
    }

    fn is_vetoed(&self, name: &str) -> bool {
        self.scan.bound_so_far.is_vetoed(name) || self.scan.super_targets.has_named_target(name)
    }

    /// For a name not definitely bound here, determine whether writes may
    /// make a bare call reach a different function than imports lookup finds.
    /// Unordered hooks and file-wide `<<-` targets prevent trusting the
    /// imported function, as does a region whose code may run again after
    /// a rebinding or in an environment the scan can't identify.
    pub(super) fn has_ordinary_rebinding(&self, sym: &str) -> bool {
        let state = &self.scan.bound_so_far;
        self.scan.order != ScanOrder::AtSite ||
            state.is_vetoed(sym) ||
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

/// What the scan resolved a single call to, for the walk to reuse. A call can
/// carry several of these at once.
///
/// - `arguments`: the per-argument evaluation effects the call resolved to,
///   filled in flow order and consumed once by the walk.
/// - `attach`: the package a `library()`/`require()` call attaches, recognized
///   shadow-aware on the resolve path. The walk reads it back to emit a scoped
///   `SemanticCall::Attach`.
/// - `source`: the files a recognized `source()` call brings in, each with its
///   resolution.
/// - `assign`: the bindings `assign()`-like calls create in the current scope.
/// - `lookups`: the function lookups the callee adds at its arguments, taken
///   once by the walk.
#[derive(Default)]
pub(super) struct CallResolution {
    pub(super) continuation: CalleeContinuation,
    pub(super) arguments: ArgumentEffects,
    pub(super) attach: Option<(String, Option<PathCoverage>)>,
    pub(super) source: Vec<SourcedFile>,
    pub(super) single_file: bool,
    pub(super) assign: Vec<(AssignBinding, Option<PathCoverage>)>,
    pub(super) lookups: Vec<PublishedLookup>,
    /// The environment arguments read to decide where the lookups read.
    pub(super) frame_reads: FrameReads,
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

/// Where the code of a resolved source call runs, relative to the frame being
/// scanned.
#[derive(Clone, Copy)]
enum SourceDestination {
    /// The scanned frame: `source(local = TRUE)`, or a global `source()`
    /// evaluated at the top level of the file.
    CurrentFrame,
    /// The global environment, from a function body or a `local()` body. The
    /// exports are bound without values, as the walk binds them in the
    /// current scope.
    GlobalFromChild,
}

/// The file scan unit's state where the file ends (see `scan_file()`).
#[derive(Default)]
pub(super) struct FileExit {
    /// The named targets of top-level writes and whether others may exist.
    pub(super) writes: NameSet,
    /// The names bound on every path that hold a value static evaluation
    /// found exactly, with that value.
    pub(super) values: Vec<(String, StaticValue)>,
    pub(super) callees: FxHashMap<String, CalleeKind>,
    /// The names a delayed write may assign after the file ends.
    pub(super) lazy_targets: NameSet,
}

/// A single file a `source()` call brings in: its statically-extracted path and
/// the resolution the scan computed for it (`None` when it didn't resolve).
#[derive(Clone)]
pub(super) struct SourcedFile {
    pub(super) coverage: Option<PathCoverage>,
    pub(super) path: String,
    pub(super) resolution: Option<SourceResolution>,
}

/// Backs a [`CallContext`]'s [`ScopeContext`] with live scan state. Resolving
/// a nested callee may mutate the imports cache, so this holds the builder
/// mutably.
///
/// [`CallContext`]: crate::effects::CallContext
pub(super) struct ScanBindings<'a, R: ImportsResolver> {
    pub(super) builder: &'a mut SemanticIndexBuilder<R>,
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

    fn environment(&self, name: &str) -> Option<(SelectedEnv, &Lookups)> {
        let scan = &self.builder.scan;
        if scan.order != ScanOrder::AtSite || names_unknown_binding(name) {
            return None;
        }
        let FlowValue::Environment(env, lookups) = scan.bound_so_far.values.get(name)? else {
            return None;
        };
        let selected = match env {
            ScanEnv::Frame(frame) if *frame == scan.frames.current => SelectedEnv::Caller,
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

    fn static_value(&self, name: &str) -> Option<Result<&StaticValue, &Lookups>> {
        let scan = &self.builder.scan;
        scan.bound_so_far.static_value(name, scan.order)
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

/// The scan's binding state: whether each name is bound on every
/// path reaching the current point of the current scan unit, and what the
/// names bound on every path hold. Branch and loop joins intersect definite
/// boundness, so a binding made on only some paths is definite inside its
/// branch and only possible after the join.
///
/// It's the scan's own flow state, a coarse variant of the walk's use-def map,
/// which isn't built yet. `is_bound` answers "is this name definitely bound
/// here?" so the scan can tell whether a callee is shadowed and decide whether a
/// call is NSE. A conditional shadow drops out here, so it falls through to the
/// effect and the walk records the ambiguity. `static_value()` supplies
/// values and evaluation lookups for identifier reads.
///
/// Possibly bound names, vetoes and the hook-order uncertainty accumulate along
/// each path. Joins take their union, and `absorb()` preserves them when
/// leaving a region.
#[derive(Clone, Default)]
pub(super) struct FlowState {
    names: NameBoundness,
    /// Annotations need per-frame evidence in addition to `names`. Ordinary
    /// reads use the visible value across all frames, including a value
    /// shared by an inherited binding and a conditional local write.
    callees: CalleeFrame,
    /// What definitely bound names hold, for those whose value is more than
    /// [`FlowValue::unknown()`]. A definitely bound name without an entry
    /// holds an unknown value, so clearing the table forgets every value
    /// without touching boundness.
    values: FxHashMap<String, FlowValue>,
    /// Names that hold no value for the rest of the frame, because a write
    /// to them may run later than the scan sees it. Unknown targets are
    /// recorded for export completeness, not as lexical vetoes.
    lazy_targets: NameSet,
    /// Hook order is unknown, so a sibling hook may have rebound a callee.
    unordered_hooks: bool,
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

    /// Keep the names `inner`, a region of the same scan unit, binds on some
    /// path, as possibly bound where this state lacks them.
    fn absorb(&mut self, inner: NameBoundness) {
        for name in inner.entries.into_keys() {
            self.entries
                .entry(name)
                .or_insert(BindingStatus::MaybeBound);
        }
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

#[derive(Clone, Default)]
struct CalleeFrame {
    bindings: FxHashMap<String, CalleeBinding>,
    parent: Option<Rc<CalleeFrame>>,
    depth: usize,
    /// Writes without a tracked destination, plus writes to the global frame.
    /// Invalidate the parent even on exit from a private frame: a disputed
    /// write may be local, but the scan cannot rely on that here.
    untracked_writes: NameSet,
}

impl CalleeFrame {
    fn enter(&mut self) {
        let parent = std::mem::take(self);
        self.depth = parent.depth + 1;
        self.parent = Some(Rc::new(parent));
    }

    fn frames(&self) -> impl Iterator<Item = &Self> {
        std::iter::successors(Some(self), |frame| frame.parent.as_deref())
    }

    fn inherited(names: &NameBoundness) -> Self {
        let mut frame = Self::default();
        for (name, status) in &names.entries {
            let mut binding = CalleeBinding::new(CalleeKind::Unknown, EffectSite::Unconfirmed);
            binding.definite = *status == BindingStatus::DefinitelyBound;
            frame.bindings.insert(name.clone(), binding);
        }
        frame.enter();
        frame
    }

    /// Join a possible overwrite with the previous alternatives. It cannot
    /// make a previously absent name definite or unbind an existing one.
    fn include(&mut self, name: &str, mut binding: CalleeBinding) {
        binding.last_write = None;
        if let Some(previous) = self.bindings.get_mut(name) {
            binding.definite = true;
            previous.join(binding);
        } else {
            binding.definite = false;
            self.bindings.insert(name.to_string(), binding);
        }
    }

    fn join(&mut self, mut other: Self) {
        self.untracked_writes.extend(other.untracked_writes);
        for (name, binding) in &mut self.bindings {
            if let Some(right) = other.bindings.remove(name) {
                binding.join(right);
            } else {
                binding.definite = false;
                binding.last_write = None;
            }
        }
        for (name, mut binding) in other.bindings {
            binding.definite = false;
            binding.last_write = None;
            self.bindings.insert(name, binding);
        }
    }
}

#[derive(Default)]
pub(super) struct LocalLookup {
    pub(super) coverage: FrameCoverage,
    pub(super) competitor: Option<EffectSite>,
    pub(super) producers: Lookups,
}

impl FlowState {
    pub(super) fn lookup(&self, name: &str, kind: UseKind) -> LocalLookup {
        let mut lookup = LocalLookup::default();
        if !self.may_be_bound(name) {
            return lookup;
        }
        if !self.names.entries.contains_key(name) {
            // The restricted seed cannot rule out names outside its domain.
            lookup.competitor = Some(EffectSite::Unconfirmed);
            return lookup;
        }
        let mut frame = &self.callees;
        loop {
            let binding = frame.bindings.get(name);
            let coverage = if let Some(binding) = binding {
                let skip = binding.kind.skips(kind);
                if skip {
                    lookup.producers = lookup.producers.join(binding.producers.clone());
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
            if coverage.ends_path() || frame.parent.is_none() {
                lookup.coverage = coverage;
                break;
            }
            let Some(parent) = &frame.parent else { break };
            frame = parent;
        }
        lookup
    }

    fn from_seed(seed: InheritedBindings) -> FlowState {
        FlowState {
            callees: CalleeFrame::inherited(&seed.names),
            names: seed.names,
            values: FxHashMap::default(),
            lazy_targets: NameSet::default(),
            unordered_hooks: seed.unordered_hooks,
        }
    }

    /// Whether `name` is bound on every path reaching the current point.
    pub(super) fn is_bound(&self, name: &str) -> bool {
        self.names.get(name) == Some(BindingStatus::DefinitelyBound)
    }

    fn may_be_bound(&self, name: &str) -> bool {
        self.names.get(name).is_some()
    }

    fn has_unordered_hooks(&self) -> bool {
        self.unordered_hooks
    }

    fn is_vetoed(&self, name: &str) -> bool {
        self.lazy_targets.has_named_target(name)
    }

    fn lazy_targets(&self) -> &NameSet {
        &self.lazy_targets
    }

    fn can_read_value(&self, name: &str, order: ScanOrder) -> bool {
        order == ScanOrder::AtSite && !names_unknown_binding(name) && self.is_bound(name)
    }

    fn alias(&self, name: &str, order: ScanOrder) -> FlowValue {
        match self.values.get(name) {
            Some(value @ FlowValue::Environment(..)) => value.clone(),
            Some(value) if self.can_read_value(name, order) => value.clone(),
            _ => FlowValue::unknown(),
        }
    }

    /// What `name` holds, for a name bound on every path (see
    /// [`ScopeContext::static_value()`]).
    fn static_value(&self, name: &str, order: ScanOrder) -> Option<Result<&StaticValue, &Lookups>> {
        if !self.can_read_value(name, order) {
            return None;
        }
        match self.values.get(name) {
            Some(FlowValue::Static(value)) => Some(Ok(value)),
            Some(FlowValue::Other(_, lookups) | FlowValue::Environment(_, lookups)) => {
                Some(Err(lookups))
            },
            Some(FlowValue::Function(_)) | None => Some(Err(Lookups::empty())),
        }
    }

    /// The names bound on every path that hold a value static evaluation
    /// found exactly, with that value.
    fn static_values(&self) -> impl Iterator<Item = (String, StaticValue)> + '_ {
        self.values.iter().filter_map(|(name, value)| match value {
            FlowValue::Static(value) => Some((name.clone(), value.clone())),
            FlowValue::Other(..) | FlowValue::Environment(..) | FlowValue::Function(_) => None,
        })
    }

    pub(super) fn names_covered_by(&self, names: &NameSet) -> bool {
        self.names
            .entries
            .keys()
            .all(|name| names.has_named_target(name))
    }

    pub(super) fn possible_competitors(&self) -> NameSet {
        self.callees
            .frames()
            .flat_map(|frame| frame.bindings.keys())
            .filter(|name| self.lookup(name, UseKind::Function).competitor.is_some())
            .map(String::as_str)
            .collect()
    }

    pub(super) fn possible_binding_names(&self) -> NameSet {
        self.names.entries.keys().map(String::as_str).collect()
    }

    fn snapshot(&self) -> FlowState {
        self.clone()
    }

    /// Capture what the lazy `body` defined at the current point inherits.
    fn body_seed(&self, body: &RSyntaxNode) -> InheritedBindings {
        InheritedBindings {
            names: self.names.seed(body),
            unordered_hooks: self.unordered_hooks,
        }
    }

    /// Inherit the owner's vetoes and hook-order uncertainty, and mark its names
    /// as possibly bound. Do not copy its values or definite boundness.
    fn inherit_restrictions(&mut self, owner: &FlowState) {
        for name in owner.names.entries.keys() {
            if !self.names.entries.contains_key(name) {
                self.callees.include(
                    name,
                    CalleeBinding::new(CalleeKind::Unknown, EffectSite::Unconfirmed),
                );
            }
        }
        self.names.inherit_possible(&owner.names);
        self.lazy_targets.extend(owner.lazy_targets.clone());
        self.unordered_hooks |= owner.unordered_hooks;
    }

    /// Join another path's state at a branch or loop join: a name stays
    /// definitely bound only if it is on both paths, so a binding made on
    /// just one path becomes possible, and the values of the names that stay
    /// definite are joined.
    fn merge(&mut self, other: FlowState) {
        let FlowState {
            names: other_names,
            callees,
            values: other_values,
            lazy_targets,
            unordered_hooks,
        } = other;

        self.callees.join(callees);
        self.names.join(other_names);
        self.merge_values(other_values);
        self.lazy_targets.extend(lazy_targets);
        self.unordered_hooks |= unordered_hooks;
    }

    /// Join the values of the names that stayed definitely bound in
    /// `merge()`. A name without an entry on one path holds an unknown value
    /// there: when only one arm rewrites an inherited name, its constant
    /// doesn't survive the join but its lookups do.
    ///
    /// This state's value goes first, because a union of lookups keeps the
    /// first record for each call site.
    fn merge_values(&mut self, mut other: FxHashMap<String, FlowValue>) {
        let names = &self.names;
        let is_bound = |name: &str| names.get(name) == Some(BindingStatus::DefinitelyBound);

        self.values.retain(|name, value| {
            let other_value = other.remove(name);
            if !is_bound(name) {
                return false;
            }
            let other_value = other_value.unwrap_or_else(FlowValue::unknown);
            *value = std::mem::replace(value, FlowValue::unknown()).join(other_value);
            !value.is_unknown()
        });

        for (name, other_value) in other {
            let value = FlowValue::unknown().join(other_value);
            if is_bound(&name) && !value.is_unknown() {
                self.values.insert(name, value);
            }
        }
    }

    /// Preserve possibly bound names, vetoes and unknown writes from `inner`
    /// without replacing this state's definite bindings or values. Names of
    /// `inner` that this state lacks become possibly bound.
    fn absorb(&mut self, inner: FlowState) {
        self.names.absorb(inner.names);
        self.lazy_targets.extend(inner.lazy_targets);
        self.unordered_hooks |= inner.unordered_hooks;
    }

    fn bind(&mut self, name: String, value: FlowValue, site: EffectSite) {
        let mut binding = CalleeBinding::new(value.kind(), site);
        binding.last_write = site.witness();
        if binding.kind.skips(UseKind::Function) {
            binding.producers = value.lookups().clone();
        }
        self.callees.bindings.insert(name.clone(), binding);
        self.write(name, value);
    }

    fn possible_write(&mut self, name: &str, kind: CalleeKind, site: EffectSite) {
        self.names.mark_possible(name);
        self.invalidate(name);
        self.callees.include(name, CalleeBinding::new(kind, site));
    }

    fn write(&mut self, name: String, value: FlowValue) {
        if value.is_unknown() {
            self.values.remove(&name);
        } else {
            self.values.insert(name.clone(), value);
        }
        self.names.bind(name);
    }

    fn invalidate(&mut self, name: &str) {
        self.values.remove(name);
    }

    fn veto(&mut self, name: &str) {
        self.lazy_targets.insert(name);
    }

    fn veto_all(&mut self) {
        self.lazy_targets.mark_incomplete();
    }

    fn veto_names(&mut self, names: NameSet) {
        self.lazy_targets.extend(names);
    }

    fn mark_unordered_hooks(&mut self) {
        self.unordered_hooks = true;
    }

    /// Start a fresh scan unit without inherited bindings or restrictions.
    /// See `begin_scan()`.
    fn clear(&mut self) {
        *self = FlowState::default();
    }
}

/// Eager bodies have no arena scope yet. Only a binding owner enters a
/// frame, so deferred code such as `on.exit()` uses its owner's identity.
#[derive(Default)]
pub(super) struct Frames {
    current: FrameId,
    next: usize,
}

impl Frames {
    fn enter(&mut self) -> FrameId {
        self.next += 1;
        std::mem::replace(&mut self.current, FrameId(self.next))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FrameId(usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanEnv {
    Frame(FrameId),
    Global,
}

/// What a name bound on every path holds, as far as the scan can tell.
#[derive(Clone, Debug)]
enum FlowValue {
    /// Bound to a value static evaluation found exactly.
    Static(StaticValue),
    /// A frame identified on every path reaching this binding.
    Environment(ScanEnv, Lookups),
    /// Bound without a single statically known value, not necessarily an
    /// unknown type. Keep evaluation lookups so an effect reading the binding
    /// records the same dependencies as evaluating its expression directly.
    Other(CalleeKind, Lookups),
    /// Every reaching path supplies the same function literal evaluated in
    /// this file's top-level frame. Its callee kind is `CalleeKind::Unknown`,
    /// the same as for a function value without an identity, so losing the
    /// identity at a join changes no callee decision.
    Function(TopLevelFunction),
}

/// A function literal evaluated in the file's top-level frame, which is
/// therefore its defining environment. Identified by the literal's range, so
/// two literals with the same text are different functions. The range is
/// valid only for the scan of the file that contains it.
///
/// A literal in any other frame has no such identity: `make(1)` and
/// `make(2)` for `make <- function(x) function() x` share a literal but not
/// a defining environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TopLevelFunction(TextRange);

impl FlowValue {
    /// No evaluation determines the binding's current value, so earlier
    /// evaluation lookups no longer apply.
    fn unknown() -> FlowValue {
        FlowValue::Other(CalleeKind::Unknown, Lookups::default())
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
    /// Visit this inert argument before the code it places.
    before_code: bool,
    pub(super) effect: Option<ResolvedArgumentEffect>,
    pub(super) placement: ActualPlacement,
}

impl Actual {
    pub(super) fn evaluation(&self, env: EvalEnv, timing: EvalTiming) -> Evaluation {
        Evaluation::evalq(env, timing, self.uncertain, self.placement)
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
}

/// What the records of a package at one attach site establish, from most
/// to least certain. Several records keep the least certain status,
/// whatever their order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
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
    /// Call-site restrictions still apply to the body's own statements.
    order: ScanOrder,
    write_timing: EvalTiming,
    enclosing_selection: EffectSelection,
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

#[derive(Default)]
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
        let frame = state
            .callees
            .frames()
            .find(|frame| frame.depth == self.depth);
        frame
            .and_then(|frame| frame.bindings.get(name))
            .and_then(|binding| binding.last_write)
            .is_none_or(|site| !self.range.contains_range(site))
    }
}

impl<R: ImportsResolver> LoopVisitor<Scan> for SemanticIndexBuilder<R> {
    type State = ScanPredecessor;
    type Mark = bool;
    fn visit_other(&mut self, expr: &AnyRExpression) {
        self.scan_expression_inner(expr);
    }
    fn cursor(&mut self) -> &mut Cursor<Self::State> {
        &mut self.scan.cursor
    }
    fn snapshot(&self) -> Self::State {
        ScanPredecessor {
            bindings: self.scan.bound_so_far.snapshot(),
            attaches: self.scan.attached_so_far.clone(),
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
            depth: self.scan.bound_so_far.callees.depth,
            calls: Vec::new(),
        });
        matches!(expr, AnyRExpression::RForStatement(_))
    }
    fn leave_loop(
        &mut self,
        ends_on_exhaustion: bool,
        header: Option<Self::State>,
        exit: Option<&mut Self::State>,
    ) {
        if let (Some(edge), Some(back)) = (self.scan.back_edges.pop(), &header) {
            self.flush_loop_disputes(edge, &back.bindings);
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
            exit.bindings.merge(header.bindings);
        }
    }
    fn repeated(&mut self, expr: &AnyRExpression) {
        self.without_lookup_point(|this| this.scan_expression(expr));
    }
}

#[cfg(test)]
mod tests {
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
    use super::TopLevelFunction;
    use super::UseKind;
    use crate::builder::body_names::tests::first_function;
    use crate::builder::super_targets;
    use crate::builder::SemanticIndexBuilder;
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
            state.write(name.to_string(), FlowValue::unknown());
        }
        state
    }

    #[test]
    fn test_alias_requires_a_lookup_point() {
        let mut state = FlowState::default();
        let value = FlowValue::Static(StaticValue::without_lookups(Value::Null));
        state.write("p".into(), value.clone());
        assert!(matches!(
            state.alias("p", ScanOrder::AtSite),
            FlowValue::Static(_)
        ));
        assert!(state.alias("p", ScanOrder::Unordered).is_unknown());

        // Even a stored value can't supply an undecodable or unbound read.
        state.write(r"\x70".into(), value.clone());
        state.values.insert("unbound".into(), value);
        assert!(state.alias(r"\x70", ScanOrder::AtSite).is_unknown());
        assert!(state.alias("unbound", ScanOrder::AtSite).is_unknown());
    }

    #[test]
    fn test_static_read_of_a_frame_keeps_its_lookups() {
        let mut state = FlowState::default();
        state.write(
            "e".into(),
            FlowValue::Environment(ScanEnv::Frame(FrameId(1)), Lookups::default()),
        );
        let Some(FlowValue::Environment(_, lookups)) = state.values.get("e") else {
            panic!("missing frame")
        };
        assert!(
            matches!(state.static_value("e", ScanOrder::AtSite), Some(Err(read)) if std::ptr::eq(read, lookups))
        );
    }

    #[test]
    fn test_body_seed_answers_possibly_bound_outside_its_names() {
        // Three entries are too many to copy for this short body.
        let outer = state_binding(&["x", "y", "w"]);
        let body = FlowState::from_seed(outer.body_seed(&first_function("function() x + u")));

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
        let body = FlowState::from_seed(outer.body_seed(&first_function("function() x + u")));

        assert!(body.is_bound("y"));
        assert!(!body.may_be_bound("z"));
    }

    #[test]
    fn test_bind_is_bound() {
        let mut state = FlowState::default();
        state.write("x".to_string(), FlowValue::unknown());
        assert!(state.is_bound("x"));
    }

    #[test]
    fn test_merge_one_branch_binding_drops() {
        // `if (c) x <- 1`: the else path is empty, the if path binds `x`, so
        // `x` isn't on every path and drops at the join.
        let mut else_path = FlowState::default();
        let mut if_path = FlowState::default();
        if_path.write("x".to_string(), FlowValue::unknown());
        else_path.merge(if_path);
        assert!(!else_path.is_bound("x"));
    }

    #[test]
    fn test_merge_both_branches_binding_persists() {
        // `if (c) x <- 1 else x <- 2`: both paths bind `x`, so it persists.
        let mut else_path = FlowState::default();
        else_path.write("x".to_string(), FlowValue::unknown());
        let mut if_path = FlowState::default();
        if_path.write("x".to_string(), FlowValue::unknown());
        else_path.merge(if_path);
        assert!(else_path.is_bound("x"));
    }

    #[test]
    fn test_merge_keeps_pre_branch_binding() {
        // `x <- 1; if (c) y <- 1`: `x` is bound before, `y` only in the branch.
        let mut pre = FlowState::default();
        pre.write("x".to_string(), FlowValue::unknown());
        let mut if_path = pre.clone();
        if_path.write("y".to_string(), FlowValue::unknown());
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
        pre_body.write("i".to_string(), FlowValue::unknown());
        let mut post_body = pre_body.clone();
        post_body.write("z".to_string(), FlowValue::unknown());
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
        match state.values.get(name) {
            Some(FlowValue::Function(TopLevelFunction(range))) => Some(*range),
            _ => None,
        }
    }

    /// Whether `name` is bound on every path, and its callee kind.
    fn callee(state: &FlowState, name: &str) -> Option<(bool, CalleeKind)> {
        let binding = state.callees.bindings.get(name)?;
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
            assert!(!state.values.contains_key(name));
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
            state.values.get("m"),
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
        assert!(state.is_vetoed("f"));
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

    #[test]
    fn test_restricted_seed_and_owner_changes() {
        let owner = state_binding(&["assign", "c", "x", "y", "z"]);
        let body = FlowState::from_seed(owner.body_seed(&first_function("function() x")));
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
