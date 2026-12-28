use aether_path::FilePath;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::OakDatabase;
use oak_scan::DbScan;
use url::Url;

use crate::events::Event;
use crate::events::EventKind;
use crate::infer::infer_scope_types;
use crate::types::AtomicKind;

/// The events recorded in the file scope of a file with `contents`.
fn file_scope_events(contents: &str) -> Vec<Event> {
    scope_events_at(contents, TextSize::from(0))
}

fn scope_events_at(contents: &str, offset: TextSize) -> Vec<Event> {
    let mut db = OakDatabase::new();
    let url = match Url::parse("file:///project/R/test.R") {
        Ok(url) => url,
        Err(err) => panic!("invalid test URL: {err}"),
    };
    let file = db.upsert_editor(FilePath::from_url(&url), contents.to_string());
    let scope = file.scope_at(&db, offset);
    infer_scope_types(&db, scope).events().to_vec()
}

fn range_of(contents: &str, needle: &str) -> TextRange {
    let start = contents.find(needle).unwrap();
    TextRange::at(
        TextSize::from(start as u32),
        TextSize::from(needle.len() as u32),
    )
}

#[test]
fn c_records_each_coerced_argument() {
    let contents = "x <- c(TRUE, 1L, \"a\")\n";
    assert_eq!(file_scope_events(contents), vec![
        Event {
            range: range_of(contents, "TRUE"),
            kind: EventKind::Coercion {
                from: AtomicKind::Logical,
                to: AtomicKind::Character,
            },
        },
        Event {
            range: range_of(contents, "1L"),
            kind: EventKind::Coercion {
                from: AtomicKind::Integer,
                to: AtomicKind::Character,
            },
        },
    ]);
}

#[test]
fn c_records_coercion_without_a_value() {
    let contents = "x <- c(0.5, \"a\")\n";
    assert_eq!(file_scope_events(contents), vec![Event {
        range: range_of(contents, "0.5"),
        kind: EventKind::Coercion {
            from: AtomicKind::Double,
            to: AtomicKind::Character,
        },
    }]);
}

#[test]
fn c_records_coercion_for_the_vector_alternative_of_a_possible_function() {
    let contents = "y <- if (flag) 1 else function() 1; c(y, \"a\")";
    assert_eq!(file_scope_events(contents), vec![Event {
        range: TextRange::at(range_of(contents, "y,").start(), TextSize::from(1)),
        kind: EventKind::Coercion {
            from: AtomicKind::Double,
            to: AtomicKind::Character
        },
    }]);
}

#[test]
fn c_of_one_storage_records_nothing() {
    assert_eq!(
        file_scope_events("x <- c(\"a\", NA_character_, NULL)\n"),
        vec![]
    );
}

#[test]
fn coercion_in_a_nested_assignment_is_recorded_once() {
    let contents = "x <- y <- c(TRUE, 1L)\n";
    assert_eq!(file_scope_events(contents), vec![Event {
        range: range_of(contents, "TRUE"),
        kind: EventKind::Coercion {
            from: AtomicKind::Logical,
            to: AtomicKind::Integer,
        },
    }]);
}

#[test]
fn c_with_options_records_coercion() {
    let contents = "x <- c(TRUE, \"a\", recursive = FALSE)\n";
    assert_eq!(file_scope_events(contents), vec![Event {
        range: range_of(contents, "TRUE"),
        kind: EventKind::Coercion {
            from: AtomicKind::Logical,
            to: AtomicKind::Character,
        },
    }]);
}

#[test]
fn quoted_c_records_nothing() {
    assert_eq!(
        file_scope_events("q <- quote(base::c(TRUE, \"a\"))\n"),
        vec![]
    );
}

#[test]
fn evaluated_quotes_record_coercions_only_in_live_code() {
    for contents in [
        r#"eval(quote(bquote(f(.(c(TRUE, "a")), c(1L, "c")))))"#,
        r#"eval(quote(c(TRUE, "a")))"#,
    ] {
        assert_eq!(file_scope_events(contents), vec![Event {
            range: range_of(contents, "TRUE"),
            kind: EventKind::Coercion {
                from: AtomicKind::Logical,
                to: AtomicKind::Character,
            },
        }]);
    }
}

#[test]
fn skipped_captures_record_no_coercions() {
    for contents in [
        r#"s <- FALSE; bquote(f(..(c(TRUE, "a"))), splice = s)"#,
        r#"if (flag) quote <- identity; quote(c(TRUE, "a"))"#,
        r#"x %>% quote(c(TRUE, "a"))"#,
        r#"x |> base::source(nonexistent = c(TRUE, "a"))"#,
    ] {
        assert_eq!(file_scope_events(contents), Vec::new());
    }
}

#[test]
fn only_certain_callees_record_coercions() {
    let contents = r#"with(df, c(TRUE, "a"))"#;
    assert_eq!(
        scope_events_at(contents, range_of(contents, "TRUE").start()),
        vec![]
    );
    assert_eq!(
        file_scope_events(r#"if (flag) c <- rev; c(TRUE, "a")"#),
        vec![]
    );

    // The outer call is uncertain, but the qualified argument still coerces.
    let contents = r#"with(df, c(1L, base::c(TRUE, "a")))"#;
    let range = range_of(contents, "TRUE");
    assert_eq!(scope_events_at(contents, range.start()), vec![Event {
        range,
        kind: EventKind::Coercion {
            from: AtomicKind::Logical,
            to: AtomicKind::Character,
        },
    }]);
}

#[test]
fn a_union_records_only_the_coercion_in_its_argument() {
    let contents = "g <- if (flag) c else stop; g(c(TRUE, 1L), 'x')";
    assert_eq!(file_scope_events(contents), vec![Event {
        range: range_of(contents, "TRUE"),
        kind: EventKind::Coercion {
            from: AtomicKind::Logical,
            to: AtomicKind::Integer,
        },
    }]);
    let contents = "g <- c; g(TRUE, 1L)";
    assert_eq!(file_scope_events(contents), vec![Event {
        range: range_of(contents, "TRUE"),
        kind: EventKind::Coercion {
            from: AtomicKind::Logical,
            to: AtomicKind::Integer,
        },
    }]);
}
