use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RIdentifier;
use aether_syntax::RIfStatement;
use aether_syntax::RRoot;
use aether_syntax::RSyntaxNode;
use biome_rowan::AstNode;
use biome_rowan::AstNodeList;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextRange;
use biome_rowan::WalkEvent;
use oak_core::syntax_ext::AnyRSelectorExt;
use oak_core::syntax_ext::AnyRStatementExt;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RCallExt;
use oak_core::syntax_ext::RIdentifierExt;
use oak_db::stub_declaration_table;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Scope;
use oak_semantic::effects::ArgumentEffect;
use oak_semantic::effects::CallContext;
use oak_semantic::effects::CallMatch;
use oak_semantic::effects::CalleeOrigin;
use oak_semantic::effects::CalleeResolution;
use oak_semantic::effects::DeclarationTable;
use oak_semantic::effects::Placement;
use oak_semantic::effects::QuoteHole;
use oak_semantic::effects::ResolvedArgumentEffect;
use oak_semantic::effects::ScopeContext;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::ScopeKind;
use oak_semantic::semantic_index::UseId;
use oak_semantic::value::Value;
use oak_semantic::value_eval::Lookups;
use oak_semantic::value_eval::StaticValue;
use oak_semantic::Declaration;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use super::infer_definition_types;
use super::DefinitionInference;
use super::ExpressionKey;
use super::ScopeInference;
use crate::events::Event;
use crate::events::EventKind;
use crate::length::Length;
use crate::place_load::place_load;
use crate::types::AtomicKind;
use crate::types::AtomicType;
use crate::union::UnionBuilder;
use crate::Type;

/// Infers expressions in one scope or definition.
///
/// Identifier lookups use the scope containing the syntax. Child scopes,
/// including functions and NSE arguments such as `local()` bodies, are
/// inferred separately. This builder records their roots as `Unknown`
/// without entering them (see [`Self::is_nested_scope()`]).
pub(super) struct InferenceBuilder<'db> {
    db: &'db dyn Db,
    file: File,
    /// Fetched once, because each inferred call may consult it.
    declarations: &'db DeclarationTable,
    scope: Scope<'db>,
    expressions: FxHashMap<ExpressionKey, Type<'db>>,
    events: Vec<Event>,
}

impl<'db> InferenceBuilder<'db> {
    pub(super) fn infer_definition(
        db: &'db dyn Db,
        definition: Definition<'db>,
    ) -> DefinitionInference<'db> {
        let (DefinitionKind::Assignment(assignment) | DefinitionKind::SuperAssignment(assignment)) =
            definition.kind(db)
        else {
            // Place loading follows `source()` imports to their targets.
            // Other definition kinds have no inferred value.
            return DefinitionInference {
                expressions: FxHashMap::default(),
                binding: Type::Unknown,
                events: Vec::new(),
                cycle_recovery: None,
            };
        };

        let file = definition.file(db);
        let assignment = assignment.to_node(&file.syntax_tree(db));

        // `Definition::scope()` identifies the binding scope, not necessarily
        // the scope containing the syntax (`<<-` and `rlang::on_load()` can
        // bind in a parent). Use the operator's offset because an operand
        // can introduce a nested scope, such as a function.
        let offset = match assignment.operator() {
            Ok(operator) => operator.text_trimmed_range().start(),
            Err(_) => assignment.syntax().text_trimmed_range().start(),
        };
        let mut builder = Self::new(db, file, file.scope_at(db, offset));
        let (_, binding) = builder.infer_assignment(&assignment);

