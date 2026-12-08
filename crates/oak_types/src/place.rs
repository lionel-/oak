use oak_db::Db;

use crate::infer::cycle_normalized_type;
use crate::union::UnionBuilder;
use crate::Type;

/// What one source, or a chain of sources merged in lookup order, says about
/// a name at a use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, salsa::SalsaValue)]
pub(crate) enum Place<'db> {
    Defined {
        ty: Type<'db>,
        definedness: Definedness,
    },
    /// The source doesn't bind the name, so lookup continues past it.
    Undefined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Definedness {
    AlwaysDefined,
    /// The name is bound on some paths only. On the others, lookup continues
    /// to later sources.
    PossiblyUndefined,
}

impl Definedness {
    pub(crate) fn from_definite(definite: bool) -> Self {
        if definite {
            Self::AlwaysDefined
        } else {
            Self::PossiblyUndefined
        }
    }
}

impl<'db> Place<'db> {
    pub(crate) fn defined(ty: Type<'db>, definedness: Definedness) -> Self {
        Self::Defined { ty, definedness }
    }

    /// The type contributed by this lookup chain, or `None` if it has no
    /// known binding.
    ///
    /// Only known bindings contribute to the type. A path whose steps all
    /// leave the name unbound contributes no type, not `Unknown`. A reached
    /// attach gap, where an unread attach may have added a package, binds the
    /// name possibly to `Unknown`. Definedness stays separate from the type.
    pub(crate) fn chain_type(self) -> Option<Type<'db>> {
        match self {
            Self::Defined { ty, .. } => Some(ty),
            Self::Undefined => None,
        }
    }

    /// Merges a later source of the same lookup chain into this place. A
    /// definite place shadows the fallback, which isn't computed. A possible
    /// binding unions its type with a defined fallback's and is definite only
    /// if that fallback is definite, since R reaches it on the paths where
    /// this place is unbound.
    pub(crate) fn or_fall_back_to(
        self,
        db: &'db dyn Db,
        fallback: impl FnOnce() -> Place<'db>,
    ) -> Place<'db> {
        let Self::Defined { ty, definedness } = self else {
            return fallback();
        };
        if definedness == Definedness::AlwaysDefined {
            return self;
        }
        match fallback() {
            Self::Undefined => self,
            Self::Defined {
                ty: fallback_ty,
                definedness,
            } => Self::defined(
                UnionBuilder::new(db).add(ty).add(fallback_ty).build(),
                definedness,
            ),
        }
    }

    /// Widens the type through [`cycle_normalized_type()`]. The first
    /// iteration can replace the initial placeholder's definite binding.
    /// After that, definedness only weakens, and a binding found in only one
    /// of the two iterations is possibly undefined. If the previous type is
    /// only a cycle-head placeholder and this place is undefined, the result
    /// is undefined rather than a possible binding with no inferred value.
    pub(crate) fn cycle_normalized(
        self,
        db: &'db dyn Db,
        previous: Place<'db>,
        cycle: &salsa::Cycle,
    ) -> Place<'db> {
        let first = cycle.iteration() <= 1;
        match (previous, self) {
            (
                Self::Defined {
                    ty: previous_ty,
                    definedness: previous_definedness,
                },
                Self::Defined { ty, definedness },
            ) => {
                let definedness = if first || previous_definedness == Definedness::AlwaysDefined {
                    definedness
                } else {
                    Definedness::PossiblyUndefined
                };
                Self::defined(
                    cycle_normalized_type(db, previous_ty, ty, cycle),
                    definedness,
                )
            },
            (Self::Undefined, Self::Defined { ty, definedness }) => {
                let definedness = if first {
                    definedness
                } else {
                    Definedness::PossiblyUndefined
                };
                Self::defined(
                    cycle_normalized_type(db, Type::Never, ty, cycle),
                    definedness,
                )
            },
            (
                Self::Defined {
                    ty: previous_ty, ..
                },
                Self::Undefined,
            ) => {
                if is_cycle_placeholder(cycle, previous_ty) {
                    return Self::Undefined;
                }
                Self::defined(
                    cycle_normalized_type(db, previous_ty, Type::Never, cycle),
                    Definedness::PossiblyUndefined,
                )
            },
            (Self::Undefined, Self::Undefined) => Self::Undefined,
        }
    }
}

fn is_cycle_placeholder(cycle: &salsa::Cycle, ty: Type) -> bool {
    cycle.head_ids().any(|id| ty == Type::divergent(id))
}
