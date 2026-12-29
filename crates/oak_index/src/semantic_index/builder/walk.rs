//! The walk pass: the recursive descent that writes the arenas (scopes,
//! symbols, definitions, uses, use-def maps), reusing the scan's decisions.
//! See the module docs on [`super`] for the scan/walk split.

use std::mem;

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRParameterName;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RForStatement;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RNamespaceExpression;
use aether_syntax::RParameter;
use aether_syntax::RParameters;
use aether_syntax::RStatementList;
use aether_syntax::RSyntaxNode;
use biome_rowan::AstNode;
use biome_rowan::AstNodeList;
use biome_rowan::AstPtr;
use biome_rowan::AstSeparatedList;
use biome_rowan::SyntaxNodeCast;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use biome_rowan::WalkEvent;
use definitions::CallerExit;
pub(super) use effects_apply::EmittedExports;
pub(super) use effects_apply::EmittedFile;
use oak_core::syntax_ext::AnyRSelectorExt;
use oak_core::syntax_ext::AnyRStatementExt;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RIdentifierExt;
use smallvec::SmallVec;

use super::control::Cursor;
use super::control::Evaluation;
use super::control::LoopVisitor;
use super::control::Scan;
use super::control::Snapshot;
use super::control::Walk;
use super::head::assignment_name;
use super::head::for_variable_name;
use super::head::function_head;
use super::head::is_super_assignment;
use super::head::namespace_access_kind;
use super::head::variable_name;
use super::records::replacement_root;
use super::records::ArgumentEffects;
use super::records::CallRecord;
use super::scan::frame_identity;
use super::CallHead;
use super::SemanticIndexBuilder;
use crate::effects::TargetAccess;
use crate::magrittr::looked_up_pipe;
use crate::resolver::ImportsResolver;
use crate::semantic_index::DefinitionKind;
use crate::semantic_index::NamespaceAccess;
use crate::semantic_index::ScopeId;
use crate::semantic_index::ScopeKind;
use crate::semantic_index::ScopedUseId;
use crate::semantic_index::SymbolFlags;
use crate::semantic_index::UseKind;
use crate::use_def_map::FlowSnapshot;
use crate::use_def_map::GlobalLoopEntry;
use crate::use_def_map::GlobalView;
use crate::use_def_map::LoopEntry;

mod arguments;
mod definitions;
mod effects_apply;
mod uses;

