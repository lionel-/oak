use oak_db::stub_file;
use oak_db::Db;
use oak_db::Name;
use oak_semantic::value::Double;
use oak_semantic::value::Value;

use crate::types::AtomicKind;
use crate::types::AtomicType;
use crate::union::UnionBuilder;
use crate::Length;
use crate::Type;

pub(super) fn function<'db>(db: &'db dyn Db, name: &str) -> Type<'db> {
    let Some(base) = stub_file(db, "base") else {
        panic!("Missing base stub")
    };
    let [definition] = base.resolve_export(db, Name::new(db, name))[..] else {
        panic!("Expected one definition for {name}")
    };
    let Some(function) = definition.function(db) else {
        panic!("Expected a function for {name}")
    };
    Type::Function(function)
}

/// A character literal. `None` elements are NA.
pub(super) fn chr<'db>(db: &'db dyn Db, elements: &[Option<&str>]) -> Type<'db> {
    let elements = elements
        .iter()
        .map(|element| element.map(str::to_string))
        .collect();
    Type::literal(db, Value::Character(elements))
}

/// A length-one character literal.
pub(super) fn string<'db>(db: &'db dyn Db, element: &str) -> Type<'db> {
    chr(db, &[Some(element)])
}

pub(super) fn dbl<'db>(db: &'db dyn Db, elements: &[Option<f64>]) -> Type<'db> {
    let elements = elements
        .iter()
        .map(|element| element.map(Double::new))
        .collect();
    Type::literal(db, Value::Double(elements))
}

pub(super) fn int<'db>(db: &'db dyn Db, elements: &[Option<i32>]) -> Type<'db> {
    Type::literal(db, Value::Integer(elements.to_vec()))
}

pub(super) fn lgl<'db>(db: &'db dyn Db, elements: &[Option<bool>]) -> Type<'db> {
    Type::literal(db, Value::Logical(elements.to_vec()))
}

pub(super) fn atomic<'db>(
    db: &'db dyn Db,
    storage: AtomicKind,
    len: Option<usize>,
    na: bool,
) -> Type<'db> {
    let len = match len {
        Some(len) => Length::known(len),
        None => Length::any(),
    };
    Type::Atomic(AtomicType::new(db, storage, len, na))
}

pub(super) fn union<'db>(db: &'db dyn Db, types: &[Type<'db>]) -> Type<'db> {
    types
        .iter()
        .fold(UnionBuilder::new(db), |builder, ty| builder.add(*ty))
        .build()
}

pub(super) fn show(db: &dyn Db, ty: Type<'_>) -> String {
    ty.display(db).to_string()
}
