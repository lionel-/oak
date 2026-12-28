use oak_db::Db;
use oak_db::OakDatabase;

use super::fixtures::atomic;
use super::fixtures::chr;
use super::fixtures::dbl;
use super::fixtures::function;
use super::fixtures::int;
use super::fixtures::lgl;
use super::fixtures::show;
use super::fixtures::string;
use super::fixtures::union;
use crate::types::AtomicKind::Character;
use crate::types::AtomicKind::Double;
use crate::types::AtomicKind::Integer;
use crate::types::RecursivelyDefined;
use crate::union::UnionBuilder;
use crate::Type;

#[test]
fn functions_keep_their_first_positions_and_deduplicate_by_identity() {
    let db = OakDatabase::new();
    let stop = function(&db, "stop");
    let quote = function(&db, "quote");
    assert_eq!(union(&db, &[stop, stop]), stop);
    let members = [quote, Type::Unknown, stop, quote, Type::Null, stop];
    let Type::Union(result) = union(&db, &members) else {
        panic!("Expected a union")
    };
    assert_eq!(result.elements(&db), &[
        quote,
        Type::Unknown,
        stop,
        Type::Null
    ]);
}

#[test]
fn atomic_keeps_literal_of_other_length() {
    let db = OakDatabase::new();
    let ty = union(&db, &[
        atomic(&db, Character, Some(1), false),
        chr(&db, &[Some("a"), Some("b")]),
    ]);
    assert_eq!(show(&db, ty), r#"character[1] | c("a", "b")"#);
}

#[test]
fn na_free_atomic_keeps_na_literal() {
    let db = OakDatabase::new();
    let na = chr(&db, &[None]);

    let ty = union(&db, &[atomic(&db, Character, Some(1), false), na]);
    assert_eq!(show(&db, ty), "character[1] | NA_character_");

    let ty = union(&db, &[atomic(&db, Character, Some(1), true), na]);
    assert_eq!(show(&db, ty), "character[1, NA?]");
}

#[test]
fn atomic_absorbs_literals_it_contains_in_either_order() {
    let db = OakDatabase::new();
    let character = atomic(&db, Character, Some(1), false);
    let a = string(&db, "a");

    assert_eq!(union(&db, &[character, a]), character);
    assert_eq!(union(&db, &[a, character]), character);
    assert_eq!(
        show(&db, union(&db, &[a, int(&db, &[Some(1)]), character])),
        "character[1] | 1L"
    );
}

#[test]
fn atomic_does_not_absorb_other_storage() {
    let db = OakDatabase::new();
    let ty = union(&db, &[
        atomic(&db, Double, None, true),
        int(&db, &[Some(1)]),
        atomic(&db, Integer, Some(2), false),
    ]);
    assert_eq!(show(&db, ty), "double[?, NA?] | integer[2] | 1L");
}

#[test]
fn atomic_members_of_one_storage_merge() {
    let db = OakDatabase::new();

    let ty = union(&db, &[
        atomic(&db, Double, Some(2), false),
        atomic(&db, Double, Some(1), false),
    ]);
    assert_eq!(show(&db, ty), "double[?]");

    let ty = union(&db, &[
        atomic(&db, Double, Some(1), false),
        atomic(&db, Double, Some(1), true),
    ]);
    assert_eq!(show(&db, ty), "double[1, NA?]");
}

#[test]
fn merged_atomic_absorbs_literals_kept_before() {
    let db = OakDatabase::new();
    let ty = union(&db, &[
        dbl(&db, &[Some(1.0), Some(2.0)]),
        atomic(&db, Double, Some(1), false),
    ]);
    assert_eq!(show(&db, ty), "double[1] | c(1, 2)");

    let ty = union(&db, &[ty, atomic(&db, Double, Some(3), false)]);
    assert_eq!(show(&db, ty), "double[?]");
}

#[test]
fn literals_do_not_merge() {
    let db = OakDatabase::new();
    let ty = union(&db, &[
        dbl(&db, &[Some(1.0), Some(2.0)]),
        dbl(&db, &[Some(3.0)]),
    ]);
    assert_eq!(show(&db, ty), "c(1, 2) | 3");
}

#[test]
fn never_is_dropped() {
    let db = OakDatabase::new();
    let a = string(&db, "a");

    assert_eq!(union(&db, &[Type::Never, a, Type::Never]), a);
    assert_eq!(union(&db, &[Type::Never]), Type::Never);
    assert_eq!(union(&db, &[]), Type::Never);
}

#[test]
fn unknown_is_a_member_at_its_first_position() {
    let db = OakDatabase::new();
    let a = string(&db, "a");
    let divergent = Type::divergent(salsa::Id::from_bits(1));

    let ty = union(&db, &[a, Type::Unknown, Type::Null, divergent]);
    assert_eq!(show(&db, ty), r#""a" | Unknown | NULL | Divergent"#);

    let ty = union(&db, &[Type::Unknown, a]);
    assert_eq!(show(&db, ty), r#"Unknown | "a""#);
}

#[test]
fn repeated_unknowns_collapse() {
    let db = OakDatabase::new();
    let a = string(&db, "a");

    let ty = union(&db, &[Type::Unknown, a, Type::Unknown]);
    assert_eq!(show(&db, ty), r#"Unknown | "a""#);

    let ty = union(&db, &[
        union(&db, &[a, Type::Unknown]),
        union(&db, &[Type::Unknown, string(&db, "b")]),
    ]);
    // `"b"` joins the character group, which `"a"` placed first.
    assert_eq!(show(&db, ty), r#""a" | "b" | Unknown"#);
}

#[test]
fn single_unknown_is_not_a_union() {
    let db = OakDatabase::new();
    assert_eq!(union(&db, &[Type::Unknown]), Type::Unknown);
    assert_eq!(union(&db, &[Type::Unknown, Type::Unknown]), Type::Unknown);
    assert_eq!(union(&db, &[Type::Never, Type::Unknown]), Type::Unknown);
}

#[test]
fn unknown_does_not_stop_merging_or_absorption() {
    let db = OakDatabase::new();
    let ty = union(&db, &[
        atomic(&db, Double, Some(1), false),
        Type::Unknown,
        atomic(&db, Double, Some(2), false),
        dbl(&db, &[Some(1.0)]),
    ]);
    assert_eq!(show(&db, ty), "double[?] | Unknown");
}

#[test]
fn unknown_survives_widening_past_lower_cap() {
    let db = OakDatabase::new();
    let mut types = vec![Type::Unknown];
    types.extend((0..6).map(|index| string(&db, &index.to_string())));

    let ty = build_with(recursive_recovery(&db), &types);
    assert_eq!(show(&db, ty), "Unknown | character[1]");
}

#[test]
fn unknown_is_not_a_literal_for_the_total_cap() {
    let db = OakDatabase::new();
    let recursive = || UnionBuilder::new(&db).recursively_defined(RecursivelyDefined::Yes);
    let strings = build_with(recursive(), &[
        string(&db, "a"),
        string(&db, "b"),
        Type::Unknown,
    ]);
    let logicals = build_with(recursive(), &[
        lgl(&db, &[Some(true)]),
        lgl(&db, &[Some(false)]),
        Type::Unknown,
    ]);

    // `Unknown` does not count toward the five-literal cap during cycle recovery.
    let ty = UnionBuilder::new(&db)
        .cycle_recovery(true)
        .add(strings)
        .add(logicals)
        .build();
    assert_eq!(show(&db, ty), r#""a" | "b" | Unknown | TRUE | FALSE"#);
}

#[test]
fn nested_unions_flatten() {
    let db = OakDatabase::new();
    let a = string(&db, "a");
    let b = string(&db, "b");
    let c = string(&db, "c");

    let ty = union(&db, &[union(&db, &[a, b]), union(&db, &[b, c])]);
    let Type::Union(flat) = ty else {
        panic!("expected a union, got {}", show(&db, ty));
    };
    assert_eq!(flat.elements(&db), &[a, b, c]);
}

#[test]
fn single_member_is_not_a_union() {
    let db = OakDatabase::new();
    let a = string(&db, "a");

    assert_eq!(union(&db, &[a]), a);
    assert_eq!(union(&db, &[a, a]), a);
    assert_eq!(union(&db, &[Type::Null, Type::Null]), Type::Null);

    let divergent = Type::divergent(salsa::Id::from_bits(1));
    assert_eq!(union(&db, &[divergent, divergent]), divergent);
}

#[test]
fn literals_widen_past_non_recursive_cap() {
    let db = OakDatabase::new();
    let literals: Vec<Type> = (0..8193)
        .map(|index| string(&db, &index.to_string()))
        .collect();

    let Type::Union(at_cap) = union(&db, &literals[..8192]) else {
        panic!("expected a union");
    };
    assert_eq!(at_cap.elements(&db).len(), 8192);

    assert_eq!(show(&db, union(&db, &literals)), "character[1]");
}

#[test]
fn recursive_literals_widen_past_lower_cap_in_cycle_recovery() {
    let db = OakDatabase::new();
    let literals: Vec<Type> = (0..6)
        .map(|index| string(&db, &index.to_string()))
        .collect();

    let build = |cycle_recovery: bool, recursively_defined: RecursivelyDefined, count: usize| {
        let builder = UnionBuilder::new(&db)
            .cycle_recovery(cycle_recovery)
            .recursively_defined(recursively_defined);
        show(&db, build_with(builder, &literals[..count]))
    };

    assert_eq!(
        build(true, RecursivelyDefined::Yes, 5),
        r#""0" | "1" | "2" | "3" | "4""#
    );
    assert_eq!(build(true, RecursivelyDefined::Yes, 6), "character[1]");

    // Neither flag alone enables the lower cap.
    assert_eq!(
        build(false, RecursivelyDefined::Yes, 6),
        r#""0" | "1" | "2" | "3" | "4" | "5""#
    );
    assert_eq!(
        build(true, RecursivelyDefined::No, 6),
        r#""0" | "1" | "2" | "3" | "4" | "5""#
    );
}

#[test]
fn recursive_union_widens_all_storages_past_lower_cap() {
    let db = OakDatabase::new();
    let recursive = || UnionBuilder::new(&db).recursively_defined(RecursivelyDefined::Yes);
    let strings = build_with(recursive(), &[
        string(&db, "a"),
        string(&db, "b"),
        string(&db, "c"),
    ]);
    let logicals = build_with(recursive(), &[
        lgl(&db, &[Some(true)]),
        lgl(&db, &[Some(false)]),
    ]);

    // Each storage group stays below the cap, but adding the second union
    // reaches the total cap and widens both groups.
    let ty = UnionBuilder::new(&db)
        .cycle_recovery(true)
        .add(strings)
        .add(logicals)
        .build();
    assert_eq!(show(&db, ty), "character[1] | logical[1]");
}

#[test]
fn widening_keeps_agreed_length_and_na() {
    let db = OakDatabase::new();
    let widen = |types: Vec<Type<'_>>| show(&db, build_with(recursive_recovery(&db), &types));

    let pairs: Vec<Type> = (0..6)
        .map(|index| chr(&db, &[Some(&index.to_string()), Some("x")]))
        .collect();
    assert_eq!(widen(pairs), "character[2]");

    let mut mixed: Vec<Type> = (0..5)
        .map(|index| string(&db, &index.to_string()))
        .collect();
    mixed.push(chr(&db, &[Some("a"), None]));
    assert_eq!(widen(mixed), "character[?, NA?]");

    // Widening must preserve an existing atomic member's NA possibility.
    let mut with_atomic = vec![atomic(&db, Character, Some(1), true)];
    with_atomic.extend((0..6).map(|index| chr(&db, &[Some(&index.to_string()), Some("x")])));
    assert_eq!(widen(with_atomic), "character[?, NA?]");
}

#[test]
fn widen_after_cap_keeps_other_storages() {
    let db = OakDatabase::new();
    let mut types: Vec<Type> = vec![Type::Null, int(&db, &[Some(1)])];
    types.extend((0..6).map(|index| string(&db, &index.to_string())));

    let ty = build_with(recursive_recovery(&db), &types);
    assert_eq!(show(&db, ty), "NULL | 1L | character[1]");
}

fn recursive_recovery(db: &dyn Db) -> UnionBuilder<'_> {
    UnionBuilder::new(db)
        .cycle_recovery(true)
        .recursively_defined(RecursivelyDefined::Yes)
}

fn build_with<'db>(builder: UnionBuilder<'db>, types: &[Type<'db>]) -> Type<'db> {
    types
        .iter()
        .fold(builder, |builder, ty| builder.add(*ty))
        .build()
}
