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
use crate::types::AtomicKind::Raw;
use crate::Type;

#[test]
fn literals_display_as_r_code() {
    let db = OakDatabase::new();

    assert_eq!(show(&db, string(&db, "helpers.R")), r#""helpers.R""#);
    assert_eq!(show(&db, string(&db, "a\"b")), r#""a\"b""#);
    assert_eq!(
        show(&db, chr(&db, &[Some("a"), Some("b")])),
        r#"c("a", "b")"#
    );
    assert_eq!(show(&db, lgl(&db, &[Some(true)])), "TRUE");
    assert_eq!(show(&db, int(&db, &[Some(1), Some(-2)])), "c(1L, -2L)");
    assert_eq!(show(&db, dbl(&db, &[Some(1.0)])), "1");
    assert_eq!(
        show(
            &db,
            dbl(&db, &[Some(0.5), Some(f64::INFINITY), Some(f64::NAN)])
        ),
        "c(0.5, Inf, NaN)"
    );
    assert_eq!(show(&db, chr(&db, &[])), "character(0)");
}

#[test]
fn na_displays_with_storage_where_needed() {
    let db = OakDatabase::new();

    assert_eq!(show(&db, lgl(&db, &[None])), "NA");
    assert_eq!(show(&db, chr(&db, &[None])), "NA_character_");
    assert_eq!(show(&db, int(&db, &[None])), "NA_integer_");
    assert_eq!(show(&db, dbl(&db, &[None])), "NA_real_");
    assert_eq!(show(&db, chr(&db, &[Some("a"), None])), r#"c("a", NA)"#);
    assert_eq!(
        show(&db, chr(&db, &[None, None])),
        "c(NA_character_, NA_character_)"
    );
}

#[test]
fn atomic_types_display_length_and_na() {
    let db = OakDatabase::new();

    assert_eq!(
        show(&db, atomic(&db, Character, Some(2), false)),
        "character[2]"
    );
    assert_eq!(show(&db, atomic(&db, Double, None, false)), "double[?]");
    assert_eq!(show(&db, atomic(&db, Raw, Some(1), true)), "raw[1, NA?]");
}

#[test]
fn a_declared_return_type_ends_inside_the_function_union_member() {
    let db = OakDatabase::new();
    let ty = union(&db, &[
        function(&db, "stop"),
        dbl(&db, &[Some(2.0)]),
        function(&db, "quote"),
    ]);
    assert_eq!(show(&db, ty), "(function(..., call. = TRUE, domain = NULL) -> Never) | 2 | (function(expr) -> .(substitute(expr)))");
}

#[test]
fn other_types_display_by_name() {
    let db = OakDatabase::new();

    assert_eq!(show(&db, Type::Null), "NULL");
    assert_eq!(show(&db, Type::Unknown), "Unknown");
    assert_eq!(show(&db, Type::Never), "Never");
    assert_eq!(
        show(&db, Type::divergent(salsa::Id::from_bits(1))),
        "Divergent"
    );
    assert_eq!(
        show(&db, union(&db, &[string(&db, "a"), string(&db, "b")])),
        r#""a" | "b""#
    );
    assert_eq!(
        show(&db, union(&db, &[string(&db, "a"), Type::Unknown])),
        r#""a" | Unknown"#
    );
}
