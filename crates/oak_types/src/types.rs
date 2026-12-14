use oak_db::Db;
use oak_db::FunctionId;
use oak_semantic::declaration::AtomicKind as DeclaredKind;
use oak_semantic::value::Value;

use crate::length::Length;
use crate::union::UnionBuilder;
use crate::union::UnionType;

/// Longer values widen on construction to bound the size of interned literals.
const MAX_LITERAL_LENGTH: usize = 256;

/// The type of an R expression.
///
/// Payloads are interned, so types are `Copy` and compare by interned
/// identity. Derived equality is structural, not semantic: unions with the
/// same members in a different order, or that differ only in their
/// recursive-definition flag, are unequal although they contain the same
/// values. Construction is restricted to this crate's inference and
/// normalization rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, salsa::SalsaValue)]
pub enum Type<'db> {
    /// Statically unknown. Never produces a diagnostic by itself. Contains
    /// every type, but does not absorb other union members. A union such as
    /// `"a" | Unknown` retains its known alternatives.
    Unknown,
    /// No value, as in unreachable code. The identity of a union.
    Never,
    /// A placeholder for a query's own result inside a query cycle.
    Divergent(DivergentType),
    Null,
    /// An environment, without a particular frame identity.
    Environment,
    /// A vector of one storage kind whose contents are unknown.
    Atomic(AtomicType<'db>),
    /// Exactly one known value, including computed values such as `c(1, 2)`
    /// or `paste0("a", "b")`. A literal can contain multiple elements
    /// because R has vectors rather than scalars.
    Literal(LiteralType<'db>),
    /// A function identified by its literal, not by its name or signature.
    Function(FunctionId<'db>),
    Union(UnionType<'db>),
}

impl<'db> Type<'db> {
    /// The initial placeholder for the query identified by `id` in a cycle.
    pub(crate) fn divergent(id: salsa::Id) -> Type<'db> {
        Type::Divergent(DivergentType { id })
    }

    /// Removes selected `Divergent` placeholders. A selected placeholder
    /// alone becomes `Never`, and a union loses the selected members.
    ///
    /// Cycle recovery removes placeholders for cycle heads whose results the
    /// iteration replaces. Operand inference removes all placeholders,
    /// treating them as no value yet. Rules used in fixpoint iteration must
    /// preserve containment when their operands widen.
    pub(crate) fn without_divergent(
        self,
        db: &'db dyn Db,
        is_removed: impl Fn(DivergentType) -> bool,
    ) -> Type<'db> {
        match self {
            Type::Divergent(divergent) if is_removed(divergent) => Type::Never,
            Type::Union(union) => {
                let is_removed_member = |member: &Type<'db>| matches!(member, Type::Divergent(divergent) if is_removed(*divergent));
                if !union.elements(db).iter().any(is_removed_member) {
                    return self;
                }
                union
                    .elements(db)
                    .iter()
                    .filter(|member| !is_removed_member(member))
                    .fold(
                        UnionBuilder::new(db).recursively_defined(union.recursively_defined(db)),
                        |builder, member| builder.add(*member),
                    )
                    .build()
            },
            Type::Unknown |
            Type::Never |
            Type::Divergent(_) |
            Type::Null |
            Type::Environment |
            Type::Atomic(_) |
            Type::Literal(_) |
            Type::Function(_) => self,
        }
    }

    /// The type of exactly `value`. `NULL` is [`Type::Null`], and a value
    /// longer than [`MAX_LITERAL_LENGTH`] widens to its `Atomic` type.
    pub(crate) fn literal(db: &'db dyn Db, value: Value) -> Type<'db> {
        let Some(facts) = VectorFacts::of(&value) else {
            return Type::Null;
        };
        if facts.len > MAX_LITERAL_LENGTH {
            return Type::Atomic(facts.widen(db));
        }
        Type::Literal(LiteralType(LiteralTypeData::new(
            db,
            value,
            RecursivelyDefined::No,
        )))
    }

    /// The exact value of this type, if it represents a single constant.
    pub(crate) fn as_constant(self, db: &'db dyn Db) -> Option<&'db Value> {
        match self {
            Type::Literal(literal) => Some(literal.value(db)),
            Type::Null => Some(&Value::Null),
            _ => None,
        }
    }

    /// Whether every value of `other` is a value of `self`.
    ///
    /// A `true` result proves containment. A `false` result can miss cases
    /// where several union members cover a type together. For example,
    /// `TRUE | FALSE` covers an NA-free `logical[1]`, but neither member
    /// alone does.
    ///
    /// A literal never contains an `Atomic` type, even an empty one of the
    /// same storage: the literal has no attributes, while `Atomic` leaves
    /// attributes other than `class` and `dim` unspecified.
    ///
    /// `Unknown` and any union with an `Unknown` member contain every type.
    /// This does not imply absorption during union construction, which only
    /// checks containment by `Atomic` members.
    pub fn contains(self, db: &'db dyn Db, other: Type<'db>) -> bool {
        if self == other {
            return true;
        }
        match (self, other) {
            (_, Type::Never) | (Type::Unknown, _) => true,
            (Type::Union(union), _) if union.elements(db).contains(&Type::Unknown) => true,
            (_, Type::Union(union)) => union
                .elements(db)
                .iter()
                .all(|member| self.contains(db, *member)),
            (Type::Union(union), _) => union
                .elements(db)
                .iter()
                .any(|member| member.contains(db, other)),
            (Type::Atomic(atomic), Type::Atomic(other)) => atomic.contains_atomic(db, other),
            (Type::Atomic(atomic), Type::Literal(literal)) => atomic.contains_literal(db, literal),
            (Type::Literal(literal), Type::Literal(other)) => literal.value(db) == other.value(db),
            (
                Type::Never |
                Type::Divergent(_) |
                Type::Null |
                Type::Atomic(_) |
                Type::Literal(_) |
                Type::Function(_) |
                Type::Environment,
                Type::Unknown |
                Type::Divergent(_) |
                Type::Null |
                Type::Atomic(_) |
                Type::Literal(_) |
                Type::Function(_) |
                Type::Environment,
            ) => false,
        }
    }

    /// Checks [`Self::contains()`] against the type constructed from `value`.
    /// The agreement test uses this to check inferred types against values
    /// known by the scan.
    pub fn contains_value(self, db: &'db dyn Db, value: &Value) -> bool {
        self.contains(db, Type::literal(db, value.clone()))
    }

    /// Replaces literals by their `Atomic` types, keeping their storage,
    /// length and NA facts. Other types are unchanged.
    pub fn widen(self, db: &'db dyn Db) -> Type<'db> {
        match self {
            Type::Literal(literal) => Type::Atomic(literal.widen(db)),
            Type::Union(union) => union
                .elements(db)
                .iter()
                .fold(
                    UnionBuilder::new(db).recursively_defined(union.recursively_defined(db)),
                    |builder, member| builder.add(member.widen(db)),
                )
                .build(),
            Type::Unknown |
            Type::Never |
            Type::Divergent(_) |
            Type::Null |
            Type::Environment |
            Type::Atomic(_) |
            Type::Function(_) => self,
        }
    }
}

/// The storage kind of an atomic vector, R's `typeof()`.
///
/// Ordered by `c()`'s coercion rules. Combining atomic vectors uses the
/// greatest storage kind among the inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AtomicKind {
    Raw,
    Logical,
    Integer,
    Double,
    Complex,
    Character,
}

impl From<DeclaredKind> for AtomicKind {
    fn from(kind: DeclaredKind) -> Self {
        match kind {
            DeclaredKind::Raw => Self::Raw,
            DeclaredKind::Logical => Self::Logical,
            DeclaredKind::Integer => Self::Integer,
            DeclaredKind::Double => Self::Double,
            DeclaredKind::Complex => Self::Complex,
            DeclaredKind::Character => Self::Character,
        }
    }
}

/// A vector of one storage kind with unknown contents, no `class` or `dim`,
/// and unspecified other attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, salsa::SalsaValue)]
pub struct AtomicType<'db>(AtomicTypeData<'db>);

#[salsa::interned(debug)]
struct AtomicTypeData<'db> {
    #[returns(copy)]
    storage: AtomicKind,
    #[returns(copy)]
    len: Length,
    #[returns(copy)]
    na: bool,
}

impl<'db> AtomicType<'db> {
    pub(crate) fn new(db: &'db dyn Db, storage: AtomicKind, len: Length, na: bool) -> Self {
        AtomicType(AtomicTypeData::new(db, storage, len, na))
    }

    pub fn storage(self, db: &'db dyn Db) -> AtomicKind {
        self.0.storage(db)
    }

    pub fn len(self, db: &'db dyn Db) -> Length {
        self.0.len(db)
    }

    /// Whether `is.na()` may be `TRUE` for some element, which includes `NaN`
    /// in a double vector. `false` is a proof that it isn't.
    pub fn na(self, db: &'db dyn Db) -> bool {
        self.0.na(db)
    }

    fn contains_atomic(self, db: &'db dyn Db, other: AtomicType<'db>) -> bool {
        self.storage(db) == other.storage(db) &&
            self.len(db).includes(other.len(db)) &&
            (self.na(db) || !other.na(db))
    }

    pub(crate) fn contains_literal(self, db: &'db dyn Db, literal: LiteralType<'db>) -> bool {
        self.storage(db) == literal.storage(db) &&
            self.len(db).includes(literal.len(db)) &&
            (self.na(db) || !literal.na(db))
    }
}

/// The type of exactly one value.
///
/// Its storage, length and NA flag are computed from the value, so a literal
/// can't disagree with its own value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, salsa::SalsaValue)]
pub struct LiteralType<'db>(LiteralTypeData<'db>);

