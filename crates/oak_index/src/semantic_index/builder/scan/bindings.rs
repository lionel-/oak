//! Assignments and other writes, and what a block leaves to its caller when it
//! ends.

use aether_syntax::AnyRExpression;
use aether_syntax::RBinaryExpression;
use biome_rowan::AstNode;
use biome_rowan::AstNodeList;
use biome_rowan::TextRange;
use oak_core::syntax_ext::strip_parentheses;
use oak_core::syntax_ext::AnyRStatementExt;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RIdentifierExt;
use rustc_hash::FxHashMap;

use super::calls::ResultUse;
#[cfg(feature = "testing")]
use super::calls::ScanBindings;
use super::flow::names_unknown_binding;
use super::flow::within_value_budget;
use super::flow::FlowState;
use super::flow::FlowValue;
use super::flow::FrameBindings;
use super::flow::KnownFunction;
use super::flow::ScanPredecessor;
use super::flow::TrackedFrame;
use super::ScanOrder;
use super::Visit;
use crate::effects::AssignBinding;
use crate::effects::AssignTarget;
use crate::effects::EffectSite;
use crate::effects::Lookups;
#[cfg(feature = "testing")]
use crate::effects::ScopeContext;
use crate::effects::StaticValue;
use crate::name_set::NameSet;
use crate::resolver::ImportsResolver;
use crate::semantic_index::builder::attaches::PossibleAttaches;
use crate::semantic_index::builder::effects_resolve::AssignOutcome;
use crate::semantic_index::builder::effects_resolve::EffectSelection;
use crate::semantic_index::builder::head::assignment_name;
use crate::semantic_index::builder::head::assignment_root;
use crate::semantic_index::builder::head::is_super_assignment;
use crate::semantic_index::builder::head::variable_name;
use crate::semantic_index::builder::records::replacement_root;
use crate::semantic_index::builder::written_names::frame_writes;
use crate::semantic_index::builder::SemanticIndexBuilder;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::ScopeId;
use crate::semantic_index::UseKind;
use crate::value_eval::literal_value;
use crate::value_eval::within_budget;

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Scan the value side before recording the target's binding, as
    /// `walk_assignment()` does, so its effects precede the binding.
    /// Return the assigned value so
    /// `a <- b <- "x.R"` and `a <- (b <- "x.R")` establish both values in
    /// statement position.
    /// Only plain assignments to names can establish values.
    pub(super) fn scan_assignment(&mut self, bin: &RBinaryExpression) -> FlowValue {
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
            // `replacement_root()` needs the target's argument effects to
            // tell whether walking the target will visit the root.
            None => {
                let attached = self.attaches_at_use();
                self.visiting(Visit::operand, |this| {
                    if this
                        .scan_evaluated_call(&target, ResultUse::Replaced)
                        .is_none()
                    {
                        this.scan_expression(&target);
                    }
                });
                self.scan_replacement(bin, &target, attached);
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
                let result = self.scan_evaluated_call(value, target);
                if result.is_none() {
                    self.scan_expression(value);
                }
                result
            },
        }
    }

    pub(super) fn scan_result(&mut self, value: AnyRExpression, target: ResultUse) -> FlowValue {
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
    pub(super) fn can_store_result(&self, target: ResultUse) -> bool {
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
    pub(super) fn assignment_value(&mut self, value: &AnyRExpression) -> FlowValue {
        match value {
            AnyRExpression::RIdentifier(_) => {
                let Some(name) = variable_name(value) else {
                    return FlowValue::unknown();
                };
                let bound = self.scan.bound_so_far.alias(&name, self.scan.visit.order);
                #[cfg(feature = "testing")]
                if let FlowValue::Static(data) = &bound {
                    ScanBindings::new(self)
                        .record_static_read(value.syntax().text_trimmed_range(), data.value());
                }
                within_value_budget(bound)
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

    /// Keep the scan's binding tables consistent with the definitions recorded
    /// by `walk_replacement()`, using [`replacement_root()`] in both passes.
    /// The value is unknown because R rebinds the root to the replacement
    /// function's result.
    ///
    /// A `<<-` replacement records no definition, and neither does a target
    /// for which [`replacement_root()`] returns `None`. For these, invalidate
    /// any root the scan can still name.
    ///
    /// `attached` holds the possible attach sites before the target. A
    /// captured root needs those candidates because the target's argument
    /// scan skips it and later arguments can attach packages.
    fn scan_replacement(
        &mut self,
        bin: &RBinaryExpression,
        target: &AnyRExpression,
        attached: Option<PossibleAttaches>,
    ) {
        let root = if is_super_assignment(bin) {
            None
        } else {
            replacement_root(target, &self.records.call_records)
        };
        let Some(root) = root else {
            self.invalidate_target(Some(target));
            return;
        };
        let range = root.identifier.syntax().text_trimmed_range();
        if let Some(attached) = attached.filter(|_| root.is_captured) {
            self.records
                .attach_candidates
                .insert(range.start(), attached);
        }
        self.record_binding(root.identifier.name_text(), range, |_| FlowValue::unknown());
    }

    /// End the value of the binding an assignment target modifies. A target
    /// whose root the scan can't find or decode, such as `p + 1` with a
    /// user-defined `` `+<-` ``, may write any name.
    pub(super) fn invalidate_target(&mut self, target: Option<&AnyRExpression>) {
        match target.and_then(assignment_root) {
            Some(root) => self.invalidate_value(&root),
            None => self.unknown_write(),
        }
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
    pub(super) fn invalidate_exit_hook_writes(
        &mut self,
        watermark: usize,
        forwarded: Option<&mut FlowState>,
    ) {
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
    pub(super) fn scan_operator_assign(&mut self, bin: &RBinaryExpression) {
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
    pub(super) fn record_assignments(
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
    pub(super) fn note_assign_target(&mut self, name: Option<&str>, target: AssignTarget) {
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

    /// `None` makes the global write report incomplete without discarding
    /// any known targets.
    pub(super) fn note_global_write(&mut self, name: Option<&str>) {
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
    ///
    /// [`WriteKinds::UNPLACED`]: crate::resolver::WriteKinds::UNPLACED
    pub(super) fn note_unplaced_write(&mut self, name: Option<&str>) {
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
    pub(super) fn note_unplaced_writes(&mut self, names: &NameSet) {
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
    pub(super) fn record_binding(
        &mut self,
        name: String,
        range: TextRange,
        evaluate: impl FnOnce(&mut Self) -> FlowValue,
    ) -> FlowValue {
        self.record_binding_in(TrackedFrame::Current, name, range, evaluate)
    }

    pub(super) fn record_binding_in(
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

    pub(super) fn record_sites(
        &mut self,
        name: String,
        site: EffectSite,
        competitor: Option<EffectSite>,
    ) {
        self.record_sites_in(TrackedFrame::Current, name, site, competitor);
    }

    /// The site must belong to the same scope as the definition. For a
    /// global `source()` in a script block, [`Self::apply_source()`]
    /// records the import in file scope, not in the block.
    ///
    /// In a function body, a tracked global import binds neither a local
    /// nor a name at file load time. Record it in `body_globals` instead of
    /// `bound_anywhere` so the walk can build the body's `GlobalView`. A
    /// function defined in the body can run after the import, so its scan
    /// still finds the import as a lazy shadow there.
    pub(super) fn record_sites_in(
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
    pub(super) fn mark_untracked(&mut self, name: &str) {
        if self.scan.cursor.dead {
            return;
        }
        self.scan.escaping_effects += 1;
        self.scan.bound_so_far.mark_untracked(name);
    }

    /// A write of an unknown value that may bind `name` in `frame`.
    pub(super) fn possible_write_in(&mut self, frame: TrackedFrame, name: &str) {
        if self.scan.cursor.dead {
            return;
        }
        self.summarize_write_in(frame, name);
        self.possible_write_unsummarized(frame, name);
    }

    /// Like [`Self::possible_write_in()`], but omit the write from the frame's
    /// summary when the file already reports it under another kind.
    pub(super) fn possible_write_unsummarized(&mut self, frame: TrackedFrame, name: &str) {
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
    pub(super) fn invalidate_writes(&mut self, names: &NameSet) {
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
    pub(super) fn unknown_write(&mut self) {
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
    pub(super) fn veto_argument_writes(&mut self, value: &AnyRExpression) {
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
    pub(super) fn record_unplaced_lazy_bindings(&mut self, value: &AnyRExpression) {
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
    pub(super) fn note_write_in(&mut self, frame: TrackedFrame, name: &str) {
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
    pub(super) fn leave_region(&mut self, outer: FlowState, forwarded: Option<&mut FlowState>) {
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
    pub(super) fn leave_shared_block(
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
    pub(super) fn leave_block(&mut self) {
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

    fn is_vetoed(&self, name: &str) -> bool {
        self.is_vetoed_in(TrackedFrame::Current, name)
    }

    pub(super) fn is_vetoed_in(&self, frame: TrackedFrame, name: &str) -> bool {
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
    pub(in crate::semantic_index::builder) fn has_ordinary_rebinding(&self, sym: &str) -> bool {
        let state = &self.scan.bound_so_far;
        self.scan.visit.order != ScanOrder::AtSite ||
            state.is_vetoed_on_path(sym) ||
            state.has_unordered_hooks() ||
            self.scan.super_targets.has_named_target(sym)
    }
}

/// All definitions in a scope, collected by the scan pass before the
/// walk. Skips child-scope bodies (nested functions and `Nested` NSE bodies).
///
/// Keeps the earliest witnessed binding site. An unconfirmed import still
/// registers lazy watchers and prevents trusting a later invocation.
pub(in crate::semantic_index::builder) struct BindingSites {
    by_name: FxHashMap<String, BindingEvidence>,
}

struct BindingEvidence {
    site: EffectSite,
    competitor: Option<EffectSite>,
}

impl BindingSites {
    pub(in crate::semantic_index::builder) fn new() -> Self {
        Self {
            by_name: FxHashMap::default(),
        }
    }

    pub(in crate::semantic_index::builder) fn binds(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    pub(in crate::semantic_index::builder) fn site(
        &self,
        name: &str,
        kind: UseKind,
    ) -> Option<EffectSite> {
        let evidence = self.by_name.get(name)?;
        match kind {
            UseKind::Value => Some(evidence.site),
            UseKind::Function => evidence.competitor,
        }
    }

    pub(in crate::semantic_index::builder) fn names(&self) -> impl Iterator<Item = &String> {
        self.by_name.keys()
    }

    pub(super) fn sites(&self) -> impl Iterator<Item = (&String, EffectSite, Option<EffectSite>)> {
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
