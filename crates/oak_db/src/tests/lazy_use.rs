//! Look a name up at a lazy use, the way features look up a name in a function
//! body.

use biome_rowan::TextSize;
use salsa::Setter;

use crate::tests::test_db::TestDb;
use crate::File;

/// Append `function() <name>` to the text of `file` and return the offset of
/// that use of `name`, for [`File::resolve_at()`].
///
/// A function body runs after the file has finished, so the use sees the
/// file's end-of-file state: its own top-level bindings and, past them, what
/// its sourcing files, package and search path supply.
pub(super) fn append_lazy_use(db: &mut TestDb, file: File, name: &str) -> TextSize {
    let mut text = file.source_text(db).clone();
    text.push_str("\nfunction() ");
    let offset = TextSize::from(text.len() as u32);
    text.push_str(name);
    text.push('\n');
    file.set_source_text_override(db).to(Some(text));
    offset
}
