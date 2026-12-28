//! Definition queries infer bindings for identifier lookups. Scope queries
//! infer expressions for hover and the type printer.
//!
//! [`infer_definition_types()`] follows reaching definitions across scopes
//! and `source()` imports without requesting whole-scope inference. Scope
//! inference delegates assignments to these same definition queries.
//!
//! In `x <- y <- rhs`, the index records one definition per assignment node.
//! Inferring `x` requests `y`'s definition query, so `rhs` is inferred there
//! and its expression types are reused for `x`.
//!
//! Both queries key expression types by `AstPtr`. Definition queries in a
//! cycle start from `Divergent` and iterate to a fixpoint.

use aether_syntax::AnyRExpression;
use biome_rowan::AstPtr;
use oak_db::Db;
use oak_db::Definition;
use oak_db::Scope;
use rustc_hash::FxHashMap;

use crate::events::Event;
use crate::types::DivergentType;
use crate::types::RecursivelyDefined;
use crate::union::UnionBuilder;
use crate::Type;

mod builder;

pub(crate) use builder::indexed_head_type;
pub(crate) use builder::qualified_type;
#[cfg(test)]
pub(crate) use builder::use_ids;
use builder::InferenceBuilder;

/// A binding or place type that still changes at this iteration becomes
/// `Unknown`, before Salsa reaches its own iteration limit.
const MAX_CYCLE_ITERATIONS: u32 = 16;

/// The types of one binding and of the expressions of its right-hand side.
///
/// Reads [`Definition::kind()`], which is `no_eq`, so this reruns after every
/// edit of the file. Callers depend on the whole result, including expression
/// types and events, even when they only read the binding type.
#[salsa::tracked(
    returns(ref),
    cycle_initial = definition_cycle_initial,
    cycle_fn = definition_cycle_recover
)]
pub(crate) fn infer_definition_types<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> DefinitionInference<'db> {
    InferenceBuilder::infer_definition(db, definition)
}

fn definition_cycle_initial<'db>(
    _db: &'db dyn Db,
    id: salsa::Id,
    _definition: Definition<'db>,
) -> DefinitionInference<'db> {
    DefinitionInference::cycle_initial(Type::divergent(id))
}

fn definition_cycle_recover<'db>(
    db: &'db dyn Db,
    cycle: &salsa::Cycle,
    previous: &DefinitionInference<'db>,
    inference: DefinitionInference<'db>,
    _definition: Definition<'db>,
) -> DefinitionInference<'db> {
    inference.cycle_normalized(db, previous, cycle)
}

/// The types of every expression of `scope`, except inside nested scopes.
///
/// Inference queries do not call this query, so it is never part of a
/// cycle. Only definition queries, `callee_type()`, `end_of_file_place()` and
/// `source_call_place()` participate in inference cycles.
#[salsa::tracked(returns(ref))]
pub(crate) fn infer_scope_types<'db>(db: &'db dyn Db, scope: Scope<'db>) -> ScopeInference<'db> {
    InferenceBuilder::infer_scope(db, scope)
}

/// A syntax-node key for an expression within one file's inference results.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::SalsaValue)]
pub(crate) struct ExpressionKey(AstPtr<AnyRExpression>);

impl ExpressionKey {
    pub(crate) fn new(expression: &AnyRExpression) -> Self {
        Self(AstPtr::new(expression))
    }
}

#[derive(Debug, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct ScopeInference<'db> {
    expressions: FxHashMap<ExpressionKey, Type<'db>>,
    events: Vec<Event>,
}

impl<'db> ScopeInference<'db> {
    /// Looks up a recorded expression type. A function literal has its own
    /// type here, but its body is inferred in the function's scope.
    pub(crate) fn expression_type(&self, expression: &ExpressionKey) -> Option<Type<'db>> {
        self.expressions.get(expression).copied()
    }

    #[cfg(test)]
    pub(crate) fn events(&self) -> &[Event] {
        &self.events
    }
}

#[derive(Debug, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct DefinitionInference<'db> {
    expressions: FxHashMap<ExpressionKey, Type<'db>>,
    /// `Unknown` for parameters, loop variables and replacement writes.
    /// For `assign()` and write-only binding operators such as `:=`, only
    /// a function literal identifies a known value. A read-write operator
    /// such as `%<>%` binds an unknown result.
    /// `Import` definitions also carry `Unknown` here. Place loading follows
    /// their targets instead.
    binding: Type<'db>,
    events: Vec<Event>,
    /// The type of every expression while this is a cycle's initial value.
    cycle_recovery: Option<Type<'db>>,
}

impl<'db> DefinitionInference<'db> {
    fn cycle_initial(divergent: Type<'db>) -> Self {
        Self {
            expressions: FxHashMap::default(),
            binding: divergent,
            events: Vec::new(),
            cycle_recovery: Some(divergent),
        }
    }

    pub(crate) fn binding(&self) -> Type<'db> {
        self.binding
    }

    pub(crate) fn expression_type(&self, expression: &ExpressionKey) -> Option<Type<'db>> {
        self.expressions
            .get(expression)
            .copied()
            .or(self.cycle_recovery)
    }

    /// Removes placeholders for the cycle heads and joins the binding with
    /// its previous result (see [`cycle_normalized_type()`]).
    ///
    /// Expression types are recomputed from provisional bindings rather than
    /// joined with their previous results.
    fn cycle_normalized(
        mut self,
        db: &'db dyn Db,
        previous: &DefinitionInference<'db>,
        cycle: &salsa::Cycle,
    ) -> Self {
        self.binding = cycle_normalized_type(db, previous.binding, self.binding, cycle);
        for ty in self.expressions.values_mut() {
            *ty = ty.without_divergent(db, |divergent| is_cycle_head(cycle, divergent));
        }
        self
    }
}

/// Joins a cycle participant's type with its previous result, without the
/// placeholders for the cycle heads, so that it only grows. Recursive
/// literals use the lower union cap to limit growth during iteration. A type
/// that still changes at [`MAX_CYCLE_ITERATIONS`] becomes `Unknown`, before
/// Salsa reaches its own iteration limit.
pub(crate) fn cycle_normalized_type<'db>(
    db: &'db dyn Db,
    previous: Type<'db>,
    current: Type<'db>,
    cycle: &salsa::Cycle,
) -> Type<'db> {
    let is_head = |divergent| is_cycle_head(cycle, divergent);
    let ty = UnionBuilder::new(db)
        .cycle_recovery(true)
        .recursively_defined(RecursivelyDefined::Yes)
        .add(previous.without_divergent(db, is_head))
        .add(current.without_divergent(db, is_head))
        .build();
    if cycle.iteration() >= MAX_CYCLE_ITERATIONS && ty != previous {
        return Type::Unknown;
    }
    ty
}

fn is_cycle_head(cycle: &salsa::Cycle, divergent: DivergentType) -> bool {
    cycle
        .head_ids()
        .any(|id| Type::Divergent(divergent) == Type::divergent(id))
}
