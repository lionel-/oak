//! Structured predecessors for the value scan and definition walk. Visitors keep
//! indexing after a jump; only a live cursor can contribute a predecessor.

use aether_syntax::AnyRExpression;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RForStatement;
use aether_syntax::RSyntaxKind;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::call::piped_call;
use oak_core::syntax_ext::Pipe;
use oak_core::syntax_ext::RBinaryExpressionExt;
use stdext::ensure_stack;

use crate::effects::QuoteHole;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::ScopeKind;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ActualPlacement {
    Selected,
    // Keep editor reads at the indexed site, but caller bindings are optional.
    Disputed,
    // Even reads at the indexed site need not refer to caller bindings.
    Unidentified,
}

impl ActualPlacement {
    pub(super) fn nested_scope(self, timing: EvalTiming) -> ScopeKind {
        match self {
            Self::Selected | Self::Disputed => ScopeKind::Nse(EvalEnv::Nested, timing),
            Self::Unidentified => ScopeKind::UnidentifiedNested(timing),
        }
    }
}

/// Both passes must visit the argument on the same paths and in the same
/// frame.
#[derive(Clone, Copy)]
pub(super) struct Treatment {
    pub(super) placement: ActualPlacement,
    /// Another evaluation of the call captures the actual whole, so the
    /// visit happens on a possible path only.
    pub(super) also_captured: bool,
}

pub(super) enum Evaluation {
    Immediate,
    PossibleArgument,
    Isolated,
}

impl Evaluation {
    pub(super) fn evalq(
        env: EvalEnv,
        timing: EvalTiming,
        uncertain: bool,
        placement: ActualPlacement,
    ) -> Self {
        match (env, timing) {
            (EvalEnv::Current, EvalTiming::Eager)
                if uncertain || placement == ActualPlacement::Unidentified =>
            {
                Self::PossibleArgument
            },
            (EvalEnv::Current, EvalTiming::Eager) => Self::Immediate,
            _ => Self::Isolated,
        }
    }
}

pub(super) trait Snapshot: Sized {
    fn join(&mut self, other: Self);
    fn join_bindings(&mut self, other: Self) {
        self.join(other);
    }
}

fn include<S: Snapshot>(into: &mut Option<S>, state: S) {
    match into {
        Some(existing) => existing.join(state),
        None => *into = Some(state),
    }
}

/// Whether a call declared with `ReturnEarly()` can also fall through.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Transfer {
    Certain,
    /// Another callee may run instead, so the code after the call stays
    /// reachable.
    Possible,
}

/// Both passes use `Actual::return_boundary()`, adjusted by
/// `LoopVisitor::boundary_at_call()`, to determine which body a `return()`
/// in an argument can leave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReturnBoundary {
    /// An ordinary argument runs in the caller's evaluation, so a
    /// `return()` in it leaves the enclosing target. A quoted argument
    /// passes too, but only its holes run, and each catches its own
    /// `return()` (see `visit_hole()`).
    Passes,
    /// The argument is an evaluated body, which catches `return()`.
    Catches,
    /// Keep both destinations when the argument may run as either an
    /// evaluated body or an ordinary argument.
    Disputed,
}

/// `return()` leaves the nearest function or evaluated body. Neither the
/// binding frame nor the loop determines that target. For example,
/// `evalq(expr)` catches `return()` but binds in the caller's frame and
/// lets `break` reach the caller's loop.
#[derive(Default)]
enum ReturnTarget<S> {
    /// No function or evaluated body encloses the code, as at the top level
    /// of a script. Oak doesn't treat a script as a function, so a
    /// `return()` there changes nothing.
    #[default]
    Absent,
    /// The states that left through `return()` so far. The target joins
    /// them with the end of its body.
    Active(Option<S>),
}

impl<S: Snapshot> ReturnTarget<S> {
    fn include(&mut self, state: S) {
        if let Self::Active(returned) = self {
            include(returned, state);
        }
    }

    fn take_returned(&mut self) -> Option<S> {
        match self {
            Self::Active(returned) => returned.take(),
            Self::Absent => None,
        }
    }

    fn has_returned(&self) -> bool {
        matches!(self, Self::Active(Some(_)))
    }