        DefinitionInference {
            expressions: builder.expressions,
            binding,
            events: builder.events,
            cycle_recovery: None,
        }
    }

    pub(super) fn infer_scope(db: &'db dyn Db, scope: Scope<'db>) -> ScopeInference<'db> {
        let file = scope.file(db);
        let root = file.syntax_tree(db);
        let mut builder = Self::new(db, file, scope);

        if scope.scope_id(db) == ScopeId::from(0) {
            if let Some(root) = RRoot::cast(root) {
                for statement in root.statements().iter() {
                    if let Some(expression) = statement.expression() {
                        builder.infer_expression(&expression);
                    }
                }
            }
        } else if let Some(scope_root) = scope_root(db, &root, scope) {
            match &scope_root {
                // The enclosing scope types the function itself. This scope
                // infers its parameters and body.
                AnyRExpression::RFunctionDefinition(function)
                    if scope.kind(db) == ScopeKind::Function =>
                {
                    builder.infer_children(function.syntax());
                    builder.record(&scope_root, Type::Unknown);
                },
                _ => {
                    builder.infer_expression(&scope_root);
                },
            }
        }

        ScopeInference {
            expressions: builder.expressions,
            events: builder.events,
        }
    }

    fn new(db: &'db dyn Db, file: File, scope: Scope<'db>) -> Self {
        Self {
            db,
            file,
            declarations: stub_declaration_table(db),
            scope,
            expressions: FxHashMap::default(),
            events: Vec::new(),
        }
    }

    fn infer_expression(&mut self, expression: &AnyRExpression) -> Type<'db> {
        let ty = self.infer_expression_impl(expression);
        self.record(expression, ty);
        ty
    }

    fn record(&mut self, expression: &AnyRExpression, ty: Type<'db>) {
        self.expressions.insert(ExpressionKey::new(expression), ty);
    }

    /// Call rules must infer their arguments before reading cached types.
    fn expression_type(&self, expression: &AnyRExpression) -> Type<'db> {
        self.expressions
            .get(&ExpressionKey::new(expression))
            .copied()
            .unwrap_or(Type::Unknown)
    }

    fn infer_expression_impl(&mut self, expression: &AnyRExpression) -> Type<'db> {
        if self.is_nested_scope(expression) {
            return Type::Unknown;
        }

        match expression {
            AnyRExpression::AnyRValue(
                AnyRValue::RStringValue(_) |
                AnyRValue::RIntegerValue(_) |
                AnyRValue::RDoubleValue(_),
            ) |
            AnyRExpression::RTrueExpression(_) |
            AnyRExpression::RFalseExpression(_) |
            AnyRExpression::RNullExpression(_) |
            AnyRExpression::RNaExpression(_) |
            AnyRExpression::RInfExpression(_) |
            AnyRExpression::RNanExpression(_) => self.infer_literal(expression),

            // The evaluator handles signed literals such as `-1`.
            AnyRExpression::RUnaryExpression(unary) => {
                self.infer_children(unary.syntax());
                self.infer_literal(expression)
            },

            AnyRExpression::RIdentifier(identifier) => self.infer_identifier(identifier),

            AnyRExpression::RParenthesizedExpression(parenthesized) => match parenthesized.body() {
                Ok(body) => self.infer_expression(&body),
                Err(_) => Type::Unknown,
            },

            // An empty block evaluates to `NULL`. A statement that never
            // returns makes the block never return, but later statements are
            // still inferred for hover.
            AnyRExpression::RBracedStatements(braced) => {
                let mut exits = false;
                let mut last = Type::Null;
                for statement in braced
                    .statements()
                    .iter()
                    .filter_map(|statement| statement.expression())
                {
                    last = self.infer_expression(&statement);
                    exits |= matches!(last, Type::Never);
                }
                if exits {
                    Type::Never
                } else {
                    last
                }
            },

            AnyRExpression::RIfStatement(if_statement) => self.infer_if(if_statement),

            AnyRExpression::RBinaryExpression(binary) if binary.is_assignment() => {
                self.infer_nested_assignment(binary)
            },

            AnyRExpression::RCall(call) => self.infer_call(call),

            AnyRExpression::AnyRValue(_) |
            AnyRExpression::RBinaryExpression(_) |
            AnyRExpression::RBogusExpression(_) |
            AnyRExpression::RBreakExpression(_) |
            AnyRExpression::RDotDotI(_) |
            AnyRExpression::RDots(_) |
            AnyRExpression::RExtractExpression(_) |
            AnyRExpression::RForStatement(_) |
            AnyRExpression::RFunctionDefinition(_) |
            AnyRExpression::RNamespaceExpression(_) |
            AnyRExpression::RNextExpression(_) |
            AnyRExpression::RRepeatStatement(_) |
            AnyRExpression::RSubset(_) |
            AnyRExpression::RSubset2(_) |
            AnyRExpression::RWhileStatement(_) => {
                self.infer_children(expression.syntax());
                Type::Unknown
            },
        }
    }

    fn infer_children(&mut self, node: &RSyntaxNode) {
        let mut preorder = node.preorder();
        // Skip `node` itself to avoid inferring the same expression recursively.
        preorder.next();

        while let Some(event) = preorder.next() {
            let WalkEvent::Enter(child) = event else {
                continue;
            };
            if let Some(expression) = AnyRExpression::cast(child) {
                self.infer_expression(&expression);
                preorder.skip_subtree();
            }
        }
    }

    /// Roots of child scopes belong to separate inference regions. A child
    /// can share its parent's range, as the function scope in
    /// `local(function(x) x)` shares the `local()` scope's range, so a root
    /// is recognized by the child scopes of this builder's scope rather than
    /// by comparing ranges with the scope itself.
    fn is_nested_scope(&self, expression: &AnyRExpression) -> bool {
        let range = expression.syntax().text_trimmed_range();
        child_scope_ranges(self.db, self.scope).contains(&range)
    }

    /// Reuses the scan's literal parsing and precision limits. For example,
    /// the evaluator declines `0.1234567890123456789`, so its type is `Unknown`.
    fn infer_literal(&self, expression: &AnyRExpression) -> Type<'db> {
        match self.evaluate(expression) {
            Some(value) => Type::literal(self.db, value),
            None => Type::Unknown,
        }
    }

    fn infer_identifier(&self, identifier: &RIdentifier) -> Type<'db> {
        let range = identifier.syntax().text_trimmed_range();
        // Parameter names and `for` loop variables are identifiers, but not uses.
        let Some(use_id) = use_ids(self.db, self.scope).get(&range) else {
            return Type::Unknown;
        };
        place_load(self.db, self.scope, *use_id)
    }

    /// Joins both arms, with `NULL` for a missing `else`. An arm inferred as
    /// `Never`, such as a resolved `base::stop()` call, contributes no value.
    /// A condition inferred as `Never` makes the whole statement `Never`, but
    /// the arms are still inferred for hover.
    fn infer_if(&mut self, if_statement: &RIfStatement) -> Type<'db> {
        let condition = match if_statement.condition() {
            Ok(condition) => self.infer_expression(&condition),
            Err(_) => Type::Unknown,
        };
        let consequence = match if_statement.consequence() {
            Ok(consequence) => self.infer_expression(&consequence),
            Err(_) => Type::Unknown,
        };
        let alternative = match if_statement.else_clause() {
            Some(else_clause) => match else_clause.alternative() {
                Ok(alternative) => self.infer_expression(&alternative),
                Err(_) => Type::Unknown,
            },
            None => Type::Null,
        };
        if matches!(condition, Type::Never) {
            return Type::Never;
        }
        UnionBuilder::new(self.db)
            .add(consequence)
            .add(alternative)
            .build()
    }

    /// Reuses the assignment's definition query so `x <- y <- rhs` infers
    /// `rhs` only in `y`'s query. Unindexed targets are inferred here.
    fn infer_nested_assignment(&mut self, assignment: &RBinaryExpression) -> Type<'db> {
        let Some(definition) = assignment_definitions(self.db, self.file)
            .get(&ExpressionKey::new(&AnyRExpression::RBinaryExpression(
                assignment.clone(),
            )))
            .copied()
        else {
            let (value, _) = self.infer_assignment(assignment);
            return value;
        };

        let inference = infer_definition_types(self.db, definition);
        self.expressions.extend(
            inference
                .expressions
                .iter()
                .map(|(expression, ty)| (expression.clone(), *ty)),
        );
        self.events.extend(inference.events.iter().cloned());

        match assignment_operands(assignment).1 {
            Some(value) => inference
                .expression_type(&ExpressionKey::new(&value))
                .unwrap_or(Type::Unknown),
            None => Type::Unknown,
        }
    }

    /// Returns the assignment's value type and bound type. For a plain
    /// target, both are the assigned value's type, also recorded on the
    /// target for hover. For a complex target, the bound type is `Unknown`
    /// because the replacement value does not describe the modified object.
    fn infer_assignment(&mut self, assignment: &RBinaryExpression) -> (Type<'db>, Type<'db>) {
        let (target, value) = assignment_operands(assignment);
        let value = match value {
            Some(value) => self.infer_expression(&value),
            None => Type::Unknown,
        };

        let binding = match target {
            Some(
                target @ (AnyRExpression::RIdentifier(_) |
                AnyRExpression::AnyRValue(AnyRValue::RStringValue(_))),
            ) => {
                self.record(&target, value);
                value
            },
            Some(target) => {
                self.infer_expression(&target);
                Type::Unknown
            },
            None => Type::Unknown,
        };
        (value, binding)
    }

    /// Known callees use their declared value or a type rule here.
    /// Bare names resolve through
    /// [`oak_db::SupplierReport::supplying_package()`], using the finished
    /// index rather than the scan's in-progress bindings. Other calls are
    /// `Unknown`.
    ///
    /// A bare callee name is recorded as `Unknown` rather than looked up as
    /// a value, because R skips bindings that aren't functions when it looks
    /// up a callee: after `c <- 1`, `c(2)` still calls `base::c()`.
    ///
    /// Arguments the callee quotes, such as `quote()`'s `expr`, are not code
    /// at this point, so nothing inside them is recorded except the holes
    /// that escape back to evaluation, such as `bquote()`'s `.()` contents.
    fn infer_call(&mut self, call: &RCall) -> Type<'db> {
        match call.function() {
            Ok(AnyRExpression::RIdentifier(identifier)) => {
                self.record(&AnyRExpression::RIdentifier(identifier), Type::Unknown);
            },
            Ok(function) => {
                self.infer_expression(&function);
            },
            Err(_) => {},
        }

        // R inserts the left-hand side of `|>` as the first argument, and
        // magrittr's `%>%` rewrites its right-hand side too, so the written
        // arguments don't describe the call.
        if call.is_piped() {
            for argument in call_argument_values(call) {
                self.infer_expression(&argument);
            }
            return Type::Unknown;
        }

        let callee = callee_function(self.db, self.file, self.declarations, call);
        let declaration = callee
            .as_ref()
            .and_then(|(package, name)| self.declarations.lookup(package, name));
        self.infer_arguments(call, declaration.as_deref());

        let Some((package, name)) = callee else {
            return Type::Unknown;
        };
        let value = declaration
            .as_ref()
            .is_some_and(|declaration| declaration.has_value())
            .then(|| self.evaluate(&AnyRExpression::RCall(call.clone())))
            .flatten();

        match KnownFunction::new(&package, &name) {
            Some(KnownFunction::C) => {
                let combined = match &declaration {
                    Some(declaration) => self.infer_c(call, declaration),
                    None => Type::Unknown,
                };
                match value {
                    Some(value) => Type::literal(self.db, value),
                    None => combined,
                }
            },
            Some(KnownFunction::Stop) => Type::Never,
            None => match value {
                Some(value) => Type::literal(self.db, value),
                None => Type::Unknown,
            },
        }
    }

    /// Infers the argument values of `call`, except those that the
    /// declaration's argument effects quote. Those record only their
    /// escaping holes. The arguments of a call R rejects are never
    /// evaluated, and are quoted too, as the scan treats them. A declaration
    /// without argument rules quotes nothing else, so its call is matched
    /// here only when R may reject it.
    fn infer_arguments(&mut self, call: &RCall, declaration: Option<&Declaration>) {
        let effects = declaration
            .filter(|declaration| {
                declaration.has_argument_effects() || !declaration.signature().accepts_unnamed(call)
            })
            .and_then(|declaration| self.resolve_argument_effects(call, declaration));
        let Some(effects) = effects else {
            for argument in call_argument_values(call) {
                self.infer_expression(&argument);
            }
            return;
        };

        let Ok(arguments) = call.arguments() else {
            return;
        };
        for (argument, effect) in arguments.items().iter().zip(effects) {
            let Some(value) = argument.ok().and_then(|argument| argument.value()) else {
                continue;
            };
            let Some(ResolvedArgumentEffect::Quote { holes }) = effect.effect else {
                self.infer_expression(&value);
                continue;
            };
            for hole in holes {
                let (QuoteHole::Eager(hole) | QuoteHole::Possible(hole)) = hole;
                self.infer_expression(&hole);
            }
        }
    }

    /// Resolves the callee's argument effects, as the scan does. Words that
    /// ask whether a name is bound, such as `substitute()`'s, see no
    /// bindings (see [`LazyScopeContext::is_bound()`]).
    fn resolve_argument_effects(
        &self,
        call: &RCall,
        declaration: &Declaration,
    ) -> Option<Vec<ArgumentEffect>> {
        let mut context = LazyScopeContext {
            db: self.db,
            file: self.file,
            declarations: self.declarations,
            is_global: self.scope.scope_id(self.db) == ScopeId::from(0),
            values: FxHashMap::default(),
        };
        CallMatch::new(declaration, call).argument_effects(&mut CallContext::new(&mut context))
    }

    /// Infers `c()` from argument storage, length and NA facts. The result
    /// uses the highest storage kind, sums known lengths and allows NA if any
    /// argument does. The caller prefers a constant from evaluation when
    /// there is one, but this rule still runs to record coercion events,
    /// unless it returns `Unknown` before reaching them.
    ///
    /// Arguments are matched to `declaration`, base's `c()` declaration, and
    /// a call whose arguments R may place differently is `Unknown`. The
    /// `recursive` and `use.names` options must be `TRUE` or `FALSE`, which
    /// change nothing for unnamed atomic elements.
    /// A named element is unsupported because it sets names. An argument
    /// with several storage kinds is also `Unknown`, since it would require
    /// separate result types for the alternatives. So is a call whose
    /// storage depends on which arguments are `NULL`, as in `c(y, 1L)` with
    /// `y` either `"a"` or `NULL` (see [`certain_storage()`]).
    ///
    /// For an argument with an `Unknown` union member, this rule computes on
    /// the known alternatives and adds `Unknown` to the result for the unknown
    /// alternative. For example, with `y` typed as `"a" | Unknown`,
    /// `c(y, "b")` is `character[2] | Unknown`. A bare `Unknown` argument
    /// has no known alternatives to compute on.
    fn infer_c(&mut self, call: &RCall, declaration: &Declaration) -> Type<'db> {
        let call_match = CallMatch::new(declaration, call);
        if call_match.placement() != Placement::Certain {
            return Type::Unknown;
        }
        let bound = call_match.matched();

        let mut vectors = Vec::new();
        let mut has_unknown_member = false;
        for argument in bound.arguments() {
            // An empty argument, as in `c(1, )`, is an error in R.
            let Some(value) = argument.value else {
                return Type::Unknown;
            };
            if let Some("recursive" | "use.names") = argument.formal {
                if !self.is_flag(value) {
                    return Type::Unknown;
                }
                continue;
            }
            if argument.is_named {
                return Type::Unknown;
            }
            let ty = self
                .expression_type(value)
                .without_divergent(self.db, |_| true);
            let (vector, unknown_member) = ArgumentVector::of(self.db, ty);
            has_unknown_member |= unknown_member;
            match vector {
                ArgumentVector::Never => return Type::Never,
                ArgumentVector::Unknown => return Type::Unknown,
                ArgumentVector::Null => {},
                ArgumentVector::Vector {
                    storage,
                    len,
                    na,
                    may_be_null,
                } => {
                    vectors.push(CArgument {
                        range: value.syntax().text_trimmed_range(),
                        storage,
                        len,
                        na,
                        may_be_null,
                    });
                },
            }
        }

        let known = self.combine_c_arguments(&vectors);
        if !has_unknown_member {
            return known;
        }
        UnionBuilder::new(self.db)
            .add(known)
            .add(Type::Unknown)
            .build()
    }

    /// Infers `c()` over the known argument alternatives. If the result's
    /// storage is known, records a coercion event for each argument whose
    /// storage differs from it.
    fn combine_c_arguments(&mut self, vectors: &[CArgument]) -> Type<'db> {
        if vectors.is_empty() {
            return Type::Null;
        }
        let Some(storage) = certain_storage(vectors) else {
            return Type::Unknown;
        };
        for argument in vectors {
            if argument.storage != storage {
                self.events.push(Event {
                    range: argument.range,
                    kind: EventKind::Coercion {
                        from: argument.storage,
                        to: storage,
                    },
                });
            }
        }
        let len = vectors
            .iter()
            .fold(Length::known(0), |len, argument| len + argument.len);
        let na = vectors.iter().any(|argument| argument.na);
        let vector = Type::Atomic(AtomicType::new(self.db, storage, len, na));
        // `c()` of `NULL`s is `NULL`, not an empty vector.
        if vectors.iter().all(|argument| argument.may_be_null) {
            return UnionBuilder::new(self.db)
                .add(Type::Null)
                .add(vector)
                .build();
        }
        vector
    }

    /// Whether `expression` is known to be `TRUE` or `FALSE`.
    fn is_flag(&self, expression: &AnyRExpression) -> bool {
        let Type::Literal(literal) = self
            .expression_type(expression)
            .without_divergent(self.db, |_| true)
        else {
            return false;
        };
        matches!(literal.value(self.db), Value::Logical(elements) if matches!(elements[..], [Some(_)]))
    }

    /// Evaluates `expression` with the scan's evaluator. Identifiers read the
    /// types inferred for them, so `expression`'s subexpressions must have
    /// been inferred.
    fn evaluate(&self, expression: &AnyRExpression) -> Option<Value> {
        let mut context = LazyScopeContext {
            db: self.db,
            file: self.file,
            declarations: self.declarations,
            is_global: self.scope.scope_id(self.db) == ScopeId::from(0),
            values: self.static_values(expression),
        };
        CallContext::new(&mut context).resolve_static_value(expression)
    }

    /// Collects values from identifier types that reduce to a literal or
    /// `NULL` after removing provisional `Divergent` members.
    ///
    /// The evaluator reads bindings by name, not use site. A name whose
    /// occurrences have different known values is therefore excluded. An
    /// occurrence whose type is not a literal or `NULL` is skipped without
    /// excluding the name, so the known value of another occurrence still
    /// supplies it.
    fn static_values(&self, expression: &AnyRExpression) -> FxHashMap<String, StaticValue> {
        let mut values = FxHashMap::default();
        let mut conflicting = FxHashSet::default();

        for identifier in expression
            .syntax()
            .descendants()
            .filter_map(RIdentifier::cast)
        {
            let Some(ty) = self
                .expressions
                .get(&ExpressionKey::new(&AnyRExpression::RIdentifier(
                    identifier.clone(),
                )))
            else {
                continue;
            };
            let value = match ty.without_divergent(self.db, |_| true) {
                Type::Literal(literal) => literal.value(self.db).clone(),
                Type::Null => Value::Null,
                _ => continue,
            };

            let name = identifier.name_text();
            if conflicting.contains(&name) {
                continue;
            }
            match values.get(&name) {
                Some(existing) if *existing != value => {
                    values.remove(&name);
                    conflicting.insert(name);
                },
                Some(_) => {},
                None => {
                    values.insert(name, value);
                },
            }
        }

        values
            .into_iter()
            .map(|(name, value)| (name, StaticValue::without_lookups(value)))
            .collect()
    }
}

