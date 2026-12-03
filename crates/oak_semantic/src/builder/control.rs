//! Structured predecessors for the value scan and definition walk. Visitors keep
//! indexing after a jump; only a live cursor can contribute a predecessor.

use aether_syntax::AnyRExpression;
use aether_syntax::RForStatement;

use super::is_assignment;

pub(super) enum Evaluation {
    Immediate,
    PossibleArgument,
    Isolated,
}

pub(super) trait Snapshot {
    fn join(&mut self, other: Self);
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
    in_loop: bool,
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

pub(super) trait LoopVisitor<Pass> {
    type State: Snapshot + Default;
    type Mark;
    fn cursor(&mut self) -> &mut Cursor<Self::State>;
    fn snapshot(&self) -> Self::State;
    fn restore(&mut self, state: Self::State);
    fn merge(&mut self, state: Self::State);

    // The sibling arm starts at the same entry, not where the first arm stopped.
    // Only arms with a fallthrough path contribute to the join.
    fn join_arm(&mut self, first: Option<Self::State>) {
        if let Some(first) = first {
            if self.cursor().dead {
                self.restore(first);
                self.cursor().dead = false;
            } else {
                self.merge(first);
            }
        }
    }

    fn for_sequence_and_binding(&mut self, stmt: &RForStatement);
    fn repeated(&mut self, expr: &AnyRExpression, conditional: bool);
    fn enter_loop(&mut self) -> Self::Mark;
    fn leave_loop(
        &mut self,
        mark: Self::Mark,
        header: Option<Self::State>,
        exit: Option<&mut Self::State>,
    );

    fn visit_other(&mut self, expr: &AnyRExpression);
    fn record_jump_attaches(&mut self) {}

    fn in_region<T>(&mut self, evaluation: Evaluation, visit: impl FnOnce(&mut Self) -> T) -> T {
        match evaluation {
            Evaluation::Immediate => visit(self),
            Evaluation::PossibleArgument => self.possible_argument(visit).0,
            Evaluation::Isolated => {
                let outer = std::mem::take(self.cursor());
                self.cursor().dead = outer.dead;
                let result = visit(self);
                *self.cursor() = outer;
                result
            },
        }
    }

    // Return whether the forced path transferred control. Only then does
    // structural flow need the otherwise unindexed skip predecessor.
    fn possible_argument<T>(&mut self, visit: impl FnOnce(&mut Self) -> T) -> (T, bool) {
        if !self.cursor().in_loop || self.cursor().dead {
            return (visit(self), false);
        }
        let entry = self.snapshot();
        let outer_jump = std::mem::take(&mut self.cursor().jumped);
        let result = visit(self);
        let transferred = self.cursor().jumped || self.cursor().dead;
        if transferred {
            self.join_arm(Some(entry));
        }
        self.cursor().jumped |= outer_jump;
        (result, transferred)
    }

    fn visit(&mut self, expr: &AnyRExpression) {
        use AnyRExpression::*;
        let evaluation = match expr {
            RBreakExpression(_) | RNextExpression(_) => {
                let is_break = matches!(expr, RBreakExpression(_));
                if self.cursor().in_loop && !self.cursor().dead {
                    // Rebinding control names is outside the structural model.
                    self.record_jump_attaches();
                    let state = self.snapshot();
                    self.cursor().jump(is_break, state);
                }
                return;
            },
            RForStatement(stmt) => {
                self.for_sequence_and_binding(stmt);
                return self.visit_loop(None, stmt.body().ok(), true);
            },
            RWhileStatement(stmt) => {
                return self.visit_loop(stmt.condition().ok(), stmt.body().ok(), true)
            },
            RRepeatStatement(stmt) => return self.visit_loop(None, stmt.body().ok(), false),
            RBinaryExpression(bin) if is_assignment(bin) => Evaluation::Immediate,
            RFunctionDefinition(_) => Evaluation::Isolated,
            // Operator operands and ordinary call arguments can be promises.
            // Visiting them for editor support does not prove they ran.
            RUnaryExpression(_) | RBinaryExpression(_) | RSubset(_) | RSubset2(_) => {
                Evaluation::PossibleArgument
            },
            _ => Evaluation::Immediate,
        };
        self.in_region(evaluation, |this| this.visit_other(expr));
    }

    fn visit_loop(
        &mut self,
        condition: Option<AnyRExpression>,
        body: Option<AnyRExpression>,
        may_skip: bool,
    ) {
        let outer = std::mem::take(self.cursor());
        self.cursor().dead = outer.dead;
        self.cursor().in_loop = true;
        let mark = self.enter_loop();
        if let Some(condition) = condition {
            self.repeated(&condition, false);
        }
        if may_skip && !self.cursor().dead {
            let state = self.snapshot();
            include(&mut self.cursor().exit, state);
        }
        if let Some(body) = body {
            self.repeated(&body, may_skip);
        }
        if !self.cursor().dead {
            let state = self.snapshot();
            include(&mut self.cursor().header, state);
        }
        let mut inner = std::mem::replace(self.cursor(), outer);
        self.leave_loop(mark, inner.header, inner.exit.as_mut());
        if let Some(exit) = inner.exit {
            self.restore(exit);
        } else {
            self.cursor().dead = true;
        }
    }
}