// Traversal

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    pub(super) fn walk_statement_list(&mut self, list: &RStatementList) {
        for statement in list.iter() {
            if let Some(expr) = statement.expression() {
                self.walk_expression(&expr);
            };
        }
    }

    fn walk_expression(&mut self, expr: &AnyRExpression) {
        LoopVisitor::<Walk>::visit(self, expr);
    }

    fn walk_expression_inner(&mut self, expr: &AnyRExpression) {
        match expr {
            AnyRExpression::RIdentifier(ident) => {
                let Some(name) = variable_name(expr) else {
                    return;
                };
                let range = ident.syntax().text_trimmed_range();
                self.add_use(&name, range, UseKind::Value);
            },

            AnyRExpression::RDots(dots) => {
                self.add_use("...", dots.syntax().text_trimmed_range(), UseKind::Value);
            },

            AnyRExpression::RDotDotI(ddi) => {
                let name = ddi.syntax().text_trimmed().to_string();
                self.add_use(&name, ddi.syntax().text_trimmed_range(), UseKind::Value);
            },

            AnyRExpression::RFunctionDefinition(func) => {
                self.walk_function(func);
            },

            AnyRExpression::RBracedStatements(braced) => {
                self.walk_statement_list(&braced.statements());
            },

            AnyRExpression::RBinaryExpression(bin) => {
                // `<-`, `=`, `->`, `<<-`, and `->>` are assignments when they appear as
                // `RBinaryExpression`. In call arguments, `=` is consumed by
                // the parser into `RArgumentNameClause` instead, so it never
                // reaches here.
                if bin.is_assignment() {
                    self.walk_assignment(bin);
                } else {
                    // R finds the operator before it evaluates either operand.
                    // A write in an operand can't supply this use.
                    if let Some(operator) = looked_up_pipe(bin) {
                        self.add_use(
                            operator.text_trimmed(),
                            operator.text_trimmed_range(),
                            UseKind::Function,
                        );
                    }

                    let range = bin.syntax().text_trimmed_range();
                    let reads_lhs = match self.records.call_records.get(&range) {
                        Some(record) if !record.assign.is_empty() => {
                            // Pure binding operators such as `x := expr` do not
                            // read their LHS. `%<>%` is compound and acts like
                            // `x <- x %>% f()`.
                            record
                                .assign
                                .iter()
                                .any(|(binding, _)| binding.target == TargetAccess::ReadWrite)
                        },
                        _ => true,
                    };

                    if reads_lhs {
                        if let Ok(lhs) = bin.left() {
                            self.walk_expression(&lhs);
                        }
                    }
                    if let Ok(rhs) = bin.right() {
                        self.walk_expression(&rhs);
                    }
                    // A `%...%` operator the scan recognized as an assign effect
                    // emits its binding here, after the operand uses.
                    self.walk_assign_operator(bin);
                }
            },

            // Calls and subsets need explicit handling because argument name
            // clauses contain `RIdentifier` nodes that should not be recorded
            // as uses.
            AnyRExpression::RCall(call) => self.walk_call(call),
            AnyRExpression::RSubset(subset) => {
                if let Ok(object) = subset.function() {
                    self.walk_expression(&object);
                }
                if let Ok(args) = subset.arguments() {
                    self.walk_arguments(&args.items());
                }
            },
            AnyRExpression::RSubset2(subset) => {
                if let Ok(object) = subset.function() {
                    self.walk_expression(&object);
                }
                if let Ok(args) = subset.arguments() {
                    self.walk_arguments(&args.items());
                }
            },

            AnyRExpression::RExtractExpression(extract) => {
                // For `x$name` or `x@slot`, collect the object and skip the member
                if let Ok(object) = extract.left() {
                    self.walk_expression(&object);
                }
            },

            AnyRExpression::RNamespaceExpression(expr) => {
                self.walk_namespace_access(expr);
            },

            AnyRExpression::RIfStatement(stmt) => {
                // Condition is always evaluated
                if let Ok(condition) = stmt.condition() {
                    self.walk_expression(&condition);
                }

                let alternative = stmt
                    .else_clause()
                    .and_then(|else_clause| else_clause.alternative().ok());
                self.walk_branch(
                    stmt.consequence().ok(),
                    alternative,
                    stmt.syntax().text_trimmed_range().end(),
                );
            },

            AnyRExpression::RBogusExpression(_) => {},

            // Generic fallback: walk over descendant nodes and collect their
            // `AnyRExpression` children, letting `walk_expression`
            // handle their contents. This covers `RUnaryExpression`,
            // `RParenthesizedExpression`, literals, and any future expression
            // types without needing explicit arms.
            //
            // NOTE: The walk records identifiers and assignments inside
            // formulas as uses and bindings. Walking through `~` and
            // `declare()` also lets it see directives such as `source()` in
            // `~declare(...)`. Quoting formulas would need to preserve that.
            _ => {
                self.walk_descendants(expr.syntax());
            },
        }
    }

    fn walk_call(&mut self, call: &RCall) {
        // Record the callee as a use (a no-op for `pkg::fn`) before
        // handling NSE.
        if let Ok(func) = call.function() {
            self.walk_call_head(&func, call.syntax().text_trimmed_range());
        }

        let mut record = self.take_call_record(call);
        let lookups = mem::take(&mut record.lookups);
        match mem::take(&mut record.arguments) {
            ArgumentEffects::Ordinary => self.walk_call_arguments(call, &lookups),
            ArgumentEffects::Scanned(actuals) => self.walk_nse_call(call, actuals, &lookups),
            ArgumentEffects::Walked => {
                stdext::debug_panic!(
                    "Repeated walk of call at {:?}",
                    call.syntax().text_trimmed_range()
                );
                return;
            },
        }

        self.apply_call_effects(call, record);
    }

    fn walk_call_head(&mut self, head: &AnyRExpression, call: TextRange) {
        match (function_head(head.clone()), head) {
            (CallHead::Bare { name, range, kind }, _) => {
                let id = self.add_use(&name, range, kind);
                self.records.link_call_head(call, &name, id);
                if kind == UseKind::Function {
                    self.publish_skipped_scope(range, id);
                }
            },
            // An escaped identifier still has a use even when the scan
            // cannot resolve its spelling to a declaration.
            (CallHead::Undecodable, AnyRExpression::RIdentifier(ident)) => {
                self.add_use(
                    &ident.name_text(),
                    ident.syntax().text_trimmed_range(),
                    UseKind::Function,
                );
            },
            _ => self.walk_expression(head),
        }
    }

    fn walk_branch(
        &mut self,
        consequence: Option<AnyRExpression>,
        alternative: Option<AnyRExpression>,
        end: TextSize,
    ) {
        let was_dead = self.walk.cursor.dead;
        let pre = self.flow_snapshot();

        if let Some(consequence) = consequence {
            self.walk_expression(&consequence);
        }

        let first_dead = std::mem::replace(&mut self.walk.cursor.dead, was_dead);
        let post = self.flow_snapshot();
        self.restore_flow(pre);

        if let Some(alternative) = alternative {
            self.walk_expression(&alternative);
        }

        LoopVisitor::<Walk>::join_arm(self, (!first_dead).then_some(post), end);
    }

    // Walk descendant nodes of `expr`, collecting the outermost
    // `AnyRExpression` nodes and recursing into them via `walk_expression`.
    // This skips intermediate wrapper nodes (e.g. `RElseClause`) while
    // correctly stopping at expression boundaries.
    fn walk_descendants(&mut self, node: &RSyntaxNode) {
        let mut preorder = node.preorder();

        // Skip the root node itself
        preorder.next();

        while let Some(event) = preorder.next() {
            let WalkEvent::Enter(node) = event else {
                continue;
            };
            if let Some(expr) = node.cast::<AnyRExpression>() {
                self.walk_expression(&expr);
                preorder.skip_subtree();
            }
        }
    }

    fn walk_function(&mut self, fun: &RFunctionDefinition) {
        let watermark = self.scan.deferred_bodies.len();
        let scope = self.push_scope(ScopeKind::Function, frame_identity(fun));

        let parent_attaches = self.scan.attached_so_far.enter_lazy();

        let params = fun.parameters().ok();
        let body = fun.body().ok();

        // Approximate lazy evaluation by assuming all defaults are forced in
        // parameter order before the body. Keep their flow state so a binding
        // made on only some paths of a default stays conditional in the body.
        // If a default transfers control, also keep the path where it was
        // never forced. Returns from defaults and the body leave the same
        // function and join before its exit hooks run.
        self.begin_scan();
        let end = fun.syntax().text_trimmed_range().end();
        LoopVisitor::<Scan>::in_return_target(self, end, |this| {
            if let Some(params) = &params {
                this.scan_parameter_defaults(params);
            }
            if let Some(body) = &body {
                this.scan_expression(body);
            }
        });

        // Deferred bodies must be scanned before walking the defaults, or
        // calls such as `library()` inside a default's `on.exit()` body have
        // no recorded semantic decision for the walk to consume.
        self.scan_deferred_bodies(watermark);
        self.end_scan();
        self.enter_body_globals(scope);

        // The scope's final bindings include paths that returned early.
        LoopVisitor::<Walk>::in_return_target(self, end, |this| {
            if let Some(params) = &params {
                this.walk_parameters(params);
            }
            if let Some(body) = &body {
                this.walk_expression(body);
            }
        });
        // Nothing after the body can write to its view.
        self.walk.global_views.remove(&scope);

        // Restore possible masks too. A conditional attach here must not
        // turn a binding operator in a sibling function into a writer.
        self.scan.attached_so_far.leave_lazy(parent_attaches);
        self.pop_scope(scope);
    }

    fn walk_parameters(&mut self, params: &RParameters) {
        for param in params.items().iter() {
            let Ok(param) = param else { continue };
            self.walk_parameter(&param);
        }
    }

    fn walk_parameter(&mut self, param: &RParameter) {
        let flags = SymbolFlags::IS_BOUND.union(SymbolFlags::IS_PARAMETER);

        if let Ok(name) = param.name() {
            match &name {
                AnyRParameterName::RIdentifier(ident) => {
                    self.add_definition(
                        &ident.name_text(),
                        flags,
                        DefinitionKind::Parameter(AstPtr::new(param)),
                        ident.syntax().text_trimmed_range(),
                    );
                },
                AnyRParameterName::RDots(dots) => {
                    self.add_definition(
                        "...",
                        flags,
                        DefinitionKind::Parameter(AstPtr::new(param)),
                        dots.syntax().text_trimmed_range(),
                    );
                },
                AnyRParameterName::RDotDotI(ddi) => {
                    self.add_definition(
                        &ddi.syntax().text_trimmed().to_string(),
                        flags,
                        DefinitionKind::Parameter(AstPtr::new(param)),
                        ddi.syntax().text_trimmed_range(),
                    );
                },
                AnyRParameterName::RBogusParameterName(_) => {},
            }
        }

        // The body can still run without forcing a default that returns
        // early or loops forever.
        if let Some(default) = param.default() {
            if let Ok(value) = default.value() {
                LoopVisitor::<Walk>::in_region(
                    self,
                    Evaluation::PossibleArgument,
                    &value,
                    |this| this.walk_expression(&value),
                );
            }
        }
    }

    fn walk_assignment(&mut self, op: &RBinaryExpression) {
        let right = op.is_right_assignment();
        let super_assign = is_super_assignment(op);

        // Value side first to record uses before the binding. The uses
        // might refer to the same symbol as the new binding, but refer
        // to a different place (previous binding).
        let value = if right { op.left() } else { op.right() };
        if let Ok(value) = value {
            self.walk_expression(&value);
        }

        let target = if right { op.right() } else { op.left() };
        let Ok(target) = target else { return };

        let Some((name, range)) = assignment_name(&target) else {
            // The root of a `<<-` replacement such as `x$a <<- v` stays a plain
            // use. R reads and rebinds `x` in an enclosing frame, and the
            // index records no definition there. Lookup from the use starts
            // in the current frame, so it can find a local `x` that R skips.
            // Don't add a use for a captured root, as in
            // `names(quote(x)) <<- v`: it would have the same problem.
            if super_assign {
                self.walk_expression(&target);
            } else {
                self.walk_replacement(op, &target);
            }
            return;
        };

        if super_assign {
            self.add_super_definition(
                &name,
                DefinitionKind::SuperAssignment(AstPtr::new(op)),
                range,
            );
        } else {
            self.add_definition(
                &name,
                SymbolFlags::IS_BOUND,
                DefinitionKind::Assignment(AstPtr::new(op)),
                range,
            );
        }
    }

    /// R rebinds the root of a complex target, as in
    /// `` x$a <- v `` becoming `` x <- `$<-`(x, "a", v) ``.
    ///
    /// The scan also uses [`replacement_root()`], so its binding tables agree
    /// with the definitions recorded here.
    fn walk_replacement(&mut self, op: &RBinaryExpression, target: &AnyRExpression) {
        let scope = self.current_scope;
        let first_target_use = self.walk.uses[scope].len();
        // Walking the target consumes its argument effects.
        let root = replacement_root(target, &self.records.call_records);

        // In `names(quote(x)) <- v`, R reads `x` into a temporary and calls
        // `quote()` with the temporary's name. Record that read before walking
        // the target, because its other arguments can write `x`.
        if let Some(root) = root.as_ref().filter(|root| root.is_captured) {
            self.add_use(
                &root.identifier.name_text(),
                root.identifier.syntax().text_trimmed_range(),
                UseKind::Value,
            );
        }
        self.walk_expression(target);

        let Some(root) = root else {
            return;
        };
        let range = root.identifier.syntax().text_trimmed_range();
        let root_use = self.walk.uses[scope]
            .iter()
            .skip(first_target_use)
            .find(|(_, use_site)| use_site.range == range)
            .map(|(use_id, _)| use_id);
        let Some(root_use) = root_use else {
            stdext::debug_panic!("Replacement root at {range:?} is not a use of its scope");
            return;
        };

        // `add_definition()` may route the definition to an owner scope, so
        // the use keeps its own scope.
        let kind = DefinitionKind::Replacement {
            node: AstPtr::new(op),
            root_use: ScopedUseId {
                scope,
                use_id: root_use,
            },
        };
        self.add_definition(
            &root.identifier.name_text(),
            SymbolFlags::IS_BOUND,
            kind,
            range,
        );
    }

    fn walk_namespace_access(&mut self, expr: &RNamespaceExpression) {
        let Some(kind) = namespace_access_kind(expr) else {
            return;
        };
        let Some(package) = expr
            .left()
            .ok()
            .and_then(|selector| selector.identifier_text())
        else {
            return;
        };
        // A bare `pkg::` still identifies a dependency despite its missing selector.
        let symbol = expr
            .right()
            .ok()
            .and_then(|selector| selector.identifier_text());
        let offset = expr.syntax().text_trimmed_range().start();
        if self.walk.cursor.dead {
            return;
        }
        self.walk
            .namespace_accesses
            .push(NamespaceAccess::new(package, symbol, kind, offset));
    }

    /// Take the whole record before walking the arguments. For a bare call,
    /// `link_call_head()` first needs the record to check `consumes_effects()`
    /// and the argument lookups. Leave [`ArgumentEffects::Walked`] so a second
    /// visit can't mistake a missing record for ordinary evaluation.
    fn take_call_record(&mut self, call: &RCall) -> CallRecord {
        let range = call.syntax().text_trimmed_range();
        let Some(record) = self.records.call_records.get_mut(&range) else {
            return CallRecord::default();
        };
        mem::replace(record, CallRecord {
            arguments: ArgumentEffects::Walked,
            ..CallRecord::default()
        })
    }
}

