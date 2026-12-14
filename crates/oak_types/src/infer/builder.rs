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
use oak_db::namespace_selectors;
use oak_db::stub_declaration_table;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Name;
use oak_db::PackageProjection;
use oak_db::Scope;
use oak_semantic::effects::CallContext;
use oak_semantic::effects::CallMatch;
use oak_semantic::effects::CalleeOrigin;
use oak_semantic::effects::CalleeResolution;
use oak_semantic::effects::DeclarationTable;
use oak_semantic::effects::Placement;
use oak_semantic::effects::ScopeContext;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::ScopeKind;
use oak_semantic::semantic_index::UseId;
use oak_semantic::semantic_index::UseKind;
use oak_semantic::value::Value;
use oak_semantic::value_eval::Lookups;
use oak_semantic::value_eval::StaticValue;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use super::infer_definition_types;
use super::DefinitionInference;
use super::ExpressionKey;
use super::ScopeInference;
use crate::events::Event;
use crate::events::EventKind;
use crate::length::Length;
use crate::place_load::callee_type;
use crate::place_load::package_value_type;
use crate::place_load::place_load;
use crate::types::AtomicKind;
use crate::types::AtomicType;
use crate::union::UnionBuilder;
use crate::Type;

/// Infers expressions in one scope or definition.
///
/// Identifier lookups use the scope containing the syntax. Child scopes,
/// including functions and NSE arguments such as `local()` bodies, are
/// inferred separately. A function's identity gives the literal its type
/// without inferring the body.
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
        let kind = definition.kind(db);
        let (DefinitionKind::Assignment(assignment) | DefinitionKind::SuperAssignment(assignment)) =
            kind
        else {
            // `assign()` can bind a literal without an assignment expression.
            // Place loading follows `source()` imports to their targets.
            let binding = match kind {
                DefinitionKind::Assign { value: Some(_), .. } => definition
                    .function(db)
                    .map_or(Type::Unknown, Type::Function),
                _ => Type::Unknown,
            };
            return DefinitionInference {
                expressions: FxHashMap::default(),
                binding,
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
                // Hover on `function` reaches the body scope, so record the
                // literal here as well as in the enclosing scope.
                AnyRExpression::RFunctionDefinition(function)
                    if scope.kind(db) == ScopeKind::Function =>
                {
                    builder.infer_children(function.syntax());
                    builder.record(&scope_root, builder.function_type(scope.scope_id(db)));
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
        let range = expression.syntax().text_trimmed_range();
        if let Some(child) = child_scopes(self.db, self.scope).get(&range) {
            return self.function_type(*child);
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

            AnyRExpression::RIdentifier(_) => self.infer_use(range).unwrap_or(Type::Unknown),

            AnyRExpression::RNamespaceExpression(namespace) => {
                let Some((package, name, visibility)) = namespace_selectors(namespace) else {
                    return Type::Unknown;
                };
                let (_, source) = self.file.resolve_qualified_name(
                    self.db,
                    Name::new(self.db, package.as_str()),
                    Name::new(self.db, name.as_str()),
                    visibility,
                    PackageProjection::Analysis,
                );
                package_value_type(self.db, &source)
            },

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

            // A literal without an indexed scope has no identity. Its body
            // never belongs to the enclosing scope.
            AnyRExpression::RFunctionDefinition(_) => Type::Unknown,

            AnyRExpression::AnyRValue(_) |
            AnyRExpression::RBinaryExpression(_) |
            AnyRExpression::RBogusExpression(_) |
            AnyRExpression::RBreakExpression(_) |
            AnyRExpression::RDotDotI(_) |
            AnyRExpression::RDots(_) |
            AnyRExpression::RExtractExpression(_) |
            AnyRExpression::RForStatement(_) |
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

    fn function_type(&self, scope: ScopeId) -> Type<'db> {
        self.file
            .function(self.db, scope)
            .map_or(Type::Unknown, Type::Function)
    }

    /// Reuses the scan's literal parsing and precision limits. For example,
    /// the evaluator declines `0.1234567890123456789`, so its type is `Unknown`.
    fn infer_literal(&self, expression: &AnyRExpression) -> Type<'db> {
        let mut context = self.value_context(expression.syntax());
        match CallContext::new(&mut context).resolve_static_value(expression) {
            Some(value) => Type::literal(self.db, value),
            None => Type::Unknown,
        }
    }

    fn infer_use(&self, range: TextRange) -> Option<Type<'db>> {
        // Parameter names and `for` loop variables are identifiers, but not uses.
        let &use_id = use_ids(self.db, self.scope).get(&range)?;
        Some(place_load(self.db, self.scope, use_id))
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

    /// Use a package candidate's declared value or type rule. A bare name
    /// may also resolve in an unidentified environment. That alternative
    /// contributes `Unknown`, even when the package function never returns.
    ///
    /// Infer the head as an expression. A direct string head names a use
    /// rather than evaluating to the string. The rule for the call's result
    /// still reads the package supplier through `callee_function()`.
    ///
    /// The index selects the expressions to infer inside arguments, even
    /// when the call itself has no known result (for example, in a pipe).
    fn infer_call(&mut self, call: &RCall) -> Type<'db> {
        if let Ok(function) = call.function() {
            let range = function.syntax().text_trimmed_range();
            if let Some(&head) = use_ids(self.db, self.scope).get(&range) {
                self.record(&function, callee_type(self.db, self.scope, head));
            } else {
                self.infer_expression(&function);
            }
        }

        self.infer_arguments(call);

        // R inserts the left-hand side of `|>` as the first argument, and
        // magrittr's `%>%` rewrites its right-hand side too, so the written
        // arguments don't describe the call.
        if call.is_piped() {
            return Type::Unknown;
        }

        let Some(callee) = callee_function(self.db, self.file, self.declarations, call) else {
            return Type::Unknown;
        };
        let result = self.infer_package_call(call, &callee);
        if callee.may_be_shadowed {
            UnionBuilder::new(self.db)
                .add(Type::Unknown)
                .add(result)
                .build()
        } else {
            result
        }
    }

    fn infer_package_call(&mut self, call: &RCall, callee: &PackageCallee) -> Type<'db> {
        let known = KnownFunction::new(&callee.package, &callee.name);
        if known == Some(KnownFunction::Stop) {
            return Type::Never;
        }
        let Some(declaration) = self
            .declarations
            .lookup_declaration(&callee.package, &callee.name)
        else {
            return Type::Unknown;
        };
        let matched = CallMatch::new(declaration, call);
        if matched.returns_environment() {
            return Type::Environment;
        }

        // An uncertain candidate contributes a result type but cannot
        // establish that a coercion takes place.
        let result = if known == Some(KnownFunction::C) {
            self.infer_c(&matched, !callee.may_be_shadowed)
        } else {
            Type::Unknown
        };
        if !declaration.has_value() {
            return result;
        }
        let mut context = self.value_context(call.syntax());
        match matched.value(&mut CallContext::new(&mut context)) {
            Some(value) => Type::literal(self.db, value),
            None => result,
        }
    }

    /// Infer ordinary arguments in full. For a capture, infer only the holes
    /// the walk visited. A hole can be the whole argument (`substitute(x)`),
    /// so infer it directly without checking for capture again.
    fn infer_arguments(&mut self, call: &RCall) {
        let Ok(arguments) = call.arguments() else {
            return;
        };
        for argument in arguments.items().iter().flatten() {
            let Some(value) = argument.value() else {
                continue;
            };
            let Some(holes) = self.scope.captured_holes(self.db, &value) else {
                self.infer_expression(&value);
                continue;
            };
            for hole in holes {
                self.infer_expression(&hole);
            }
        }
    }

    /// Infers `c()` from argument storage, length and NA facts. The result
    /// uses the highest storage kind, sums known lengths and allows NA if any
    /// argument does. The caller prefers a constant from evaluation when
    /// there is one, but this rule still runs to record coercion events
    /// when the callee and the resulting storage are certain.
    ///
    /// Arguments are matched to base's `c()` declaration, and
    /// a call whose arguments R may place differently is `Unknown`. The
    /// `recursive` and `use.names` options must be `TRUE` or `FALSE`, which
    /// change nothing for unnamed atomic elements.
    /// A named element is unsupported because it sets names. An argument
    /// with several storage kinds is also `Unknown`, since it would require
    /// separate result types for the alternatives. So is a call whose
    /// storage depends on which arguments are `NULL`, as in `c(y, 1L)` with
    /// `y` either `"a"` or `NULL` (see [`certain_storage()`]).
    ///
    /// A function or `Unknown` alternative contributes `Unknown` to the
    /// result without hiding the vector alternatives. For example, with
    /// `y` typed as `"a" | function()`, `c(y, "b")` is `character[2] | Unknown`.
    fn infer_c(&mut self, call_match: &CallMatch, record_coercions: bool) -> Type<'db> {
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

        let known = self.combine_c_arguments(&vectors, record_coercions);
        if !has_unknown_member {
            return known;
        }
        UnionBuilder::new(self.db)
            .add(known)
            .add(Type::Unknown)
            .build()
    }

    /// Infers `c()` over the known argument alternatives.
    fn combine_c_arguments(&mut self, vectors: &[CArgument], record_coercions: bool) -> Type<'db> {
        if vectors.is_empty() {
            return Type::Null;
        }
        let Some(storage) = certain_storage(vectors) else {
            return Type::Unknown;
        };
        for argument in vectors {
            if record_coercions && argument.storage != storage {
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

    /// The evaluator reads identifier types, so infer subexpressions first.
    fn value_context(&self, expression: &RSyntaxNode) -> LazyScopeContext<'db> {
        LazyScopeContext {
            db: self.db,
            file: self.file,
            declarations: self.declarations,
            values: self.static_values(expression),
        }
    }

    /// Collects values from identifier types that reduce to a literal or
    /// `NULL` after removing provisional `Divergent` members.
    ///
    /// The evaluator reads bindings by name, not use site. A name whose
    /// occurrences have different known values is therefore excluded. An
    /// occurrence whose type is not a literal or `NULL` is skipped without
    /// excluding the name, so the known value of another occurrence still
    /// supplies it.
    fn static_values(&self, expression: &RSyntaxNode) -> FxHashMap<String, StaticValue> {
        let mut values = FxHashMap::default();
        let mut conflicting = FxHashSet::default();

        for identifier in expression.descendants().filter_map(RIdentifier::cast) {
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
    values: FxHashMap<String, StaticValue>,
}

impl ScopeContext for LazyScopeContext<'_> {
    // Literal evaluation and `Combine` consult neither frame property.
    fn is_bound(&self, _name: &str, _inherits: bool) -> bool {
        false
    }

    fn is_global(&self) -> bool {
        stdext::debug_panic!("value evaluation cannot inspect the caller frame");
        false
    }

    fn resolve_callee(&mut self, call: &RCall) -> CalleeResolution {
        let origin = match call.function() {
            Ok(AnyRExpression::RIdentifier(_)) => CalleeOrigin::Import,
            Ok(AnyRExpression::RNamespaceExpression(_)) => CalleeOrigin::Qualified,
            _ => CalleeOrigin::Dynamic,
        };
        let declaration = callee_function(self.db, self.file, self.declarations, call)
            // A nested call can supply an exact argument value only when
            // the package function is the sole candidate.
            .filter(|callee| !callee.may_be_shadowed)
            .and_then(|callee| self.declarations.lookup(&callee.package, &callee.name));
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

struct PackageCallee {
    package: String,
    name: String,
    may_be_shadowed: bool,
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
) -> Option<PackageCallee> {
    match call.function().ok()? {
        AnyRExpression::RIdentifier(identifier) => {
            let name = identifier.name_text();
            if !declarations.annotates(&name) &&
                !declarations.declares_environment(&name) &&
                !KnownFunction::has_name(&name)
            {
                return None;
            }
            let start = identifier.syntax().text_trimmed_range().start();
            let report = file.suppliers_at(db, start)?;
            let supplier = report.supplying_package_with_shadowing(db)?;
            Some(PackageCallee {
                package: supplier.package.to_string(),
                name,
                may_be_shadowed: supplier.may_be_shadowed,
            })
        },
        AnyRExpression::RNamespaceExpression(namespace) => {
            let package = namespace.left().ok()?.identifier_text()?;
            let name = namespace.right().ok()?.identifier_text()?;
            Some(PackageCallee {
                package,
                name,
                may_be_shadowed: false,
            })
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
    /// The vector alternatives and whether the caller must add `Unknown`
    /// for a function or unknown alternative. With no vector alternatives
    /// the result is unknown, not `Never`.
    fn of<'db>(db: &'db dyn Db, ty: Type<'db>) -> (ArgumentVector, bool) {
        let Type::Union(union) = ty else {
            return (Self::of_member(db, ty), false);
        };
        let mut unknown_member = false;
        let vector = union
            .elements(db)
            .iter()
            .filter(|member| {
                let unknown = matches!(
                    member,
                    Type::Unknown | Type::Function(_) | Type::Environment
                );
                unknown_member |= unknown;
                !unknown
            })
            .map(|member| Self::of_member(db, *member))
            .reduce(ArgumentVector::join)
            .unwrap_or(ArgumentVector::Unknown);
        (vector, unknown_member)
    }

    fn of_member<'db>(db: &'db dyn Db, ty: Type<'db>) -> ArgumentVector {
        match ty {
            Type::Never => ArgumentVector::Never,
            Type::Unknown | Type::Divergent(_) | Type::Function(_) | Type::Environment => {
                ArgumentVector::Unknown
            },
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

/// Map each source range to a use for looking up its type, not for
/// identifying the occurrence. Calls can share a lookup across separate
/// definition queries without sharing their expression ranges.
#[salsa::tracked(returns(ref))]
pub(crate) fn use_ids<'db>(db: &'db dyn Db, scope: Scope<'db>) -> FxHashMap<TextRange, UseId> {
    // A representative use is a safe query key only while all the walk's
    // inputs agree. In particular, a name alone is not a snapshot.
    let mut heads = FxHashMap::default();
    scope
        .use_sites(db)
        .iter()
        .map(|(id, site)| {
            let lookup = match site.kind() {
                UseKind::Value => id,
                UseKind::Callee => {
                    let head = heads.entry(site.symbol()).or_insert(id);
                    if *head != id && !scope.same_lookup(db, *head, id) {
                        *head = id;
                    }
                    *head
                },
            };
            (site.range(), lookup)
        })
        .collect()
}

/// Maps each direct child's root expression range to its scope ID.
/// Descendants can share that range, as the function and `local()` scopes
/// do in `local(function(x) x)`.
#[salsa::tracked(returns(ref))]
fn child_scopes<'db>(db: &'db dyn Db, scope: Scope<'db>) -> FxHashMap<TextRange, ScopeId> {
    scope
        .child_scopes(db)
        .iter()
        .map(|child| (child.range(db), child.scope_id(db)))
        .collect()
}
