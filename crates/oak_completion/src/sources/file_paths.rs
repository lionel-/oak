//! Directory entries for a path typed in a string.

use std::path::Path;

use oak_core::string::decode_string_prefix;
use oak_db::Db;
use oak_db::File;
use oak_ide::file_path_completions;
use stdext::result::ResultExt;

use crate::answer::Candidates;
use crate::answer::Exactness;
use crate::answer::Fit;
use crate::answer::NameShape;
use crate::answer::Origin;
use crate::answer::Reach;
use crate::answer::Relevance;
use crate::answer::Source;
use crate::context::StringToken;
use crate::item::ItemBuilder;

/// Lists directory entries using the decoded string prefix up to the cursor.
/// A missing closing quote is accepted, and text after the cursor cannot
/// select the directory. Invalid escapes or unreadable directories yield
/// no items.
pub(crate) fn add_entries(
    db: &dyn Db,
    file: File,
    token: &StringToken,
    fallback_dir: Option<&Path>,
    items: &ItemBuilder,
    out: &mut Candidates,
) {
    let Some(prefix) = decode_string_prefix(&token.prefix) else {
        return;
    };

    let entries = match file_path_completions(db, file, &prefix, fallback_dir) {
        Ok(entries) => entries,
        Err(err) => {
            log::error!("Can't list file path completions for {prefix:?}: {err:?}");
            return;
        },
    };

    for entry in entries {
        let shape = NameShape::of(&entry.name);
        let Some(item) = items.file_path(entry).log_err() else {
            continue;
        };

        let relevance = Relevance {
            fit: Fit::Specific,
            exact: Exactness::Partial,
            reach: Reach::Visible,
            shape,
            origin: Origin::File,
        };
        out.push(Source::FilePaths, relevance, item);
    }
}