/// `value` is never `NULL`, which is [`Type::Null`].
#[salsa::interned(debug)]
struct LiteralTypeData<'db> {
    #[returns(ref)]
    value: Value,
    #[returns(copy)]
    recursively_defined: RecursivelyDefined,
}

impl<'db> LiteralType<'db> {
    pub fn value(self, db: &'db dyn Db) -> &'db Value {
        self.0.value(db)
    }

    pub fn storage(self, db: &'db dyn Db) -> AtomicKind {
        self.facts(db).storage
    }

    pub fn len(self, db: &'db dyn Db) -> Length {
        Length::known(self.facts(db).len)
    }

    /// Whether `is.na()` is `TRUE` for some element: an NA element, or `NaN`
    /// in a double vector.
    pub fn na(self, db: &'db dyn Db) -> bool {
        self.facts(db).na
    }

    pub(crate) fn recursively_defined(self, db: &'db dyn Db) -> RecursivelyDefined {
        self.0.recursively_defined(db)
    }

    pub(crate) fn with_recursively_defined(
        self,
        db: &'db dyn Db,
        recursively_defined: RecursivelyDefined,
    ) -> Self {
        if self.recursively_defined(db) == recursively_defined {
            return self;
        }
        LiteralType(LiteralTypeData::new(
            db,
            self.value(db).clone(),
            recursively_defined,
        ))
    }

    pub(crate) fn widen(self, db: &'db dyn Db) -> AtomicType<'db> {
        self.facts(db).widen(db)
    }

    fn facts(self, db: &'db dyn Db) -> VectorFacts {
        match VectorFacts::of(self.value(db)) {
            Some(facts) => facts,
            None => panic!("`Type::literal()` never builds a `NULL` literal"),
        }
    }
}

/// The facts an `Atomic` type keeps about a value.
struct VectorFacts {
    storage: AtomicKind,
    len: usize,
    na: bool,
}

impl VectorFacts {
    /// `None` for `NULL`.
    fn of(value: &Value) -> Option<VectorFacts> {
        let (storage, len, na) = match value {
            Value::Null => return None,
            Value::Logical(elements) => (AtomicKind::Logical, elements.len(), has_na(elements)),
            Value::Integer(elements) => (AtomicKind::Integer, elements.len(), has_na(elements)),
            Value::Double(elements) => (
                AtomicKind::Double,
                elements.len(),
                elements
                    .iter()
                    .any(|element| element.is_none_or(|element| element.get().is_nan())),
            ),
            Value::Character(elements) => (AtomicKind::Character, elements.len(), has_na(elements)),
        };
        Some(VectorFacts { storage, len, na })
    }

    fn widen<'db>(&self, db: &'db dyn Db) -> AtomicType<'db> {
        AtomicType::new(db, self.storage, Length::known(self.len), self.na)
    }
}

fn has_na<T>(elements: &[Option<T>]) -> bool {
    elements.iter().any(Option::is_none)
}

/// A placeholder for the result of the query identified by `id` while that
/// query is in a cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DivergentType {
    id: salsa::Id,
}

/// Marks literals and unions derived from a cycle's provisional results.
/// [`UnionBuilder`] applies a lower literal cap to them during cycle recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RecursivelyDefined {
    Yes,
    No,
}

impl RecursivelyDefined {
    pub(crate) fn is_yes(self) -> bool {
        matches!(self, RecursivelyDefined::Yes)
    }

    pub(crate) fn or(self, other: RecursivelyDefined) -> RecursivelyDefined {
        match (self, other) {
            (RecursivelyDefined::Yes, _) | (_, RecursivelyDefined::Yes) => RecursivelyDefined::Yes,
            (RecursivelyDefined::No, RecursivelyDefined::No) => RecursivelyDefined::No,
        }
    }
}
