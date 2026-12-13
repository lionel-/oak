use oak_db::OakDatabase;
use oak_semantic::value::Value;

use super::fixtures::atomic;
use super::fixtures::chr;
use super::fixtures::dbl;
use super::fixtures::function;
use super::fixtures::int;
use super::fixtures::show;
use super::fixtures::string;
use super::fixtures::union;
use crate::types::AtomicKind::Character;
use crate::types::AtomicKind::Double;
use crate::types::AtomicKind::Integer;
use crate::Type;

#[test]
fn function_containment_uses_literal_identity() {
    let db = OakDatabase::new();
    let stop = function(&db, "stop");
    let other = function(&db, "quote");
    let number = int(&db, &[Some(1)]);
    assert!(stop.contains(&db, stop));
    assert!(stop.contains(&db, Type::Never));
    assert!(Type::Unknown.contains(&db, stop));
    assert!(!stop.contains(&db, Type::Unknown));
    assert!(!stop.contains(&db, other));
    assert!(!stop.contains(&db, number));
    assert!(!number.contains(&db, stop));
    assert!(union(&db, &[other, Type::Unknown]).contains(&db, stop));
    assert!(!union(&db, &[other, number]).contains(&db, stop));
}

#[test]
fn atomic_contains_literals_of_its_storage_length_and_na() {
    let db = OakDatabase::new();
    let ab = chr(&db, &[Some("a"), Some("b")]);
    let a_na = chr(&db, &[Some("a"), None]);

    let na_free = atomic(&db, Character, Some(2), false);
    assert!(na_free.contains(&db, ab));
    assert!(!na_free.contains(&db, a_na));
    assert!(!na_free.contains(&db, string(&db, "a")));

    let may_be_na = atomic(&db, Character, Some(2), true);
    assert!(may_be_na.contains(&db, ab));
    assert!(may_be_na.contains(&db, a_na));

    let any_length = atomic(&db, Character, None, false);
    assert!(any_length.contains(&db, ab));
    assert!(any_length.contains(&db, string(&db, "a")));
    assert!(!any_length.contains(&db, a_na));

    assert!(!atomic(&db, Integer, None, true).contains(&db, ab));
}

#[test]
fn atomic_contains_atomic_with_narrower_length_and_na() {
    let db = OakDatabase::new();
    let wide = atomic(&db, Double, None, true);
    let narrow = atomic(&db, Double, Some(1), false);

    assert!(wide.contains(&db, narrow));
    assert!(!narrow.contains(&db, wide));
    assert!(!atomic(&db, Double, Some(1), false).contains(&db, atomic(&db, Double, Some(1), true)));
    assert!(!atomic(&db, Double, None, true).contains(&db, atomic(&db, Integer, Some(1), false)));
}

#[test]
fn literal_contains_only_its_value() {
    let db = OakDatabase::new();
    let a = string(&db, "a");

    assert!(a.contains(&db, string(&db, "a")));
    assert!(!a.contains(&db, string(&db, "b")));
    assert!(!a.contains(&db, atomic(&db, Character, Some(1), false)));
    assert!(!int(&db, &[Some(1)]).contains(&db, dbl(&db, &[Some(1.0)])));

    // An empty `Atomic` type can still have attributes the literal lacks.
    let empty = chr(&db, &[]);
    assert!(!empty.contains(&db, atomic(&db, Character, Some(0), false)));
    assert!(atomic(&db, Character, Some(0), false).contains(&db, empty));
}

#[test]
fn union_contains_its_members_and_their_contents() {
    let db = OakDatabase::new();
    let a = string(&db, "a");
    let b = string(&db, "b");
    let ty = union(&db, &[a, atomic(&db, Integer, None, false), Type::Null]);

    assert!(ty.contains(&db, a));
    assert!(ty.contains(&db, int(&db, &[Some(1), Some(2)])));
    assert!(ty.contains(&db, Type::Null));
    assert!(ty.contains(&db, union(&db, &[a, Type::Null])));
    assert!(!ty.contains(&db, b));
    assert!(!ty.contains(&db, union(&db, &[a, b])));
}

