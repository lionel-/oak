//! The walk pass: the recursive descent that writes the arenas (scopes,
//! symbols, definitions, uses, use-def maps), reusing the scan's decisions.
//! See the module docs on [`super`] for the scan/walk split.

use std::mem;

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRParameterName;
use aether_syntax::RArgumentList;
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
use itertools::Either;
use oak_core::syntax_ext::AnyRSelectorExt;
use oak_core::syntax_ext::AnyRStatementExt;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RIdentifierExt;
use oak_index_vec::Idx;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use url::Url;

use super::attaches::OperationInput;
use super::control::Cursor;
use super::control::Evaluation;
use super::control::LoopVisitor;
use super::control::ReturnBoundary;
use super::control::Scan;
use super::control::Snapshot;
use super::control::Transfer;
use super::control::Walk;
use super::head::assignment_name;
use super::head::for_variable_name;
use super::head::function_head;
use super::head::is_super_assignment;
use super::head::namespace_access_kind;
use super::invocation::ObservedFrame;
use super::invocation::ObservedImport;
use super::invocation::SourceReplay;
use super::records::replacement_root;
use super::records::Actual;
use super::records::ArgumentEffects;
use super::records::AttachedPackage;
use super::records::CallRecord;
use super::records::PublishedLookup;
use super::records::SourceDestination;
use super::records::SourcedFile;
use super::scan::frame_identity;
use super::scan::WrittenScope;
use super::CallHead;
use super::SemanticIndexBuilder;
use crate::effects::AssignBinding;
use crate::effects::EffectSite;
use crate::effects::QuoteHole;
use crate::effects::ResolvedArgumentEffect;
use crate::effects::TargetAccess;
use crate::resolver::ExportFact;
use crate::resolver::ImportsResolver;
use crate::semantic_index::AttachOccurrence;
use crate::semantic_index::AttachRegion;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::CapturedRegion;
use crate::semantic_index::Definition;
use crate::semantic_index::DefinitionId;
use crate::semantic_index::DefinitionKind;
use crate::semantic_index::EnclosingSnapshotId;
use crate::semantic_index::EnclosingSnapshotKey;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::NamespaceAccess;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::ScopeId;
use crate::semantic_index::ScopeKind;
use crate::semantic_index::ScopedUseId;
use crate::semantic_index::SemanticCall;
use crate::semantic_index::SemanticCallKind;
use crate::semantic_index::SemanticDiagnostic;
use crate::semantic_index::SourceRank;
use crate::semantic_index::SymbolFlags;
use crate::semantic_index::SymbolId;
use crate::semantic_index::Use;
use crate::semantic_index::UseId;
use crate::semantic_index::UseKind;
use crate::semantic_index::UseRole;
use crate::source_operation::SourceOperationLink;
use crate::use_def_map::FlowSnapshot;
use crate::use_def_map::GlobalLoopEntry;
use crate::use_def_map::GlobalView;
use crate::use_def_map::HelperWriteId;
use crate::use_def_map::LoopEntry;
use crate::use_def_map::RecordedExports;
use crate::use_def_map::Write;
use crate::use_def_map::WriteTiming;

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
                let name = ident.name_text();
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
            AnyRExpression::RCall(call) => {
                // Record the callee as a use (a no-op for `pkg::fn`) before
                // handling NSE.
                if let Ok(func) = call.function() {
                    self.walk_call_head(&func, call.syntax().text_trimmed_range());
                }

                let mut record = self.take_call_record(call);
                let lookups = mem::take(&mut record.lookups);
                match mem::take(&mut record.arguments) {
                    ArgumentEffects::Ordinary => {
                        if let Ok(args) = call.arguments() {
                            self.walk_call_arguments(&args.items(), &lookups);
                        }
                    },
                    ArgumentEffects::Scanned(actuals) => {
                        self.walk_nse_call(call, actuals, &lookups)
                    },
                    ArgumentEffects::Walked => {
                        stdext::debug_panic!(
                            "Repeated walk of call at {:?}",
                            call.syntax().text_trimmed_range()
                        );
                        return;
                    },
                }

                self.walk_semantic_call(call, record);
            },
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

    /// Only the call head's own scope and its ancestors can supply the
    /// binding the scan skipped. Record a skip only if the written scope
    /// matches one of them.
    fn publish_skipped_scope(&mut self, range: TextRange, head: ScopedUseId) {
        let Some(&skipped) = self.scan.skipped_heads.get(&range) else {
            return;
        };
        let scope = self.ancestor_scope_ids(head.scope).find(|&scope| {
            let scope = &self.scopes[scope];
            WrittenScope::of(scope.kind, scope.range) == skipped
        });
        let Some(scope) = scope else {
            return;
        };
        self.walk
            .observed_skips
            .push(((head.scope, head.use_id), scope));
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
            // index records no definition there.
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
        self.walk_expression(target);

        let Some(root) = root else {
            return;
        };
        let range = root.syntax().text_trimmed_range();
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
        self.add_definition(&root.name_text(), SymbolFlags::IS_BOUND, kind, range);
    }

    fn walk_arguments(&mut self, args: &RArgumentList) {
        self.walk_call_arguments(args, &[]);
    }

    fn walk_call_arguments(&mut self, args: &RArgumentList, lookups: &[PublishedLookup]) {
        for item in args.iter() {
            let Ok(arg) = item else { continue };
            if let Some(value) = arg.value() {
                self.walk_ordinary_argument(&value, lookups, ReturnBoundary::Passes);
            }
        }
    }

    /// Record the argument's ordinary uses, then any lookup the callee adds
    /// at the same flow position. Even an ordinary argument needs a
    /// `boundary` if a competing callee catches `return()`.
    fn walk_ordinary_argument(
        &mut self,
        value: &AnyRExpression,
        lookups: &[PublishedLookup],
        boundary: ReturnBoundary,
    ) {
        let range = value.syntax().text_trimmed_range();
        LoopVisitor::<Walk>::in_region(self, Evaluation::PossibleArgument, value, |this| {
            // The ordinary argument walk adds no scope to remove before
            // forwarding a disputed return.
            let ((), returned) =
                LoopVisitor::<Walk>::in_return_boundary(this, boundary, range.end(), |this| {
                    this.walk_expression(value)
                });
            if let Some(returned) = returned {
                LoopVisitor::<Walk>::forward_return(this, returned);
            }
            for lookup in lookups {
                if range.contains_range(lookup.site) {
                    this.add_argument_lookup(lookup);
                }
            }
        });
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

    // Handle effects recognised by the scan and emit semantic calls
    fn walk_semantic_call(&mut self, call: &aether_syntax::RCall, record: CallRecord) {
        let CallRecord {
            attach,
            source,
            operation_input,
            single_file,
            destination,
            observed_imports,
            assign,
            invocation,
            return_early,
            continuation: _,
            arguments: _,
            lookups: _,
            frame_reads: _,
            transfers_control: _,
        } = record;

        if let Some((attach, coverage)) = attach {
            self.walk_attach_call(call, attach, coverage);
        }
        if !source.is_empty() {
            self.walk_source_call(call, source, single_file, destination, operation_input);
        }
        if !assign.is_empty() {
            self.walk_assign_call(call, assign);
        }
        if let Some(invocation) = invocation {
            self.replay_invocation(call, *invocation);
        }
        // Evaluating the enclosing helper at a call site can resolve files
        // that the body's own scan misses. Add their possible imports last
        // so a definite write by this call or a helper it enters can't
        // erase them.
        self.add_observed_imports(call, observed_imports);
        // As in the scan, writes by the arguments and the call itself
        // must reach the return target.
        if let Some(transfer) = return_early {
            LoopVisitor::<Walk>::return_early(self, transfer);
        }
    }

    fn walk_attach_call(
        &mut self,
        call: &aether_syntax::RCall,
        attach: AttachedPackage,
        coverage: Option<PathCoverage>,
    ) {
        // A runtime attach is global. Index it in the call's scope: a lazy
        // body need not run, and a disputed eager call need not attach.
        let range = call.syntax().text_trimmed_range();
        let region = self.attach_region(attach.occurrence, coverage);
        self.push_attach(attach, region, range);
    }

    /// Each emitted occurrence needs its own slot, even when two targets
    /// of one `sourceDir()` call forward the same package.
    pub(super) fn push_attach(
        &mut self,
        attach: AttachedPackage,
        region: AttachRegion,
        range: TextRange,
    ) {
        let AttachedPackage {
            package,
            occurrence,
        } = attach;
        let slot = self.walk.semantic_calls.len();
        let previous = self.walk.attach_slots.insert(occurrence, slot);
        stdext::soft_assert!(previous.is_none());
        self.walk.semantic_calls.push(SemanticCall {
            kind: SemanticCallKind::Attach {
                package: package.into_string(),
                region,
            },
            range,
            scope: self.current_scope,
            operation: None,
        });
    }

    /// An interval can only describe a known effect. The scan records both
    /// whether the attach runs and where its enclosing control region ends.
    pub(super) fn attach_region(
        &self,
        occurrence: AttachOccurrence,
        coverage: Option<PathCoverage>,
    ) -> AttachRegion {
        if coverage != Some(PathCoverage::Full) {
            return AttachRegion::Unknown;
        }
        match self.records.attach_effect_ends.get(&occurrence) {
            Some(&end) => AttachRegion::Conditional { end },
            None => AttachRegion::Unconditional,
        }
    }

    // `source("file.R")` creates `DefinitionKind::Import` forwarding
    // bindings for the target file's exports. They shadow earlier bindings
    // like ordinary definitions, but `resolve_definition()` follows them to
    // their definitions in the sourced file.
    //
    // Uses in the call stay in its syntactic scope. `File::sourced_by_at_top_level()`
    // needs the scope that receives the imports instead, so the `Source`
    // record uses that scope. For example, `local(source("a.R"))` in a
    // standalone script imports into file scope.
    //
    // If the scan can't resolve `local`, it records no paths. If it knows
    // the destination but can't track its frame (`SourceDestination::Untracked`),
    // the walk records the imports in the calling scope.
    //
    // Reuse the scan's targets so the walk doesn't have to extract paths
    // or resolve files again.
    fn walk_source_call(
        &mut self,
        call: &aether_syntax::RCall,
        sourced: Vec<SourcedFile>,
        single_file: bool,
        destination: Option<SourceDestination>,
        input: Option<OperationInput>,
    ) {
        let owner = self.import_owner(destination);
        let files = sourced
            .into_iter()
            .map(|file| EmittedFile::new(file, |_, exports| EmittedExports::Direct(exports)));
        self.emit_source_operation(call, files, single_file, owner, input, None);
    }

    /// Files that evaluations of the enclosing helper sourced at `call`, or
    /// under a helper they entered there, add possible imports after the
    /// call's own, even when the scan resolved no path (see
    /// `scan_observed_imports()`).
    ///
    /// An observation adds possible `Import` definitions to the current
    /// scope or the body's global view, not another `Source` record or
    /// operation rank. Replay at the helper call accounts for the packages
    /// the file attaches.
    fn add_observed_imports(&mut self, call: &aether_syntax::RCall, observed: Vec<ObservedImport>) {
        for ObservedImport { file, names } in observed {
            let destination = match file.frame {
                ObservedFrame::Global => SourceDestination::DeferredGlobal,
                ObservedFrame::Private(_) => SourceDestination::Current,
            };
            let owner = self.import_owner(Some(destination));
            for name in names.iter() {
                let write = Write::Immediate(Some(PathCoverage::Partial));
                self.add_import(call, owner, &file.url, name, write);
            }
        }
    }

    /// Where the walk records imports for the scan's `destination`. In dead
    /// code a deferred global import gets only an index entry in the calling
    /// scope, not a write to the body's global view.
    ///
    /// A body has a view of the global frame only if its scan records a
    /// global import: from one of its own global `source()` calls, from a
    /// global `source()` of a helper the body calls and the scan evaluates,
    /// or observed when the scan evaluated the body at one of its calls
    /// (see `scan_observed_imports()`). A call with no imports, for example
    /// one whose path doesn't resolve, needs none.
    pub(super) fn import_owner(&self, destination: Option<SourceDestination>) -> ImportOwner {
        match destination {
            Some(SourceDestination::FileFrame) => ImportOwner::Scope(ScopeId::from(0)),
            Some(SourceDestination::DeferredGlobal) if !self.walk.cursor.dead => {
                match self.enclosing_lazy_scope(self.current_scope) {
                    Some(body) => ImportOwner::BodyGlobals(body),
                    None => {
                        stdext::debug_panic!("A global import in a body has no body");
                        ImportOwner::Scope(self.current_scope)
                    },
                }
            },
            Some(
                SourceDestination::Current |
                SourceDestination::Untracked |
                SourceDestination::DeferredGlobal,
            ) |
            None => ImportOwner::Scope(self.current_scope),
        }
    }

    /// Each target of one `source()` gets a `Source` slot, imports into
    /// `owner` and any attaches it forwards. At load time the targets share
    /// a rank, which this returns. During replay, `call` is the helper call
    /// and `replay` describes the call in the helper's body.
    pub(super) fn emit_source_operation(
        &mut self,
        call: &aether_syntax::RCall,
        files: impl IntoIterator<Item = EmittedFile>,
        single_file: bool,
        owner: ImportOwner,
        input: Option<OperationInput>,
        mut replay: Option<SourceReplay<'_>>,
    ) -> Option<SourceRank> {
        let range = call.syntax().text_trimmed_range();
        // For a body's global view, keep the call's syntactic scope, even
        // inside an eager block. File scope would imply a load-time import.
        let (record_scope, owner_scope) = match owner {
            ImportOwner::Scope(scope) => (scope, Some(scope)),
            ImportOwner::BodyGlobals(_) => (self.current_scope, None),
        };

        // Only a call that runs at load time pins down what the sourced
        // file's top level can see. One inside a function body might never
        // run, or might run after the rest of this file, so we record
        // nothing there and let the sourced file fall back to whole-file
        // exports. Record before adding imports so the snapshot excludes
        // writes from this execution of the call.
        let rank = self
            .enclosing_lazy_scope(self.current_scope)
            .is_none()
            .then(|| self.walk.use_def_maps[ScopeId::from(0)].record_source_call());
        // All targets share one rank and one attach input. The first
        // `Source` slot marks where that input ends, since even the first
        // target can forward attaches between `Source` slots.
        if let Some(rank) = rank {
            let input = input.unwrap_or_default();
            stdext::soft_assert!(rank.index() == self.walk.source_operations.len());
            let first_source_slot = self.walk.semantic_calls.len();
            self.walk.source_operations.push((first_source_slot, input));
        }
        // A direct call marks where later writes in the caller's file
        // frame begin. A global `source()` in an eager block can mark that
        // point too. In a loop, a write after one call can precede the next,
        // even if the loop surrounds the block.
        let direct = rank.filter(|_| {
            single_file &&
                owner_scope == Some(ScopeId::from(0)) &&
                self.walk.loops == 0 &&
                !replay.as_ref().is_some_and(|replay| replay.in_loop) &&
                !self.walk.cursor.dead
        });

        for (
            position,
            EmittedFile {
                path,
                target,
                coverage,
            },
        ) in files.into_iter().enumerate()
        {
            // Record every sourced file, independent of whether it resolved.
            // `resolved` pins the canonical URL when resolution succeeded so
            // reflective queries (diagnostics for unresolved `source()`,
            // file-dependency views) read the outcome without re-resolving.
            let resolved = target.as_ref().map(|target| target.url.clone());
            self.walk.semantic_calls.push(SemanticCall {
                kind: SemanticCallKind::Source { path, resolved },
                range,
                scope: record_scope,
                operation: rank.map(|rank| SourceOperationLink { rank, position }),
            });

            let Some(EmittedTarget {
                url: file,
                exports,
                callees,
                attaches,
            }) = target
            else {
                continue;
            };
            stdext::soft_assert!(
                matches!(exports, EmittedExports::Replayed(_)) == replay.is_some()
            );

            for (name, write, helper_write) in exports.into_writes() {
                let proof = callees.get(&name);
                let id = self.add_import(call, owner, &file, &name, write);
                if let (Some(replay), Some(helper_write), Some((_, definition))) =
                    (replay.as_mut(), helper_write, id)
                {
                    replay.writes.bind_import(helper_write, definition);
                }
                // `record_source_resolution()` kept only the proofs that
                // hold in the destination.
                if let (Some(id), Some(proof)) = (id, proof) {
                    self.walk.independent_skips.insert(id, *proof.indexed());
                }
            }

            // A sourced `library()` attaches to R's global search path. Model it
            // as an `Attach` in this `source()` call's scope so import resolution
            // handles it like a local `library()` call.
            for attach in attaches {
                let region = match &replay {
                    Some(replay) => {
                        self.replayed_attach_region(attach.occurrence, replay.chosen_at_exit)
                    },
                    None => self.attach_region(attach.occurrence, coverage),
                };
                self.push_attach(attach, region, range);
            }
            // The call's own imports aren't later writes. Start the suffix
            // only after publishing them.
            if let Some(rank) = direct {
                self.walk.use_def_maps[ScopeId::from(0)].finish_direct_source(rank, file);
            }
        }
        rank
    }

    /// Add the `Import` definition of `name` from `file` that `call` makes
    /// in `owner`. Returns the frame scope and definition, if any.
    fn add_import(
        &mut self,
        call: &aether_syntax::RCall,
        owner: ImportOwner,
        file: &Url,
        name: &str,
        write: Write,
    ) -> Option<(ScopeId, DefinitionId)> {
        // Empty range: R's `source()` imports names implicitly (unlike
        // Python's `from x import y` where `y` appears in the text).
        // There's no text span to assign to these definitions.
        let name_range = TextRange::empty(call.syntax().text_trimmed_range().start());
        let kind = DefinitionKind::Import {
            call: AstPtr::new(call),
            file: file.clone(),
            name: name.to_string(),
        };
        match owner {
            ImportOwner::Scope(owner) => self
                .add_definition_in(owner, name, SymbolFlags::IS_BOUND, kind, name_range, write)
                .map(|id| (owner, id)),
            ImportOwner::BodyGlobals(body) => {
                let id = self.add_body_global_import(body, name, kind, name_range, write);
                Some((ScopeId::from(0), id))
            },
        }
    }

    // `assign("x", value)` binds `x` in the current scope, the same as `x <-
    // value` would. We record a `DefinitionKind::Assign` def so it feeds the
    // use-def map, `exports()`, and goto exactly like a syntactic assignment.
    // The name is not chased to its value, so an `assign("f", local)` def
    // carries no NSE, just like `f <- local`.
    fn walk_assign_call(
        &mut self,
        call: &aether_syntax::RCall,
        bindings: Vec<(AssignBinding, Option<PathCoverage>)>,
    ) {
        self.add_assign_definitions(&AnyRExpression::RCall(call.clone()), bindings);
    }

    /// Emit the `Assign` definition for a binding operator (e.g. `x %<>% f()`) the
    /// scan recognized, after its operands were collected as uses.
    fn walk_assign_operator(&mut self, bin: &RBinaryExpression) {
        let range = bin.syntax().text_trimmed_range();
        let bindings = match self.records.call_records.get(&range) {
            Some(record) if !record.assign.is_empty() => record.assign.clone(),
            _ => return,
        };

        self.add_assign_definitions(&AnyRExpression::RBinaryExpression(bin.clone()), bindings);
    }

    /// Process a call the scan pass decided is NSE, using the resolved argument
    /// scoping the scan cached. Handle each scoped argument, pushing NSE scopes
    /// inline.
    fn walk_nse_call(&mut self, call: &RCall, effects: Vec<Actual>, lookups: &[PublishedLookup]) {
        let Ok(args) = call.arguments() else {
            return;
        };
        let items = args.items();

        // In `evalq(e <- 3, e)` the environment use reaches the definition
        // from before the block. Only inert arguments move, so scopes
        // and definitions stay in source order.
        for (value, actual) in Actual::in_order(&items, &effects) {
            if actual.also_captured {
                self.walk
                    .also_captured
                    .push(value.syntax().text_trimmed_range());
            }
            LoopVisitor::<Walk>::in_treatment(self, actual.treatment(), &value, |this| {
                let boundary =
                    LoopVisitor::<Walk>::boundary_at_call(this, actual.return_boundary());
                let Some(effect) = &actual.effect else {
                    // A delayed value has no scope of its own. Preserve the
                    // ordinary argument walk, but not its publication time.
                    let outer = this.walk.in_delayed_value;
                    this.walk.in_delayed_value |= actual.delayed_value;
                    this.walk_ordinary_argument(&value, lookups, boundary);
                    this.walk.in_delayed_value = outer;
                    return;
                };
                match effect {
                    ResolvedArgumentEffect::EvalQ { env, timing } => {
                        let returned = LoopVisitor::<Walk>::in_region(
                            this,
                            actual.evaluation(*env, *timing),
                            &value,
                            |this| this.walk_nse_argument(*env, *timing, actual, boundary, &value),
                        );
                        if let Some(returned) = returned {
                            LoopVisitor::<Walk>::forward_return(this, returned);
                        }
                    },
                    // Quoted argument: only the unquote holes are live.
                    ResolvedArgumentEffect::Quote { holes } => {
                        let scope = this.current_scope;
                        this.walk
                            .captures
                            .entry(scope)
                            .or_default()
                            .push(CapturedRegion::new(
                                &value,
                                holes.iter().map(|hole| {
                                    let (QuoteHole::Eager(expression) |
                                    QuoteHole::Possible(expression)) = hole;
                                    expression
                                }),
                            ));
                        for hole in holes {
                            LoopVisitor::<Walk>::visit_hole(this, hole);
                        }
                    },
                }
                // Replay the exit before `in_actual()` joins the path
                // where the argument didn't run, just as the scan does.
                let range = value.syntax().text_trimmed_range();
                if this.records.competitor_exits.contains(&range) {
                    LoopVisitor::<Walk>::return_early(this, Transfer::Possible);
                }
            });
        }
    }

    /// Walk a single NSE argument body, pushing a scope when appropriate.
    ///
    /// Each body catches `return()`. If a competing callee may force an
    /// ordinary argument instead, the enclosing target also needs a copy
    /// of the returned states.
    ///
    /// In the caller's scope, forward the copy inside the region so
    /// `possible_argument()` keeps the unforced path. For an isolated block,
    /// remove its scope and give the copy to the caller to forward once
    /// the enclosing cursor is restored.
    fn walk_nse_argument(
        &mut self,
        env: EvalEnv,
        timing: EvalTiming,
        actual: &Actual,
        boundary: ReturnBoundary,
        value: &AnyRExpression,
    ) -> Option<OwnerSnapshot> {
        let placement = actual.placement;
        let end = value.syntax().text_trimmed_range().end();
        match (env, timing) {
            // Calls like `evalq()`
            (EvalEnv::Current, EvalTiming::Eager) => {
                let ((), returned) =
                    LoopVisitor::<Walk>::in_return_boundary(self, boundary, end, |this| {
                        this.walk_expression(value)
                    });
                if let Some(returned) = returned {
                    LoopVisitor::<Walk>::forward_return(self, returned);
                }
                None
            },

            // Calls like `local()`. A block whose environment Oak doesn't
            // identify is analyzed in this scope too, but R may run it in
            // the caller's frame, so each of its definitions that reaches
            // its end is also a possible definition of the caller (see
            // `add_possible_caller_exit_definitions()`).
            (EvalEnv::Nested, EvalTiming::Eager) => {
                let range = value.syntax().text_trimmed_range();
                let kind = placement.nested_scope(timing);
                let scope = self.push_scope(kind, range);

                // Install the scanned names the descent recorded for this body,
                // before collecting so lazy children inside can see them via
                // `scope_binds_anywhere()`.
                match self.records.eager_bindings.remove(&range) {
                    Some(bound) => self.scan.bound_anywhere[scope] = bound,
                    None => {
                        // An eager NSE scope is reachable only through the scan
                        // unit that descended into it, so its scanned entry must
                        // exist. If not this is a builder bug. In release
                        // builds we still scan the body here so the walk can
                        // proceed. This fallback runs with an empty eager
                        // environment and its shadow decisions are more
                        // degraded than a real lazy unit's.
                        stdext::debug_panic!(
                            "Missing scanned bound names for eager NSE body at {range:?}"
                        );
                        self.begin_scan();
                        self.scan_expression(value);
                    },
                }

                // Collecting definitions before the join would miss writes
                // that reach the caller only on an early return.
                let ((), returned) =
                    LoopVisitor::<Walk>::in_return_boundary(self, boundary, end, |this| {
                        this.walk_expression(value)
                    });
                let exits = if kind.unidentified_environment() {
                    self.add_possible_caller_exit_definitions(scope)
                } else {
                    Vec::new()
                };
                self.pop_scope(scope);
                returned.map(|returned| returned.leave_block(scope, &exits))
            },

            // Calls like `on_load()`. The deferred drain already scanned this
            // body. Its owner, the file or a lazy unit, has already merged
            // its hooks' masks for all its children.
            (EvalEnv::Current, EvalTiming::Lazy) => {
                let kind = ScopeKind::Nse(EvalEnv::Current, EvalTiming::Lazy);
                let range = value.syntax().text_trimmed_range();
                let scope = self.push_scope(kind, range);
                LoopVisitor::<Walk>::in_return_target(self, end, |this| {
                    this.walk_expression(value)
                });
                self.pop_scope(scope);
                None
            },

            // Calls like `reactive()`. Its own scan unit, scanned here on entry
            // in the child's flow context. Its body can queue `on_load()`s that
            // own the `reactive()` scope, so drain them before walking. As for
            // `local()`, the definitions of a block whose environment Oak
            // doesn't identify are possible definitions of the caller.
            (EvalEnv::Nested, EvalTiming::Lazy) => {
                let kind = placement.nested_scope(timing);
                let scope = self.push_scope(kind, value.syntax().text_trimmed_range());

                let parent_attaches = self.scan.attached_so_far.enter_lazy();

                self.begin_scan();
                let watermark = self.scan.deferred_bodies.len();
                LoopVisitor::<Scan>::in_return_target(self, end, |this| {
                    this.scan_expression(value)
                });
                self.scan_deferred_bodies(watermark);
                self.end_scan();
                LoopVisitor::<Walk>::in_return_target(self, end, |this| {
                    this.walk_expression(value)
                });

                // Discard attaches made in the lazy context.
                self.scan.attached_so_far.leave_lazy(parent_attaches);
                self.pop_scope(scope);
                None
            },
        }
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

// State management

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    fn add_definition(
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
    fn add_definition_in(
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
    fn add_body_global_import(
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
    fn enter_body_globals(&mut self, body: ScopeId) {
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
    fn add_possible_caller_exit_definitions(&mut self, scope: ScopeId) -> Vec<CallerExit> {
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
    fn add_super_definition(&mut self, name: &str, kind: DefinitionKind, range: TextRange) {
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

    fn add_assign_definitions(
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

    fn add_use(&mut self, name: &str, range: TextRange, kind: UseKind) -> ScopedUseId {
        self.add_use_with_role(name, range, kind, UseRole::Expression)
    }

    /// The only writer of lookup uses, which are function lookups. A lookup
    /// follows the value read at the same site, if any, directly:
    /// `SemanticIndex::occurrence_at()` pairs them. At most one lookup is
    /// recorded per site.
    fn add_argument_lookup(&mut self, lookup: &PublishedLookup) {
        let uses = &self.walk.uses[self.current_scope];
        if let Some(previous) = uses
            .len()
            .checked_sub(1)
            .and_then(|last| uses.get(UseId::new(last)))
        {
            stdext::soft_assert!(previous.range != lookup.site || previous.is_expression());
        }
        self.add_use_with_role(
            &lookup.name,
            lookup.site,
            UseKind::Function,
            UseRole::Lookup {
                possible: lookup.possible,
            },
        );
    }

    fn add_use_with_role(
        &mut self,
        name: &str,
        range: TextRange,
        kind: UseKind,
        role: UseRole,
    ) -> ScopedUseId {
        let symbol_id =
            self.walk.symbol_tables[self.current_scope].intern(name, SymbolFlags::IS_USED);
        let use_id = self.walk.uses[self.current_scope].push(Use {
            kind,
            role,
            symbol: symbol_id,
            range,
        });
        self.walk.use_def_maps[self.current_scope].ensure_symbol(symbol_id);
        self.walk.use_def_maps[self.current_scope].record_use(symbol_id, use_id);

        // A definitely bound local can still be skipped in callee position.
        if kind == UseKind::Function ||
            self.walk.use_def_maps[self.current_scope].is_may_be_unbound(symbol_id)
        {
            self.register_enclosing_snapshot(name, symbol_id, use_id, kind);
        }
        ScopedUseId {
            scope: self.current_scope,
            use_id,
        }
    }

    fn register_enclosing_snapshot(
        &mut self,
        name: &str,
        nested_symbol: SymbolId,
        use_id: UseId,
        kind: UseKind,
    ) {
        // We're looking for a parent definition for this scope's free variable
        // so start from parent
        let Some(mut current_scope) = self.scopes[self.current_scope].parent else {
            return;
        };

        // Eager vs lazy snapshot for this free variable. Eager snapshots are
        // precise, lazy ones over-approximate. For instance in:
        //
        // ```
        // x <- 1
        // local({ x })
        // x <- 2
        // ```
        //
        // The eager body in `local()` captures `x <- 1` but not `x <- 2`. If
        // the body was inside a lazy context like `function()` instead, the use
        // of `x` could run at any time and we'd fall back to the accumulated
        // union `{1, 2}`, which is an over-approximation.
        //
        // A precise enclosing snapshot requires eagerness throughout, which we
        // track with `all_eager`.
        let mut all_eager = !self.scopes[self.current_scope].kind.is_lazy();

        // Register every binding ancestor. `scope_binds_anywhere()` cannot
        // distinguish conditional bindings, and lazy ancestors can gain
        // definitions after this walk. The query applies the stopping rule to
        // this innermost-first chain once boundness is known.
        let mut chain: SmallVec<[(ScopeId, EnclosingSnapshotId); 1]> = SmallVec::new();

        loop {
            let index_only = self.walk.cursor.dead &&
                self.walk.symbol_tables[current_scope]
                    .id(name)
                    .is_some_and(|id| {
                        self.walk.use_def_maps[current_scope].has_index_only_definition(id)
                    });
            let layers = if current_scope == ScopeId::from(0) {
                self.global_layers(name, kind)
            } else {
                SmallVec::new()
            };
            if !layers.is_empty() {
                // Each use takes its own target, since the views overlaying
                // it differ from one point of a body to the next.
                let file_symbol =
                    self.walk.symbol_tables[current_scope].intern(name, SymbolFlags::empty());
                self.walk.use_def_maps[current_scope].ensure_symbol(file_symbol);
                let target =
                    self.walk.use_def_maps[current_scope].register_lazy_snapshot(file_symbol);
                self.walk.global_projections.add_target(target, layers);
                chain.push((current_scope, target));
            } else if index_only || self.scope_binds_anywhere(current_scope, name) {
                // Intern with empty flags: we just need a stable `SymbolId` for
                // the lookup key. If the symbol was found via its `IS_BOUND`
                // flag, it already exists. If found via pre-scan only, the later
                // `add_definition()` call during the full walk will set `IS_BOUND`.
                let enclosing_symbol_id =
                    self.walk.symbol_tables[current_scope].intern(name, SymbolFlags::empty());
                self.walk.use_def_maps[current_scope].ensure_symbol(enclosing_symbol_id);

                let entry = if all_eager || self.walk.cursor.dead {
                    // Eager: a fresh point-in-time snapshot per use, no dedup and
                    // no watcher. Two uses at different points in the body can
                    // capture different enclosing states (e.g. either side of a
                    // `<<-`), so they can't share.
                    let snapshot_id = self.walk.use_def_maps[current_scope]
                        .register_eager_snapshot(enclosing_symbol_id);
                    (current_scope, snapshot_id)
                } else {
                    // Lazy uses share a growing snapshot per binding ancestor.
                    // Key it by `(use scope, nested symbol, ancestor scope)`.
                    let dedup_key = (self.current_scope, nested_symbol, current_scope);

                    let snapshot_id =
                        if let Some(&snapshot_id) = self.walk.lazy_snapshots.get(&dedup_key) {
                            snapshot_id
                        } else {
                            let snapshot_id = self.walk.use_def_maps[current_scope]
                                .register_lazy_snapshot(enclosing_symbol_id);
                            self.walk.lazy_snapshots.insert(dedup_key, snapshot_id);
                            snapshot_id
                        };
                    (current_scope, snapshot_id)
                };

                chain.push(entry);
            }

            if self.scopes[current_scope].kind.is_lazy() {
                all_eager = false;
            }

            let Some(parent) = self.scopes[current_scope].parent else {
                break;
            };
            current_scope = parent;
        }

        // Omit empty chains so no entry continues to signal cross-file resolution.
        if !chain.is_empty() {
            let use_key = EnclosingSnapshotKey {
                nested_scope: self.current_scope,
                nested_use: use_id,
            };
            self.walk.enclosing_snapshots.insert(use_key, chain);
        }
    }

    /// Snapshots of the global views a lookup of `name` from the current
    /// scope passes through on its way to the file scope, innermost body
    /// first (see `GlobalProjections`).
    ///
    /// Use the innermost lazy body's view at the lookup. A value read there
    /// takes the fallback because it reaches the global frame only on paths
    /// without a local binding. The lookup may run after later writes in an
    /// outer body, so snapshots of outer views keep those writes too.
    fn global_layers(&mut self, name: &str, kind: UseKind) -> SmallVec<[usize; 1]> {
        let mut layers = SmallVec::new();
        if self.walk.global_views.is_empty() || self.walk.cursor.dead {
            return layers;
        }
        let Some(file_symbol) = self.walk.symbol_tables[ScopeId::from(0)].id(name) else {
            return layers;
        };
        let unit = self.enclosing_lazy_scope(self.current_scope);
        let bodies: SmallVec<[ScopeId; 2]> = self
            .ancestor_scope_ids(self.current_scope)
            .filter(|scope| self.walk.global_views.contains_key(scope))
            .collect();
        for body in bodies {
            let Some(view) = self.walk.global_views.get(&body) else {
                continue;
            };
            let own = Some(body) == unit;
            let value_read = own && kind == UseKind::Value;
            if let Some(id) =
                self.walk
                    .global_projections
                    .snapshot(body, view, file_symbol, value_read, !own)
            {
                layers.push(id);
            }
        }
        layers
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

/// A [`SourcedFile`] with the information the walk needs to publish its
/// exports, either directly or when replaying a helper call.
pub(super) struct EmittedFile {
    path: String,
    coverage: Option<PathCoverage>,
    /// `None` if the path didn't resolve.
    target: Option<EmittedTarget>,
}

struct EmittedTarget {
    url: Url,
    exports: EmittedExports,
    callees: FxHashMap<String, ExportFact<CalleeKind>>,
    attaches: Vec<AttachedPackage>,
}

pub(super) enum EmittedExports {
    /// A direct `source()` updates the flow as the walk adds each import.
    Direct(Vec<(String, Option<PathCoverage>)>),
    /// For a `source()` in a helper, the walk publishes definitions without
    /// changing the caller's flow. Once all definitions are available,
    /// [`SemanticIndexBuilder::replay_invocation()`] applies the writes that
    /// reach each ranked call and the helper's exit.
    Replayed(RecordedExports),
}

impl EmittedFile {
    pub(super) fn new(
        file: SourcedFile,
        exports: impl FnOnce(&Url, Vec<(String, Option<PathCoverage>)>) -> EmittedExports,
    ) -> Self {
        let target = file.target.map(|target| EmittedTarget {
            exports: exports(&target.url, target.exports),
            url: target.url,
            callees: target.callees,
            attaches: target.attaches,
        });
        Self {
            path: file.path,
            coverage: file.coverage,
            target,
        }
    }
}

impl EmittedExports {
    /// Each export's name and effect on the flow. During replay, the ID links
    /// the import definition to the write recorded by the scan.
    fn into_writes(self) -> impl Iterator<Item = (String, Write, Option<HelperWriteId>)> {
        match self {
            Self::Direct(exports) => Either::Left(
                exports
                    .into_iter()
                    .map(|(name, coverage)| (name, Write::Immediate(coverage), None)),
            ),
            Self::Replayed(exports) => Either::Right(
                exports
                    .into_writes()
                    .map(|(name, id)| (name, Write::PublishOnly, Some(id))),
            ),
        }
    }
}

/// Where [`SemanticIndexBuilder::emit_source_operation()`] records a
/// call's imports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ImportOwner {
    /// The flow of this scope.
    Scope(ScopeId),
    /// The view of the global frame of this function body (see
    /// [`SourceDestination::DeferredGlobal`]).
    BodyGlobals(ScopeId),
}

/// The IDs of a definition at block exit and of its possible counterpart
/// in the caller when Oak can't identify the block's environment.
pub(super) struct CallerExit {
    symbol: SymbolId,
    definition: DefinitionId,
    owner: ScopeId,
    owner_symbol: SymbolId,
    owner_definition: DefinitionId,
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

#[cfg(test)]
mod tests {
    use aether_parser::parse;
    use aether_parser::RParserOptions;
    use aether_syntax::RCall;
    use biome_rowan::AstNode;

    use super::SemanticIndexBuilder;
    use crate::stubs::bundled_declarations;
    use crate::NoopImportsResolver;

    #[test]
    #[should_panic(expected = "missing argument treatment")]
    fn test_missing_argument_treatment_is_not_silently_skipped() {
        let root = parse("f(x)", RParserOptions::default()).tree();
        let Some(call) = root.syntax().descendants().find_map(RCall::cast) else {
            panic!("missing call")
        };
        let mut builder = SemanticIndexBuilder::new(
            root.syntax().text_trimmed_range(),
            NoopImportsResolver::new(bundled_declarations()),
        );
        builder.walk_nse_call(&call, vec![], &[]);
    }
}