/// Flow state for each scope a branch or loop can update, innermost first
/// (see [`SemanticIndexBuilder::flow_scopes()`]). In an eager block, a
/// global `source()` can write to file scope and `<<-` can update a binding
/// in any intervening scope. Each such scope needs a snapshot to keep a
/// write in one branch out of the other and to let a read at the top of a
/// loop see the previous iteration's writes.
///
/// All paths at a join start in the same scope, so their snapshots list
/// the same scopes in the same order.
///
/// A global `source()` in a function can change the body's global view
/// without changing file scope, so the snapshot includes that view too.
#[derive(Clone, Default)]
pub(super) struct OwnerSnapshot(
    SmallVec<[(ScopeId, FlowSnapshot); 1]>,
    Option<(ScopeId, GlobalView)>,
);

impl OwnerSnapshot {
    /// Keep only the enclosing scopes when forwarding an early return.
    /// `block` must be an eager block and the first scope in this snapshot.
    ///
    /// If Oak can't identify the block's environment, `exits` pairs its
    /// definitions with possible definitions in the caller. Only copy those
    /// that reach this return, not ones that reach the end by other paths.
    fn leave_block(mut self, block: ScopeId, exits: &[CallerExit]) -> Self {
        if self.0.is_empty() {
            stdext::debug_panic!("Snapshot inside a block has no scopes");
            return self;
        }
        let (scope, inner) = self.0.remove(0);
        stdext::soft_assert!(scope == block);
        for exit in exits {
            if !inner.definitions(exit.symbol).contains(&exit.definition) {
                continue;
            }
            if let Some((_, state)) = self.0.iter_mut().find(|(scope, _)| *scope == exit.owner) {
                state.add_definition(exit.owner_symbol, exit.owner_definition);
            }
        }
        self
    }
}