struct LazyScopeContext<'db> {
    db: &'db dyn Db,
    file: File,
    declarations: &'db DeclarationTable,
    is_global: bool,
    values: FxHashMap<String, StaticValue>,
}

impl ScopeContext for LazyScopeContext<'_> {
    /// The type layer computes declared values and argument effects. Of
    /// those, only `substitute()`'s asks about boundness, and treating every
    /// name as unbound there leaves its whole argument quoted, which records
    /// nothing inside it.
    fn is_bound(&self, _name: &str, _inherits: bool) -> bool {
        false
    }

    fn is_global(&self) -> bool {
        self.is_global
    }

    fn resolve_callee(&mut self, call: &RCall) -> CalleeResolution {
        let origin = match call.function() {
            Ok(AnyRExpression::RIdentifier(_)) => CalleeOrigin::Import,
            Ok(AnyRExpression::RNamespaceExpression(_)) => CalleeOrigin::Qualified,
            _ => CalleeOrigin::Dynamic,
        };
        let declaration = callee_function(self.db, self.file, self.declarations, call)
            .and_then(|(package, name)| self.declarations.lookup(&package, &name));
        CalleeResolution::settled(origin, declaration)
    }

    fn static_value(&self, name: &str) -> Option<Result<&StaticValue, &Lookups>> {
        self.values.get(name).map(Ok)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KnownFunction {
    C,
    Stop,
}

impl KnownFunction {
    fn new(package: &str, name: &str) -> Option<KnownFunction> {
        match (package, name) {
            ("base", "c") => Some(KnownFunction::C),
            ("base", "stop") => Some(KnownFunction::Stop),
            _ => None,
        }
    }

    /// Whether some known function has this name, so that resolving the
    /// callee can be skipped otherwise.
    fn has_name(name: &str) -> bool {
        matches!(name, "c" | "stop")
    }
}

/// Resolves annotated or type-supported bare names through the finished
/// index. Returns `None` when a file binding supplies the name or package
/// suppliers disagree. Qualified names use the written package and function
/// without checking whether they exist.
fn callee_function(
    db: &dyn Db,
    file: File,
    declarations: &DeclarationTable,
    call: &RCall,
) -> Option<(String, String)> {
    match call.function().ok()? {
        AnyRExpression::RIdentifier(identifier) => {
            let name = identifier.name_text();
            if !declarations.annotates(&name) && !KnownFunction::has_name(&name) {
                return None;
            }
            let start = identifier.syntax().text_trimmed_range().start();
            let report = file.suppliers_at(db, start)?;
            let package = report.supplying_package(db)?.to_string();
            Some((package, name))
        },
        AnyRExpression::RNamespaceExpression(namespace) => {
            let package = namespace.left().ok()?.identifier_text()?;
            let name = namespace.right().ok()?.identifier_text()?;
            Some((package, name))
        },
        _ => None,
    }
}

/// An argument of `c()` that contributes elements in some alternative.
struct CArgument {
    range: TextRange,
    storage: AtomicKind,
    len: Length,
    na: bool,
    may_be_null: bool,
}

/// The storage of `c()`'s result, when it is the same for every subset of
/// the arguments that may be `NULL`. With a definite argument, the highest
/// storage over all arguments must be that of a definite one. Without one,
/// all arguments must share one storage.
fn certain_storage(arguments: &[CArgument]) -> Option<AtomicKind> {
    let highest = arguments.iter().map(|argument| argument.storage).max()?;
    let highest_definite = arguments
        .iter()
        .filter(|argument| !argument.may_be_null)
        .map(|argument| argument.storage)
        .max();
    let certain = match highest_definite {
        Some(definite) => definite == highest,
        None => arguments.iter().all(|argument| argument.storage == highest),
    };
    certain.then_some(highest)
}

/// What one argument of `c()` contributes.
enum ArgumentVector {
    /// The argument never produces a value, so neither does the call.
    Never,
    Unknown,
    /// Contributes no elements.
    Null,
    Vector {
        storage: AtomicKind,
        len: Length,
        na: bool,
        /// The argument is `NULL` in some alternatives.
        may_be_null: bool,
    },
}

impl ArgumentVector {
    /// The contribution of `ty`'s known alternatives, and whether `ty` is a
    /// union with an `Unknown` member, which the caller adds back to the
    /// result. A bare `Unknown` has no known alternatives, so it contributes
    /// [`ArgumentVector::Unknown`].
    fn of<'db>(db: &'db dyn Db, ty: Type<'db>) -> (ArgumentVector, bool) {
        let Type::Union(union) = ty else {
            return (Self::of_member(db, ty), false);
        };
        let mut unknown_member = false;
        let vector = union
            .elements(db)
            .iter()
            .filter(|member| {
                let unknown = matches!(member, Type::Unknown);
                unknown_member |= unknown;
                !unknown
            })
            .map(|member| Self::of_member(db, *member))
            .reduce(ArgumentVector::join)
            .unwrap_or(ArgumentVector::Never);
        (vector, unknown_member)
    }

    fn of_member<'db>(db: &'db dyn Db, ty: Type<'db>) -> ArgumentVector {
        match ty {
            Type::Never => ArgumentVector::Never,
            Type::Unknown | Type::Divergent(_) => ArgumentVector::Unknown,
            Type::Null => ArgumentVector::Null,
            Type::Atomic(atomic) => ArgumentVector::Vector {
                storage: atomic.storage(db),
                len: atomic.len(db),
                na: atomic.na(db),
                may_be_null: false,
            },
            Type::Literal(literal) => ArgumentVector::Vector {
                storage: literal.storage(db),
                len: literal.len(db),
                na: literal.na(db),
                may_be_null: false,
            },
            Type::Union(_) => match Self::of(db, ty) {
                (_, true) => ArgumentVector::Unknown,
                (vector, false) => vector,
            },
        }
    }

    /// Joins alternative contributions. `NULL` contributes a possible zero
    /// length, while differing storage kinds produce `Unknown`.
    fn join(self, other: ArgumentVector) -> ArgumentVector {
        match (self, other) {
            (ArgumentVector::Unknown, _) | (_, ArgumentVector::Unknown) => ArgumentVector::Unknown,
            (ArgumentVector::Never, other) | (other, ArgumentVector::Never) => other,
            (ArgumentVector::Null, ArgumentVector::Null) => ArgumentVector::Null,
            (
                ArgumentVector::Null,
                ArgumentVector::Vector {
                    storage, len, na, ..
                },
            ) |
            (
                ArgumentVector::Vector {
                    storage, len, na, ..
                },
                ArgumentVector::Null,
            ) => ArgumentVector::Vector {
                storage,
                len: len.join(Length::known(0)),
                na,
                may_be_null: true,
            },
            (
                ArgumentVector::Vector {
                    storage,
                    len,
                    na,
                    may_be_null,
                },
                ArgumentVector::Vector {
                    storage: other_storage,
                    len: other_len,
                    na: other_na,
                    may_be_null: other_may_be_null,
                },
            ) => {
                if storage != other_storage {
                    return ArgumentVector::Unknown;
                }
                ArgumentVector::Vector {
                    storage,
                    len: len.join(other_len),
                    na: na || other_na,
                    may_be_null: may_be_null || other_may_be_null,
                }
            },
        }
    }
}

