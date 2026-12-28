//! File-wide vetoes must be available before the first value lookup, including
//! writes inside closures defined later. This syntax pass collects names, not
//! index rows. It shares loop destinations with the scan and walk but has no
//! value state or resolved handlers: an unknown operand can run or be skipped.

use aether_syntax::AnyRExpression;
use aether_syntax::RForStatement;
use aether_syntax::RRoot;
use aether_syntax::RSyntaxNode;
use biome_rowan::AstNode;
use biome_rowan::AstNodeList;
use biome_rowan::SyntaxNodeCast;
use biome_rowan::TextSize;
use biome_rowan::WalkEvent;
use oak_core::syntax_ext::AnyRStatementExt;
use oak_core::syntax_ext::RBinaryExpressionExt;

use super::control::Cursor;
use super::control::LoopVisitor;
use super::control::Snapshot;
use super::head::is_super_assignment;
use super::written_names::insert_call_super_targets;
use super::written_names::insert_target_root;
use crate::name_set::NameSet;
use crate::resolver::ImportsResolver;

/// No callee is resolved yet, so a bare callee counts the declarations of
/// every package in `resolver.declarations()` that declares its name.
pub(super) fn collect(root: &RRoot, resolver: &dyn ImportsResolver) -> NameSet {
    let mut collector = Collector {
        cursor: Cursor::default(),
        targets: NameSet::default(),
        resolver,
    };
    for stmt in root.statements().iter() {
        if let Some(expr) = stmt.expression() {
            collector.visit(&expr);
        }
    }
    collector.targets
}

struct Collector<'a> {
    cursor: Cursor<()>,
    targets: NameSet,
    resolver: &'a dyn ImportsResolver,
}

impl Snapshot for () {
    fn join(&mut self, (): ()) {}
}

impl LoopVisitor<()> for Collector<'_> {
    type State = ();
    type Mark = ();
    type TargetMark = ();

    fn cursor(&mut self) -> &mut Cursor<()> {
        &mut self.cursor
    }
    fn snapshot(&self) {}
    fn resume(&mut self, (): (), _: TextSize) {}
    fn open_return_target(&mut self) {}
    fn close_return_target(&mut self, (): ()) {}
    fn enter_loop(&mut self, _: &AnyRExpression) {}
    fn leave_loop(&mut self, (): (), _: Option<()>, _: Option<&mut ()>, _: Option<&mut ()>) {}
    fn repeated(&mut self, expr: &AnyRExpression) {
        self.visit(expr);
    }
    fn for_sequence_and_binding(&mut self, stmt: &RForStatement) {
        if let Ok(sequence) = stmt.sequence() {
            self.visit(&sequence);
        }
    }

    fn visit_other(&mut self, expr: &AnyRExpression) {
        use AnyRExpression::*;
        if self.cursor.dead {
            return;
        }
        match expr {
            RBracedStatements(braced) => {
                for stmt in braced.statements().iter() {
                    if let Some(expr) = stmt.expression() {
                        self.visit(&expr);
                    }
                }
            },
            RParenthesizedExpression(paren) => {
                if let Ok(body) = paren.body() {
                    self.visit(&body);
                }
            },
            RIfStatement(stmt) => {
                if let Ok(condition) = stmt.condition() {
                    self.visit(&condition);
                }
                if self.cursor.dead {
                    return;
                }
                if let Ok(consequence) = stmt.consequence() {
                    self.visit(&consequence);
                }
                let falls_through = !std::mem::take(&mut self.cursor.dead);
                if let Some(alternative) = stmt
                    .else_clause()
                    .and_then(|clause| clause.alternative().ok())
                {
                    self.visit(&alternative);
                }
                self.join_arm(
                    falls_through.then_some(()),
                    expr.syntax().text_trimmed_range().end(),
                );
            },
            RBinaryExpression(bin) if bin.is_assignment() => {
                let (value, target) = if bin.is_right_assignment() {
                    (bin.left(), bin.right())
                } else {
                    (bin.right(), bin.left())
                };
                if let Ok(value) = value {
                    self.visit(&value);
                }
                if let Ok(target) = &target {
                    self.visit(target);
                }
                if !self.cursor.dead && is_super_assignment(bin) {
                    insert_target_root(&mut self.targets, target.ok().as_ref());
                }
            },
            RCall(call) => {
                self.possible_children(expr.syntax());
                insert_call_super_targets(&mut self.targets, call, self.resolver);
            },
            _ => self.possible_children(expr.syntax()),
        }
    }
}

impl Collector<'_> {
    // Without a handler, visiting one argument (or a formal's default) must
    // not make later arguments or the call's continuation unreachable.
    fn possible_children(&mut self, node: &RSyntaxNode) {
        let mut preorder = node.preorder();
        preorder.next();
        while let Some(event) = preorder.next() {
            let WalkEvent::Enter(node) = event else {
                continue;
            };
            if let Some(expr) = node.cast::<AnyRExpression>() {
                self.visit(&expr);
                if self.cursor.dead {
                    self.join_arm(Some(()), expr.syntax().text_trimmed_range().end());
                }
                preorder.skip_subtree();
            }
        }
    }
}