impl Snapshot for OwnerSnapshot {
    fn join(&mut self, other: Self) {
        stdext::soft_assert!(self.0.len() == other.0.len());
        for ((scope, state), (other_scope, other_state)) in self.0.iter_mut().zip(other.0) {
            stdext::soft_assert!(*scope == other_scope);
            state.merge(other_state);
        }
        match (&mut self.1, other.1) {
            (Some((body, view)), Some((other_body, other_view))) => {
                stdext::soft_assert!(*body == other_body);
                view.join(other_view);
            },
            (None, None) => {},
            _ => stdext::debug_panic!("Only one path at a join has a global view"),
        }
    }
}

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// The current scope through the nearest lazy scope or file scope,
    /// inclusive. A lazy body may run later, so its branches and loops
    /// don't control the enclosing flow. Even a global `source()` inside
    /// it can't replace file-scope definitions in the walk. It writes to
    /// the body's view of the global frame instead (see
    /// [`Self::flow_globals()`]).
    fn flow_scopes(&self) -> SmallVec<[ScopeId; 2]> {
        let mut scopes = SmallVec::new();
        let mut scope = self.current_scope;
        loop {
            scopes.push(scope);
            if self.scopes[scope].kind.is_lazy() {
                break;
            }
            let Some(parent) = self.scopes[scope].parent else {
                break;
            };
            scope = parent;
        }
        scopes
    }

    /// The lazy body whose view of the global frame the current flow
    /// controls, if it has one.
    fn flow_globals(&self) -> Option<ScopeId> {
        if self.walk.global_views.is_empty() {
            return None;
        }
        self.enclosing_lazy_scope(self.current_scope)
            .filter(|body| self.walk.global_views.contains_key(body))
    }

    fn flow_snapshot(&self) -> OwnerSnapshot {
        let globals = self.flow_globals().and_then(|body| {
            let view = self.walk.global_views.get(&body)?;
            Some((body, view.snapshot(&self.walk.use_def_maps[body])))
        });
        OwnerSnapshot(
            self.flow_scopes()
                .into_iter()
                .map(|scope| (scope, self.walk.use_def_maps[scope].snapshot()))
                .collect(),
            globals,
        )
    }

    fn restore_flow(&mut self, snapshot: OwnerSnapshot) {
        for (scope, state) in snapshot.0 {
            self.walk.use_def_maps[scope].restore(state);
        }
        if let Some((body, view)) = snapshot.1 {
            self.walk.global_views.insert(body, view);
        }
    }
}

