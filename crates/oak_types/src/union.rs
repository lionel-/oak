use std::hash::BuildHasherDefault;

use indexmap::IndexMap;
use oak_db::Db;
use oak_db::FunctionId;
use oak_semantic::value::Value;
use rustc_hash::FxHasher;

use crate::types::AtomicKind;
use crate::types::AtomicType;
use crate::types::DivergentType;
use crate::types::LiteralType;
use crate::types::RecursivelyDefined;
use crate::Type;

/// The lower literal cap limits growth during cycle recovery.
const MAX_RECURSIVE_UNION_LITERALS: usize = 5;

/// Outside recursive cycle recovery, the cap only limits union size.
const MAX_NON_RECURSIVE_UNION_LITERALS: usize = 8192;

type FxIndexMap<K, V> = IndexMap<K, V, BuildHasherDefault<FxHasher>>;

/// A union of at least two types, built by [`UnionBuilder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, salsa::SalsaValue)]
pub struct UnionType<'db>(UnionTypeData<'db>);

#[salsa::interned(debug)]
struct UnionTypeData<'db> {
    #[returns(deref)]
    elements: Box<[Type<'db>]>,
    #[returns(copy)]
    recursively_defined: RecursivelyDefined,
}

impl<'db> UnionType<'db> {
    /// Vector members are grouped by storage kind in first-seen group order.
    /// Within a group, the atomic member precedes literals in insertion order.
    /// Other members, including at most one `Unknown`, keep their first-seen
    /// positions among groups. No member is a union or `Never`, and no vector
    /// member contains another.
    pub fn elements(self, db: &'db dyn Db) -> &'db [Type<'db>] {
        self.0.elements(db)
    }

    pub(crate) fn recursively_defined(self, db: &'db dyn Db) -> RecursivelyDefined {
        self.0.recursively_defined(db)
    }
}

/// Normalizes unions by flattening nested unions and removing duplicates and
/// `Never`. Empty unions become `Never`, and single-member unions become that
/// member.
///
/// `Unknown` is a gradual member. It contains every value (see
/// [`Type::contains()`]) but does not absorb other members or get absorbed
/// by them. For example, `if (k) "a" else f()` has type `"a" | Unknown`,
/// which retains the known alternative. Repeated `Unknown` members collapse
/// into one at their first-seen position.
///
/// For vectors, containment depends on storage, length and NA facts. Thus
/// `character[1]` does not absorb `c("a", "b")`. Atomic members of the same
/// storage kind merge, joining lengths and allowing NA if either member does.
/// For example, `double[1] | double[2]` becomes `double[?]`.
///
/// Literals remain distinct until absorbed by an atomic member or widened.
/// A storage group widens when its literal count exceeds the cap. During
/// recursive cycle recovery, adding a union also widens all groups when the
/// total literal count reaches the lower cap.
///
/// Grouping by storage limits containment checks to the group's atomic
/// member. Literal equality is checked by value.
pub(crate) struct UnionBuilder<'db> {
    db: &'db dyn Db,
    elements: Vec<UnionElement<'db>>,
    cycle_recovery: bool,
    recursively_defined: RecursivelyDefined,
}

enum UnionElement<'db> {
    Unknown,
    Null,
    Environment,
    Divergent(DivergentType),
    Function(FunctionId<'db>),
    Vectors(VectorMembers<'db>),
}

/// The members of one storage kind.
struct VectorMembers<'db> {
    storage: AtomicKind,
    atomic: Option<AtomicType<'db>>,
    /// The literals `atomic` doesn't contain, keyed by value.
    literals: FxIndexMap<&'db Value, LiteralType<'db>>,
}

impl<'db> UnionBuilder<'db> {
    pub(crate) fn new(db: &'db dyn Db) -> Self {
        Self {
            db,
            elements: Vec::new(),
            cycle_recovery: false,
            recursively_defined: RecursivelyDefined::No,
        }
    }

    /// Set when joining types in a cycle recovery function, where the lower
    /// literal cap applies to recursively defined members.
    pub(crate) fn cycle_recovery(mut self, cycle_recovery: bool) -> Self {
        self.cycle_recovery = cycle_recovery;
        self
    }

    pub(crate) fn recursively_defined(mut self, recursively_defined: RecursivelyDefined) -> Self {
        self.recursively_defined = self.recursively_defined.or(recursively_defined);
        self
    }

    pub(crate) fn add(mut self, ty: Type<'db>) -> Self {
        self.add_in_place(ty);
        self
    }

    pub(crate) fn add_in_place(&mut self, ty: Type<'db>) {
        match ty {
            Type::Never => {},
            Type::Unknown => self.push_once(UnionElement::Unknown),
            Type::Union(union) => {
                for member in union.elements(self.db) {
                    self.add_in_place(*member);
                }
                self.recursively_defined = self
                    .recursively_defined
                    .or(union.recursively_defined(self.db));

                // Also cap the total across storage groups during recursive
                // recovery, even when no individual group exceeds its cap.
                if self.cycle_recovery && self.recursively_defined.is_yes() {
                    let literals: usize = self
                        .vector_members()
                        .map(|members| members.literals.len())
                        .sum();
                    if literals >= self.literal_cap() {
                        let db = self.db;
                        for members in self.vector_members_mut() {
                            members.widen_literals(db);
                        }
                    }
                }
            },
            Type::Null => self.push_once(UnionElement::Null),
            Type::Environment => self.push_once(UnionElement::Environment),
            Type::Function(function) => self.push_once(UnionElement::Function(function)),
            Type::Divergent(divergent) => self.push_once(UnionElement::Divergent(divergent)),
            Type::Atomic(atomic) => self.add_atomic(atomic),
            Type::Literal(literal) => {
                self.recursively_defined = self
                    .recursively_defined
                    .or(literal.recursively_defined(self.db));
                self.add_literal(literal);
            },
        }
    }

