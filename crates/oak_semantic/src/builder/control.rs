//! Structured predecessors for the value scan and definition walk. Visitors keep
//! indexing after a jump; only a live cursor can contribute a predecessor.

use aether_syntax::AnyRExpression;
use aether_syntax::RForStatement;
use aether_syntax::RSyntaxKind;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::syntax_ext::RBinaryExpressionExt;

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

#[derive(Default)]
pub(super) struct Cursor<S> {
    pub(super) dead: bool,
    jumped: bool,
    pub(super) in_loop: bool,
    repeat_free: Option<TextRange>,
    header: Option<S>,
    exit: Option<S>,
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
    type State: Snapshot + Default;
    type Mark;
    fn cursor(&mut self) -> &mut Cursor<Self::State>;
    fn snapshot(&self) -> Self::State;
    fn resume(&mut self, state: Self::State, end: TextSize);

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
    fn leave_loop(
        &mut self,
        mark: Self::Mark,
        header: Option<Self::State>,
        exit: Option<&mut Self::State>,
    );

    fn visit_other(&mut self, expr: &AnyRExpression);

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

    fn visit_hole(&mut self, hole: &QuoteHole) {
        match hole {
            QuoteHole::Eager(expr) => self.visit(expr),
            QuoteHole::Possible(expr) => self.on_possible_path(expr, |this| this.visit(expr)),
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
                *self.cursor() = outer;
                result
            },
        }
    }

    // Join the unforced predecessor only if evaluation transferred control.
    // Otherwise preserve ordinary argument indexing.
    fn possible_argument<T>(
        &mut self,
        expr: &AnyRExpression,
        visit: impl FnOnce(&mut Self) -> T,
    ) -> T {
        if self.cursor().dead {
            return visit(self);
        }
        // Outside a loop, only an inner `repeat` can leave the argument
        // without a continuation. Avoid copying all reaching bindings for
        // ordinary arguments, including calls nested inside this argument.
        if !self.cursor().in_loop {
            let range = expr.syntax().text_trimmed_range();
            if self
                .cursor()
                .repeat_free
                .is_some_and(|outer| outer.contains_range(range))
            {
                return visit(self);
            }
            if !expr
                .syntax()
                .descendants()
                .any(|node| node.kind() == RSyntaxKind::R_REPEAT_STATEMENT)
            {
                self.cursor().repeat_free = Some(range);
                return visit(self);
            }
        }
        let entry = self.snapshot();
        let outer_jump = std::mem::take(&mut self.cursor().jumped);
        let result = visit(self);
        let transferred = self.cursor().jumped || self.cursor().dead;
        if transferred {
            self.join_arm(Some(entry), expr.syntax().text_trimmed_range().end());
        }
        self.cursor().jumped |= outer_jump;
        result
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
            RFunctionDefinition(_) => Evaluation::Isolated,
            // Operator operands and ordinary call arguments can be promises.
            // Visiting them for editor support does not prove they ran.
            RUnaryExpression(_) | RBinaryExpression(_) | RSubset(_) | RSubset2(_) => {
                Evaluation::PossibleArgument
            },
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
        self.leave_loop(mark, inner.header, inner.exit.as_mut());
        if let Some(exit) = inner.exit {
            self.resume(exit, expr.syntax().text_trimmed_range().end());
        } else {
            self.cursor().dead = true;
        }
    }
}