impl<R: ImportsResolver> LoopVisitor<Walk> for SemanticIndexBuilder<R> {
    type State = OwnerSnapshot;
    type Mark = WalkLoopEntry;
    type TargetMark = ();
    fn visit_other(&mut self, expr: &AnyRExpression) {
        self.walk_expression_inner(expr);
    }
    fn visit_piped_call(&mut self, _pipe: &AnyRExpression, call: &RCall) {
        self.walk_call(call);
    }
    fn open_return_target(&mut self) {}
    fn close_return_target(&mut self, (): ()) {}
    fn cursor(&mut self) -> &mut Cursor<Self::State> {
        &mut self.walk.cursor
    }
    /// The walk uses the scan's call records, so it can rule out a
    /// transfer even in an argument that contains calls.
    fn continues_through(&mut self, expr: &AnyRExpression) -> bool {
        !self
            .records
            .transferring_arguments
            .contains(&expr.syntax().text_trimmed_range())
    }
    fn snapshot(&self) -> Self::State {
        self.flow_snapshot()
    }
    fn resume(&mut self, state: Self::State, _: TextSize) {
        self.restore_flow(state);
    }
    fn for_sequence_and_binding(&mut self, stmt: &RForStatement) {
        // The sequence is evaluated before the for variable is bound,
        // so a use there reaches an earlier binding of that name, as
        // in `for (p in source(p))`.
        if let Ok(sequence) = stmt.sequence() {
            self.walk_expression(&sequence);
        }

        // The for variable is always bound (R sets it to NULL for
        // empty sequences), so its binding is recorded before the
        // snapshot. Assignments inside the body are conditional
        // (body may not execute for empty sequences).
        if let Ok(variable) = stmt.variable() {
            if let Some(name) = for_variable_name(&variable) {
                self.add_definition(
                    &name,
                    SymbolFlags::IS_BOUND,
                    DefinitionKind::ForVariable(AstPtr::new(stmt)),
                    variable.syntax().text_trimmed_range(),
                );
            }
        }
    }
    fn enter_loop(&mut self, _: &AnyRExpression) -> Self::Mark {
        self.enter_walk_loop()
    }
    fn leave_loop(
        &mut self,
        entries: Self::Mark,
        header: Option<OwnerSnapshot>,
        exit: Option<&mut OwnerSnapshot>,
        returned: Option<&mut OwnerSnapshot>,
    ) {
        self.leave_walk_loop(entries, header, exit, returned);
    }
    fn repeated(&mut self, expr: &AnyRExpression) {
        self.walk_expression(expr);
    }
}