    /// The same target, holding no state yet, for a loop body. Returns from
    /// the body are collected separately so the loop can add the writes of
    /// earlier iterations to them before passing them to the enclosing
    /// target.
    fn for_loop(&self) -> Self {
        match self {
            Self::Absent => Self::Absent,
            Self::Active(_) => Self::Active(None),
        }
    }
}

#[derive(Default)]
pub(super) struct Cursor<S> {
    pub(super) dead: bool,
    jumped: bool,
    pub(super) in_loop: bool,
    /// Nested arguments in this range need no entry snapshot outside a
    /// loop, provided the return target hasn't changed.
    no_transfer: Option<TextRange>,
    header: Option<S>,
    exit: Option<S>,
    target: ReturnTarget<S>,
}

impl<S: Snapshot> Cursor<S> {
    fn jump(&mut self, is_break: bool, snapshot: S) {
        include(
            if is_break {
                &mut self.exit
            } else {
                &mut self.header
            },
            snapshot,
        );
        self.jumped = true;
        self.dead = true;
    }
}

pub(super) enum Scan {}
pub(super) enum Walk {}

pub(super) trait LoopVisitor<Pass>: Sized {
    type State: Snapshot + Default + Clone;
    type Mark;
    /// Pass-specific data to set aside while a nested return target is
    /// active, such as the values returned to the enclosing helper.
    type TargetMark;
    fn cursor(&mut self) -> &mut Cursor<Self::State>;
    fn snapshot(&self) -> Self::State;
    fn resume(&mut self, state: Self::State, end: TextSize);
    fn open_return_target(&mut self) -> Self::TargetMark;
    fn close_return_target(&mut self, outer: Self::TargetMark);

    // The sibling arm starts at the same entry, not where the first arm stopped.
    // Only arms with a fallthrough path contribute to the join.
    fn join_arm(&mut self, first: Option<Self::State>, end: TextSize) {
        if let Some(first) = first {
            if self.cursor().dead {
                self.resume(first, end);
                self.cursor().dead = false;
            } else {
                let mut joined = self.snapshot();
                joined.join(first);
                self.resume(joined, end);
            }
        }
    }

    fn for_sequence_and_binding(&mut self, stmt: &RForStatement);
    fn repeated(&mut self, expr: &AnyRExpression);
    fn enter_loop(&mut self, expr: &AnyRExpression) -> Self::Mark;
    /// Writes from earlier iterations in `header` can reach both `exit`
    /// (normal loop completion or `break`) and `returned` (`return()`).
    fn leave_loop(
        &mut self,
        mark: Self::Mark,
        header: Option<Self::State>,
        exit: Option<&mut Self::State>,
        returned: Option<&mut Self::State>,
    );

    fn visit_other(&mut self, expr: &AnyRExpression);

    /// The scan and walk visit the call on the right with the pipe input
    /// among its arguments (see [`piped_call()`]). The default visits the
    /// pipe as written.
    fn visit_piped_call(&mut self, pipe: &AnyRExpression, _call: &RCall) {
        self.visit_other(pipe);
    }

    /// A disputed treatment or an unidentified environment can write the
    /// caller, but need not. Keep both predecessors without walking the expression twice.
    fn in_actual<T>(
        &mut self,
        placement: ActualPlacement,
        value: &AnyRExpression,
        visit: impl FnOnce(&mut Self) -> T,
    ) -> T {
        if placement == ActualPlacement::Selected || self.cursor().dead {
            return visit(self);
        }
        let entry = self.snapshot();
        let result = visit(self);
        if self.cursor().dead {
            // A different treatment might skip the actual altogether. An
            // unidentified environment alone cannot skip an eager divergence.
            if placement == ActualPlacement::Disputed {
                self.resume(entry, value.syntax().text_trimmed_range().end());
                self.cursor().dead = false;
            }
        } else {
            // Frame uncertainty is not a skipped execution. In particular a
            // qualified library() still modifies the global search path.
            let mut exit = self.snapshot();
            exit.join_bindings(entry);
            self.resume(exit, value.syntax().text_trimmed_range().end());
        }
        result
    }

    /// Whole capture skips the argument entirely. Unlike uncertain frame
    /// placement, it preserves the entry attaches and cursor as well as the
    /// bindings on the skipped path.
    fn in_treatment<T>(
        &mut self,
        treatment: Treatment,
        value: &AnyRExpression,
        visit: impl FnOnce(&mut Self) -> T,
    ) -> T {
        if treatment.also_captured {
            return self.on_possible_path(value, |this| {
                this.in_actual(treatment.placement, value, visit)
            });
        }
        self.in_actual(treatment.placement, value, visit)
    }