#[test]
fn unknown_and_never_bound_containment() {
    let db = OakDatabase::new();
    let a = string(&db, "a");
    let divergent = Type::divergent(salsa::Id::from_bits(1));

    for ty in [a, Type::Null, divergent, Type::Never, Type::Unknown] {
        assert!(Type::Unknown.contains(&db, ty));
        assert!(ty.contains(&db, Type::Never));
    }
    for ty in [a, Type::Null, divergent, Type::Never] {
        assert!(!ty.contains(&db, Type::Unknown));
    }
    assert!(divergent.contains(&db, divergent));
    assert!(!divergent.contains(&db, Type::divergent(salsa::Id::from_bits(2))));
    assert!(!Type::Never.contains(&db, a));
}

#[test]
fn union_with_unknown_member_contains_everything() {
    let db = OakDatabase::new();
    let a = string(&db, "a");
    let gradual = union(&db, &[a, Type::Unknown]);
    let divergent = Type::divergent(salsa::Id::from_bits(1));

    for ty in [
        string(&db, "b"),
        atomic(&db, Integer, None, true),
        Type::Null,
        divergent,
        Type::Unknown,
        union(&db, &[Type::Unknown, Type::Null]),
        union(&db, &[string(&db, "b"), Type::Null]),
    ] {
        assert!(gradual.contains(&db, ty));
    }
    assert!(gradual.contains_value(&db, &Value::Integer(vec![Some(1)])));

    assert!(!a.contains(&db, gradual));
    assert!(!union(&db, &[a, Type::Null]).contains(&db, gradual));
}

#[test]
fn widen_keeps_storage_length_and_na() {
    let db = OakDatabase::new();

    assert_eq!(
        show(&db, chr(&db, &[Some("a"), None]).widen(&db)),
        "character[2, NA?]"
    );
    assert_eq!(show(&db, string(&db, "a").widen(&db)), "character[1]");

    let ty = union(&db, &[
        dbl(&db, &[Some(1.0), Some(2.0)]),
        dbl(&db, &[Some(3.0)]),
    ]);
    assert_eq!(show(&db, ty.widen(&db)), "double[?]");

    let ty = union(&db, &[string(&db, "a"), int(&db, &[Some(1)]), Type::Null]);
    assert_eq!(show(&db, ty.widen(&db)), "character[1] | integer[1] | NULL");

    let ty = union(&db, &[string(&db, "a"), Type::Unknown]);
    assert_eq!(show(&db, ty.widen(&db)), "character[1] | Unknown");

    for ty in [Type::Null, Type::Unknown, Type::Never] {
        assert_eq!(ty.widen(&db), ty);
    }
}

#[test]
fn widened_literal_contains_it() {
    let db = OakDatabase::new();
    for ty in [
        chr(&db, &[Some("a"), None]),
        int(&db, &[]),
        dbl(&db, &[Some(1.0), None]),
        dbl(&db, &[Some(f64::NAN)]),
    ] {
        assert!(ty.widen(&db).contains(&db, ty));
    }
}

#[test]
fn nan_may_be_na() {
    // The NA flag follows `is.na()`, which is `TRUE` for `NaN`.
    let db = OakDatabase::new();
    let nan = dbl(&db, &[Some(f64::NAN)]);
    assert_eq!(show(&db, nan.widen(&db)), "double[1, NA?]");
    assert!(!atomic(&db, Double, Some(1), false).contains(&db, nan));
}

#[test]
fn null_value_is_null_type() {
    let db = OakDatabase::new();
    assert_eq!(Type::literal(&db, Value::Null), Type::Null);
}

#[test]
fn long_value_widens() {
    let db = OakDatabase::new();
    let long: Vec<Option<i32>> = (0..1000).map(Some).collect();
    assert_eq!(show(&db, int(&db, &long)), "integer[1000]");

    let at_limit: Vec<Option<i32>> = (0..256).map(Some).collect();
    assert!(matches!(int(&db, &at_limit), Type::Literal(_)));
}