    pub(crate) fn build(self) -> Type<'db> {
        let db = self.db;
        let recursively_defined = self.recursively_defined;

        let mut types = Vec::new();
        for element in self.elements {
            match element {
                UnionElement::Unknown => types.push(Type::Unknown),
                UnionElement::Null => types.push(Type::Null),
                UnionElement::Environment => types.push(Type::Environment),
                UnionElement::Function(function) => types.push(Type::Function(function)),
                UnionElement::Divergent(divergent) => types.push(Type::Divergent(divergent)),
                UnionElement::Vectors(members) => {
                    types.extend(members.atomic.map(Type::Atomic));
                    types.extend(members.literals.into_values().map(|literal| {
                        Type::Literal(literal.with_recursively_defined(db, recursively_defined))
                    }));
                },
            }
        }

        match types.as_slice() {
            [] => Type::Never,
            [single] => *single,
            _ => Type::Union(UnionType(UnionTypeData::new(
                db,
                types.into_boxed_slice(),
                recursively_defined,
            ))),
        }
    }

    /// Only for non-vector members. Storage groups must be merged by storage
    /// kind instead of deduplicated.
    fn push_once(&mut self, element: UnionElement<'db>) {
        let present = self
            .elements
            .iter()
            .any(|existing| match (existing, &element) {
                (UnionElement::Unknown, UnionElement::Unknown) |
                (UnionElement::Environment, UnionElement::Environment) |
                (UnionElement::Null, UnionElement::Null) => true,
                (UnionElement::Function(existing), UnionElement::Function(function)) => {
                    existing == function
                },
                (UnionElement::Divergent(existing), UnionElement::Divergent(divergent)) => {
                    existing == divergent
                },
                _ => false,
            });
        if !present {
            self.elements.push(element);
        }
    }

    fn add_atomic(&mut self, atomic: AtomicType<'db>) {
        let db = self.db;
        let members = self.vector_members_for(atomic.storage(db));

        let merged = match members.atomic {
            Some(existing) => merge(db, existing, atomic),
            None => atomic,
        };
        members.atomic = Some(merged);
        members
            .literals
            .retain(|_, literal| !merged.contains_literal(db, *literal));
    }

    fn add_literal(&mut self, literal: LiteralType<'db>) {
        let db = self.db;
        let cap = self.literal_cap();
        let members = self.vector_members_for(literal.storage(db));

        if members
            .atomic
            .is_some_and(|atomic| atomic.contains_literal(db, literal))
        {
            return;
        }
        let value = literal.value(db);
        if members.literals.contains_key(value) {
            return;
        }
        members.literals.insert(value, literal);
        if members.literals.len() > cap {
            members.widen_literals(db);
        }
    }

    fn literal_cap(&self) -> usize {
        if self.cycle_recovery && self.recursively_defined.is_yes() {
            MAX_RECURSIVE_UNION_LITERALS
        } else {
            MAX_NON_RECURSIVE_UNION_LITERALS
        }
    }

    fn vector_members_for(&mut self, storage: AtomicKind) -> &mut VectorMembers<'db> {
        let position = self.elements.iter().position(
            |element| matches!(element, UnionElement::Vectors(members) if members.storage == storage),
        );
        let position = match position {
            Some(position) => position,
            None => {
                self.elements.push(UnionElement::Vectors(VectorMembers {
                    storage,
                    atomic: None,
                    literals: FxIndexMap::default(),
                }));
                self.elements.len() - 1
            },
        };
        match &mut self.elements[position] {
            UnionElement::Vectors(members) => members,
            UnionElement::Unknown |
            UnionElement::Null |
            UnionElement::Divergent(_) |
            UnionElement::Environment |
            UnionElement::Function(_) => {
                panic!("`position` is the index of a `Vectors` element")
            },
        }
    }

    fn vector_members(&self) -> impl Iterator<Item = &VectorMembers<'db>> {
        self.elements.iter().filter_map(|element| match element {
            UnionElement::Vectors(members) => Some(members),
            UnionElement::Unknown |
            UnionElement::Null |
            UnionElement::Divergent(_) |
            UnionElement::Environment |
            UnionElement::Function(_) => None,
        })
    }

    fn vector_members_mut(&mut self) -> impl Iterator<Item = &mut VectorMembers<'db>> {
        self.elements
            .iter_mut()
            .filter_map(|element| match element {
                UnionElement::Vectors(members) => Some(members),
                UnionElement::Unknown |
                UnionElement::Null |
                UnionElement::Divergent(_) |
                UnionElement::Environment |
                UnionElement::Function(_) => None,
            })
    }
}

impl<'db> VectorMembers<'db> {
    /// Widens literals into the group's atomic member. An exact length
    /// survives only if all members agree, and any member's NA is preserved.
    fn widen_literals(&mut self, db: &'db dyn Db) {
        for (_, literal) in self.literals.drain(..) {
            let widened = literal.widen(db);
            self.atomic = Some(match self.atomic {
                Some(existing) => merge(db, existing, widened),
                None => widened,
            });
        }
    }
}

/// Both operands must have the same storage kind.
fn merge<'db>(db: &'db dyn Db, left: AtomicType<'db>, right: AtomicType<'db>) -> AtomicType<'db> {
    AtomicType::new(
        db,
        left.storage(db),
        left.len(db).join(right.len(db)),
        left.na(db) || right.na(db),
    )
}