    /// `bquote()` evaluates each hole with `eval()`, which catches
    /// `return()`. So a return ends only its own hole: in
    /// `function() { bquote(.(return(1))); 2 }`, R returns 2, and a later
    /// hole still runs. The holes of `substitute()` are bare symbols, which
    /// can't return.
    fn visit_hole(&mut self, hole: &QuoteHole) {
        let (QuoteHole::Eager(expr) | QuoteHole::Possible(expr)) = hole;
        let end = expr.syntax().text_trimmed_range().end();
        let visit = |this: &mut Self| this.in_return_target(end, |this| this.visit(expr));
        match hole {
            QuoteHole::Eager(_) => visit(self),
            QuoteHole::Possible(_) => self.on_possible_path(expr, visit),
        }
    }

    fn on_possible_path<T>(
        &mut self,
        value: &AnyRExpression,
        visit: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let skipped = (!self.cursor().dead).then(|| self.snapshot());
        let result = visit(self);
        self.join_arm(skipped, value.syntax().text_trimmed_range().end());
        result
    }

    fn in_region<T>(
        &mut self,
        evaluation: Evaluation,
        expr: &AnyRExpression,
        visit: impl FnOnce(&mut Self) -> T,
    ) -> T {
        match evaluation {
            Evaluation::Immediate => visit(self),
            Evaluation::PossibleArgument => self.possible_argument(expr, visit),
            Evaluation::Isolated => {
                let outer = std::mem::take(self.cursor());
                self.cursor().dead = outer.dead;
                let result = visit(self);
                let inner = std::mem::replace(self.cursor(), outer);
                // An isolated region is a function body, a block or a hook,
                // each of which joins its returns before the region ends.
                stdext::soft_assert!(!inner.target.has_returned());
                result
            },
        }
    }

    // Join the unforced predecessor only if evaluation transferred control.
    // Otherwise preserve ordinary argument indexing.
    //
    // In `g({ if (k) return(1); p <- 2 })`, the cursor is live after the
    // `if`. Only the saved return shows that one path left the argument.
    fn possible_argument<T>(
        &mut self,
        expr: &AnyRExpression,
        visit: impl FnOnce(&mut Self) -> T,
    ) -> T {
        if self.cursor().dead {
            return visit(self);
        }
        if !self.cursor().in_loop && self.continues_through(expr) {
            return visit(self);
        }
        let range = expr.syntax().text_trimmed_range();
        let entry = self.snapshot();
        let outer_jump = std::mem::take(&mut self.cursor().jumped);
        let outer_returned = self.cursor().target.take_returned();
        let result = visit(self);
        let transferred =
            self.cursor().jumped || self.cursor().dead || self.cursor().target.has_returned();
        if transferred {
            self.record_transfer(range);
            self.join_arm(Some(entry), range.end());
        }
        self.cursor().jumped |= outer_jump;
        if let Some(outer_returned) = outer_returned {
            self.cursor().target.include(outer_returned);
        }
        result
    }

    /// Whether `possible_argument()` can rule out a transfer outside a
    /// loop and skip the entry snapshot.
    fn continues_through(&mut self, expr: &AnyRExpression) -> bool {
        self.has_no_transfer_syntax(expr)
    }

    /// Record a transfer at `range` so the walk knows which arguments
    /// need an entry snapshot outside loops.
    fn record_transfer(&mut self, _range: TextRange) {}

    /// Whether `expr` has no syntax that could leave it without a
    /// continuation. An inner `repeat` might not terminate. Inside a return
    /// target, any call might return, because syntax alone can't tell which
    /// calls have a `ReturnEarly()` declaration.
    ///
    /// Cache a negative check so nested arguments need neither another
    /// search nor a copy of all reaching bindings. `visit_return_target()`
    /// clears the cache because calls ignored outside a target can transfer
    /// control inside it.
    ///
    /// Inside a return target, stop at a native pipe with a call on its
    /// right. Otherwise the search for a call can descend to the first
    /// stage of a chain from every later stage.
    fn has_no_transfer_syntax(&mut self, expr: &AnyRExpression) -> bool {
        let range = expr.syntax().text_trimmed_range();
        if self
            .cursor()
            .no_transfer
            .is_some_and(|outer| outer.contains_range(range))
        {
            return true;
        }
        let calls_transfer = self.has_return_target();
        let transfers = expr.syntax().descendants().any(|node| {
            node.kind() == RSyntaxKind::R_REPEAT_STATEMENT ||
                (calls_transfer &&
                    (node.kind() == RSyntaxKind::R_CALL ||
                        RBinaryExpression::cast(node).is_some_and(|bin| {
                            bin.pipe() == Some(Pipe::Native) &&
                                matches!(bin.right(), Ok(AnyRExpression::RCall(_)))
                        })))
        });
        if transfers {
            return false;
        }
        self.cursor().no_transfer = Some(range);
        true
    }

