use std::path::Path;

/// Non-test callers of broad `oak_db` accessors in every crate under
/// `crates/`. Ark's own snapshot can't see Oak's crates.
#[test]
fn accessor_callers() {
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");

    insta::with_settings!({description => oak_tidy::ACCESSOR_CALLERS_CHECKLIST}, {
        insta::assert_snapshot!(oak_tidy::accessor_callers(&crates_dir));
    });
}