fn assignment_operands(
    assignment: &RBinaryExpression,
) -> (Option<AnyRExpression>, Option<AnyRExpression>) {
    let (target, value) = if assignment.is_right_assignment() {
        (assignment.right(), assignment.left())
    } else {
        (assignment.left(), assignment.right())
    };
    (target.ok(), value.ok())
}

fn call_argument_values(call: &RCall) -> Vec<AnyRExpression> {
    let Ok(arguments) = call.arguments() else {
        return Vec::new();
    };
    arguments
        .items()
        .iter()
        .filter_map(|argument| argument.ok()?.value())
        .collect()
}

/// The syntax that roots a nested scope: the function definition for a
/// function scope, and the outermost expression with the scope's range for
/// an NSE argument, which can itself be a function definition, as in
/// `local(function(x) x)`.
fn scope_root(db: &dyn Db, root: &RSyntaxNode, scope: Scope) -> Option<AnyRExpression> {
    let range = scope.range(db);
    let is_function = scope.kind(db) == ScopeKind::Function;
    root.descendants()
        .filter(|node| node.text_trimmed_range() == range)
        .filter_map(AnyRExpression::cast)
        .find(|expression| {
            !is_function || matches!(expression, AnyRExpression::RFunctionDefinition(_))
        })
}

/// Maps assignment syntax to the definition query that infers it. Covers the
/// whole file because `<<-` definitions are held by an enclosing scope, not
/// necessarily the scope containing the assignment.
#[salsa::tracked(returns(ref))]
fn assignment_definitions<'db>(
    db: &'db dyn Db,
    file: File,
) -> FxHashMap<ExpressionKey, Definition<'db>> {
    file.scopes(db)
        .iter()
        .flat_map(|scope| scope.definitions(db))
        .filter_map(|definition| match definition.kind(db) {
            DefinitionKind::Assignment(assignment) |
            DefinitionKind::SuperAssignment(assignment) => {
                let assignment = assignment.clone().cast::<AnyRExpression>()?;
                Some((ExpressionKey(assignment), definition))
            },
            DefinitionKind::Parameter(_) |
            DefinitionKind::ForVariable(_) |
            DefinitionKind::Import { .. } |
            DefinitionKind::Assign { .. } |
            DefinitionKind::Replacement { .. } => None,
        })
        .collect()
}

#[salsa::tracked(returns(ref))]
fn use_ids<'db>(db: &'db dyn Db, scope: Scope<'db>) -> FxHashMap<TextRange, UseId> {
    scope
        .use_sites(db)
        .iter()
        .map(|(use_id, use_site)| (use_site.range(), use_id))
        .collect()
}

/// The ranges of the child scopes of `scope`, to tell where nested
/// inference regions start.
#[salsa::tracked(returns(ref))]
fn child_scope_ranges<'db>(db: &'db dyn Db, scope: Scope<'db>) -> FxHashSet<TextRange> {
    scope
        .child_scopes(db)
        .iter()
        .map(|child| child.range(db))
        .collect()
}