/// Loop entry in each scope and in the body's global view, if any (see
/// [`OwnerSnapshot`]).
pub(super) struct WalkLoopEntry {
    scopes: SmallVec<[(ScopeId, LoopEntry); 1]>,
    globals: Option<GlobalLoopEntry>,
}

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    fn enter_walk_loop(&mut self) -> WalkLoopEntry {
        self.walk.loops += 1;
        let scopes = self
            .flow_scopes()
            .into_iter()
            .map(|scope| {
                let first_use = self.walk.uses[scope].next_id();
                (scope, self.walk.use_def_maps[scope].enter_loop(first_use))
            })
            .collect();
        let globals = self.flow_globals().and_then(|body| {
            let view = self.walk.global_views.get(&body)?;
            Some(self.walk.global_projections.enter_loop(body, view))
        });
        WalkLoopEntry { scopes, globals }
    }

    fn leave_walk_loop(
        &mut self,
        entries: WalkLoopEntry,
        header: Option<OwnerSnapshot>,
        mut exit: Option<&mut OwnerSnapshot>,
        mut returned: Option<&mut OwnerSnapshot>,
    ) {
        self.walk.loops = self.walk.loops.saturating_sub(1);
        let Some(header) = header else { return };
        if let (Some(entry), Some((_, header))) = (&entries.globals, &header.1) {
            let mut exits: SmallVec<[&mut GlobalView; 2]> =
                [exit.as_deref_mut(), returned.as_deref_mut()]
                    .into_iter()
                    .flatten()
                    .filter_map(|leaving| leaving.1.as_mut())
                    .map(|(_, view)| view)
                    .collect();
            self.walk
                .global_projections
                .finish_loop(entry, header, &mut exits);
        }
        let entries = entries.scopes;
        stdext::soft_assert!(entries.len() == header.0.len());
        for (index, (scope, entry)) in entries.iter().enumerate() {
            let Some((header_scope, header)) = header.0.get(index) else {
                continue;
            };
            stdext::soft_assert!(header_scope == scope);
            let mut exits: SmallVec<[&mut FlowSnapshot; 2]> =
                [exit.as_deref_mut(), returned.as_deref_mut()]
                    .into_iter()
                    .flatten()
                    .filter_map(|leaving| leaving.0.get_mut(index))
                    .map(|(_, state)| state)
                    .collect();
            self.walk.use_def_maps[*scope].finish_loop_defs(
                entry,
                header,
                &mut exits,
                &self.walk.uses[*scope],
            );
        }
    }
}