    fn has_return_target(&mut self) -> bool {
        matches!(self.cursor().target, ReturnTarget::Active(_))
    }

    /// A disputed argument catches its returns and also forwards a copy to
    /// the enclosing target. Without a target, as at script level, both
    /// passes must only catch them. Otherwise the scan could count a
    /// deferred copy as a transfer out of an argument and keep the path
    /// where it wasn't forced. The walk would discard the copy and lose
    /// that path.
    ///
    /// Check at the call, before entering the argument's region. An isolated
    /// region such as a `local()` block hides the enclosing target.
    fn boundary_at_call(&mut self, boundary: ReturnBoundary) -> ReturnBoundary {
        match boundary {
            ReturnBoundary::Disputed if !self.has_return_target() => ReturnBoundary::Catches,
            boundary => boundary,
        }
    }

    /// Record the state after the call's arguments and other effects at
    /// the nearest return target, if any. For a possible transfer, keep
    /// the cursor live so later effects apply to the paths that continue.
    fn return_early(&mut self, transfer: Transfer) {
        if self.cursor().dead || !self.has_return_target() {
            return;
        }
        let state = self.snapshot();
        self.cursor().target.include(state);
        if transfer == Transfer::Certain {
            self.cursor().dead = true;
        }
    }

    /// Join early returns with fallthrough at the end of a function or
    /// evaluated body. If no path falls through, resume at `end` with
    /// just the returned states, if any.
    fn in_return_target<T>(&mut self, end: TextSize, visit: impl FnOnce(&mut Self) -> T) -> T {
        self.visit_return_target(end, false, visit).0
    }

    /// Like [`Self::in_return_target()`], but report whether a return
    /// reached this target. A return caught by a nested target doesn't
    /// replace the result of a helper running an exit hook.
    fn in_observed_return_target<T>(
        &mut self,
        end: TextSize,
        visit: impl FnOnce(&mut Self) -> T,
    ) -> (T, bool) {
        let (result, _, returned) = self.visit_return_target(end, false, visit);
        (result, returned)
    }

    /// An ordinary argument uses the enclosing return target. An evaluated
    /// body joins its returns at `end`, as in [`Self::in_return_target()`].
    ///
    /// If both are possible, also give the caller a copy of the returned
    /// states before the join. The caller must keep only the scopes that
    /// survive the body before calling [`Self::forward_return()`].
    fn in_return_boundary<T>(
        &mut self,
        boundary: ReturnBoundary,
        end: TextSize,
        visit: impl FnOnce(&mut Self) -> T,
    ) -> (T, Option<Self::State>) {
        let forward = match boundary {
            ReturnBoundary::Passes => return (visit(self), None),
            ReturnBoundary::Catches => false,
            ReturnBoundary::Disputed => true,
        };
        let (result, forwarded, _) = self.visit_return_target(end, forward, visit);
        (result, forwarded)
    }

    /// Report whether any return reached this target even when `forward`
    /// is false. Only callers that forward returns need a copy of the state.
    fn visit_return_target<T>(
        &mut self,
        end: TextSize,
        forward: bool,
        visit: impl FnOnce(&mut Self) -> T,
    ) -> (T, Option<Self::State>, bool) {
        let outer = std::mem::replace(&mut self.cursor().target, ReturnTarget::Active(None));
        let outer_shortcut = self.cursor().no_transfer.take();
        let outer_mark = self.open_return_target();
        let result = visit(self);
        self.close_return_target(outer_mark);
        let mut inner = std::mem::replace(&mut self.cursor().target, outer);
        self.cursor().no_transfer = outer_shortcut;
        let returned = inner.take_returned();
        let reached = returned.is_some();
        let forwarded = returned.as_ref().filter(|_| forward).cloned();
        self.join_returned(returned, end);
        (result, forwarded, reached)
    }

