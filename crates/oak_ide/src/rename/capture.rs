//! Check each file where a rename changes a variable. If `oak_db` finds a
//! captured read or can't finish the check, refuse the whole rename.

use std::collections::HashSet;

use anyhow::anyhow;
use oak_core::identifier::RName;
use oak_db::CaptureCheckError;
use oak_db::Db;
use oak_db::File;
use oak_db::Name;
use oak_db::ProposedEdit;
use oak_db::ValueCapture;

use super::site_location;
use crate::RenameEdit;

/// Supply all edits grouped by file and in source order within each file.
/// `variable_files` excludes files where only argument names change.
/// In `h(width = x)`, changing `width` doesn't change the lookup of `x`.
pub(super) fn check_value_capture(
    db: &dyn Db,
    old: Name,
    new_name: &RName,
    edits: &[RenameEdit],
    variable_files: &HashSet<File>,
) -> anyhow::Result<()> {
    let old = old.text(db).as_str();
    let new = new_name.semantic();
    let refusal = |reason: String| anyhow!("Can't rename `{old}` to `{new}`: {reason}");

    for edits in edits.chunk_by(|edit, next| edit.file == next.file) {
        let file = edits[0].file;
        if !variable_files.contains(&file) {
            continue;
        }
        // Applying an edit consumes the original text through its end.
        // The next edit can't start inside that text.
        if let Some(pair) = edits
            .windows(2)
            .find(|pair| pair[0].range.end() > pair[1].range.start())
        {
            let location = site_location(db, file, Some(pair[1].range));
            return Err(refusal(format!("the edits overlap at {location}.")));
        }

        let proposed: Vec<_> = edits
            .iter()
            .map(|edit| ProposedEdit {
                range: edit.range,
                text: &edit.new_text,
            })
            .collect();
        match file.value_capture_after_edits(db, old, new, &proposed) {
            Ok(None) => {},
            Ok(Some(capture)) => return Err(refusal(capture_reason(db, file, old, new, &capture))),
            Err(error) => return Err(refusal(unchecked_reason(db, file, error))),
        }
    }
    Ok(())
}

fn capture_reason(db: &dyn Db, file: File, old: &str, new: &str, capture: &ValueCapture) -> String {
    let name = capture.read_name;
    let read = site_location(db, file, Some(capture.read));
    let write = site_location(db, file, Some(capture.write));
    if capture.has_other_writes {
        return format!("`{name}` at {read} would refer to a different variable, with possible definitions including the one at {write}.");
    }
    if name == old {
        format!("`{name}` at {read} would refer to `{new}` at {write}.")
    } else {
        format!("`{name}` at {read} would refer to the renamed variable at {write}.")
    }
}

fn unchecked_reason(db: &dyn Db, file: File, error: CaptureCheckError) -> String {
    let (event, call) = match error {
        CaptureCheckError::Denied { call } => ("reached a helper evaluation limit", call),
        CaptureCheckError::SkippedReload { call } => ("skipped a reload", call),
    };
    let location = site_location(db, file, call);
    if call.is_some() {
        format!("Oak couldn't check the renamed code because it {event} at {location}.")
    } else {
        format!("Oak couldn't check the renamed code in {location} because it {event}.")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::panic::AssertUnwindSafe;

    use aether_path::FilePath;
    use biome_rowan::TextRange;
    use biome_rowan::TextSize;
    use oak_core::identifier::RName;
    use oak_db::CaptureCheckError;
    use oak_db::File;
    use oak_db::Name;
    use oak_db::OakDatabase;
    use oak_scan::DbScan;
    use salsa::Database;
    use url::Url;

    use super::check_value_capture;
    use super::unchecked_reason;
    use crate::RenameEdit;

    const SOURCE: &str = "h <- function(width) width + size\n";

    fn file(db: &mut OakDatabase) -> File {
        let url = Url::parse("file:///project/test.R").unwrap();
        db.upsert_editor(FilePath::from_url(&url), SOURCE.to_string())
    }

    fn check(db: &OakDatabase, file: File, starts: [u32; 2]) -> anyhow::Result<()> {
        let edits = starts.map(|start| RenameEdit {
            file,
            range: TextRange::at(TextSize::from(start), TextSize::from(5)),
            new_text: "size".to_string(),
        });
        let new_name = RName::parse("size").unwrap();
        let old = Name::new(db, "width");
        check_value_capture(db, old, &new_name, &edits, &HashSet::from([file]))
    }

    #[test]
    fn test_edits_out_of_order_are_an_error() {
        let mut db = OakDatabase::new();
        let file = file(&mut db);
        assert_eq!(
            check(&db, file, [14, 21]).unwrap_err().to_string(),
            "Can't rename `width` to `size`: `size` at test.R:1:30 would refer to the renamed variable at test.R:1:15."
        );
        for (starts, location) in [([21, 14], "test.R:1:15"), ([14, 16], "test.R:1:17")] {
            assert_eq!(
                check(&db, file, starts).unwrap_err().to_string(),
                format!("Can't rename `width` to `size`: the edits overlap at {location}.")
            );
        }
    }

    /// If Oak can't map the call back to the original text, the error names
    /// the file without a line or column.
    #[test]
    fn test_an_error_without_an_original_call_names_the_file() {
        let mut db = OakDatabase::new();
        let file = file(&mut db);
        let errors = [
            CaptureCheckError::Denied { call: None },
            CaptureCheckError::SkippedReload { call: None },
        ];
        assert_eq!(errors.map(|error| unchecked_reason(&db, file, error)), [
            "Oak couldn't check the renamed code in test.R because it reached a helper evaluation limit.",
            "Oak couldn't check the renamed code in test.R because it skipped a reload.",
        ]);
    }

    /// Cancellation must interrupt the check even with a cached file index.
    #[test]
    fn test_a_cancelled_check_gives_no_answer() {
        let mut db = OakDatabase::new();
        let file = file(&mut db);
        assert!(check(&db, file, [14, 21]).is_err());
        db.cancellation_token().cancel();
        let outcome = salsa::Cancelled::catch(AssertUnwindSafe(|| check(&db, file, [14, 21])));
        assert!(matches!(outcome, Err(salsa::Cancelled::Local)));
    }
}
