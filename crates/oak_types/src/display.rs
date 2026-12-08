use std::fmt;

use oak_db::Db;
use oak_semantic::value::Double;
use oak_semantic::value::Value;

use crate::types::AtomicKind;
use crate::types::AtomicType;
use crate::Type;

impl<'db> Type<'db> {
    /// A compact rendering for hover and [`crate::print_types()`].
    ///
    /// Literals use R notation (`"a"`, `c(1L, NA)`, `NA_character_`), with
    /// Rust's debug escaping for strings. Atomic types use `storage[length]`,
    /// with `?` for an unknown length and `, NA?` when the vector may contain
    /// NA. For example, `character[2]` is two non-NA strings, and
    /// `double[?, NA?]` is any double vector. Union members are separated by `|`.
    pub fn display(self, db: &'db dyn Db) -> DisplayType<'db> {
        DisplayType { ty: self, db }
    }
}

pub struct DisplayType<'db> {
    ty: Type<'db>,
    db: &'db dyn Db,
}

impl fmt::Display for DisplayType<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ty {
            Type::Unknown => f.write_str("Unknown"),
            Type::Never => f.write_str("Never"),
            Type::Divergent(_) => f.write_str("Divergent"),
            Type::Null => f.write_str("NULL"),
            Type::Atomic(atomic) => write_atomic(f, self.db, atomic),
            Type::Literal(literal) => write_value(f, literal.value(self.db)),
            Type::Union(union) => {
                for (index, member) in union.elements(self.db).iter().enumerate() {
                    if index > 0 {
                        f.write_str(" | ")?;
                    }
                    write!(f, "{}", member.display(self.db))?;
                }
                Ok(())
            },
        }
    }
}

impl fmt::Display for AtomicKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            AtomicKind::Raw => "raw",
            AtomicKind::Logical => "logical",
            AtomicKind::Integer => "integer",
            AtomicKind::Double => "double",
            AtomicKind::Complex => "complex",
            AtomicKind::Character => "character",
        };
        f.write_str(name)
    }
}

fn write_atomic(f: &mut fmt::Formatter<'_>, db: &dyn Db, atomic: AtomicType<'_>) -> fmt::Result {
    write!(f, "{}[{}", atomic.storage(db), atomic.len(db))?;
    if atomic.na(db) {
        f.write_str(", NA?")?;
    }
    f.write_str("]")
}

fn write_value(f: &mut fmt::Formatter<'_>, value: &Value) -> fmt::Result {
    match value {
        Value::Null => f.write_str("NULL"),
        Value::Logical(elements) => write_vector(f, elements, "logical", "NA", |f, element| {
            f.write_str(if *element { "TRUE" } else { "FALSE" })
        }),
        Value::Integer(elements) => {
            write_vector(f, elements, "integer", "NA_integer_", |f, element| {
                write!(f, "{element}L")
            })
        },
        Value::Double(elements) => write_vector(f, elements, "double", "NA_real_", write_double),
        Value::Character(elements) => {
            write_vector(f, elements, "character", "NA_character_", |f, element| {
                write!(f, "{element:?}")
            })
        },
    }
}

fn write_vector<T>(
    f: &mut fmt::Formatter<'_>,
    elements: &[Option<T>],
    storage: &str,
    typed_na: &str,
    write_element: impl Fn(&mut fmt::Formatter<'_>, &T) -> fmt::Result,
) -> fmt::Result {
    let write_one = |f: &mut fmt::Formatter<'_>, element: &Option<T>, na: &str| match element {
        Some(element) => write_element(f, element),
        None => f.write_str(na),
    };

    match elements {
        [] => write!(f, "{storage}(0)"),
        [element] => write_one(f, element, typed_na),
        _ => {
            // `c()` coerces a logical `NA` to the storage of the other
            // elements, so only an all-NA vector needs typed NAs.
            let na = if elements.iter().any(Option::is_some) {
                "NA"
            } else {
                typed_na
            };
            f.write_str("c(")?;
            for (index, element) in elements.iter().enumerate() {
                if index > 0 {
                    f.write_str(", ")?;
                }
                write_one(f, element, na)?;
            }
            f.write_str(")")
        },
    }
}

fn write_double(f: &mut fmt::Formatter<'_>, element: &Double) -> fmt::Result {
    let value = element.get();
    if value.is_nan() {
        f.write_str("NaN")
    } else if value == f64::INFINITY {
        f.write_str("Inf")
    } else if value == f64::NEG_INFINITY {
        f.write_str("-Inf")
    } else {
        write!(f, "{value}")
    }
}