    /// Join the states that returned with the end of the body, as
    /// [`Self::join_arm()`] does by default.
    fn join_returned(&mut self, returned: Option<Self::State>, end: TextSize) {
        self.join_arm(returned, end);
    }

    /// Send the copy from [`Self::in_return_boundary()`] to the enclosing
    /// target for the case where the callee forces an ordinary argument.
    fn forward_return(&mut self, returned: Self::State) {
        self.cursor().target.include(returned);
    }

    /// If the caller can't forward a disputed return until the argument
    /// ends, signal the transfer now. Otherwise [`Self::possible_argument()`]
    /// would discard the path where the argument was never forced.
    fn defer_forward(&mut self) {
        self.cursor().jumped = true;
    }

    fn visit(&mut self, expr: &AnyRExpression) {
        use AnyRExpression::*;
        let evaluation = match expr {
            RBreakExpression(_) | RNextExpression(_) => {
                let is_break = matches!(expr, RBreakExpression(_));
                if self.cursor().in_loop && !self.cursor().dead {
                    // Rebinding control names is outside the structural model.
                    let state = self.snapshot();
                    self.cursor().jump(is_break, state);
                }
                return;
            },
            RForStatement(stmt) => {
                self.for_sequence_and_binding(stmt);
                return self.visit_loop(expr, None, stmt.body().ok(), true);
            },
            RWhileStatement(stmt) => {
                return self.visit_loop(expr, stmt.condition().ok(), stmt.body().ok(), true)
            },
            RRepeatStatement(stmt) => return self.visit_loop(expr, None, stmt.body().ok(), false),
            RBinaryExpression(bin)
                if bin
                    .operator()
                    .is_ok_and(|op| matches!(op.kind(), RSyntaxKind::AND2 | RSyntaxKind::OR2)) =>
            {
                if let Ok(lhs) = bin.left() {
                    self.visit(&lhs);
                }
                if let Ok(rhs) = bin.right() {
                    self.on_possible_path(&rhs, |this| this.visit(&rhs));
                }
                return;
            },
            RBinaryExpression(bin) if bin.is_assignment() => Evaluation::Immediate,
            RBinaryExpression(bin) => match piped_call(bin) {
                // See `with_evaluated_call()`.
                Some(call) => return ensure_stack(|| self.visit_piped_call(expr, &call)),
                None => Evaluation::PossibleArgument,
            },
            RFunctionDefinition(_) => Evaluation::Isolated,
            // Operator operands and ordinary call arguments can be promises.
            // Visiting them for editor support does not prove they ran.
            RUnaryExpression(_) | RSubset(_) | RSubset2(_) => Evaluation::PossibleArgument,
            _ => Evaluation::Immediate,
        };
        self.in_region(evaluation, expr, |this| this.visit_other(expr));
    }

    fn visit_loop(
        &mut self,
        expr: &AnyRExpression,
        condition: Option<AnyRExpression>,
        body: Option<AnyRExpression>,
        may_skip: bool,
    ) {
        let outer = std::mem::take(self.cursor());
        self.cursor().dead = outer.dead;
        self.cursor().in_loop = true;
        self.cursor().target = outer.target.for_loop();
        let mark = self.enter_loop(expr);
        if let Some(condition) = condition {
            self.repeated(&condition);
        }
        if may_skip && !self.cursor().dead {
            let state = self.snapshot();
            include(&mut self.cursor().exit, state);
        }
        if let Some(body) = body {
            self.repeated(&body);
        }
        if !self.cursor().dead {
            let state = self.snapshot();
            include(&mut self.cursor().header, state);
        }
        let mut inner = std::mem::replace(self.cursor(), outer);
        // Unlike `break`, `return()` skips the code after the loop.
        let mut returned = inner.target.take_returned();
        self.leave_loop(mark, inner.header, inner.exit.as_mut(), returned.as_mut());
        if let Some(returned) = returned {
            self.cursor().target.include(returned);
        }
        if let Some(exit) = inner.exit {
            self.resume(exit, expr.syntax().text_trimmed_range().end());
        } else {
            self.cursor().dead = true;
        }
    }
}
