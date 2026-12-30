use biome_rowan::TextSize;
use oak_db::Db;
use oak_db::File;
use oak_db::RootKind;
use oak_semantic::References;
use oak_semantic::SemanticModel;

use crate::FileRange;

/// Find all references to the symbol at `offset` in `file`.
///
/// Bare uses match if they share a reaching definition with the cursor.
/// Qualified uses match by name and defining package. Member names match
/// by name and operator. If a qualified name has no definition site, the
/// search matches the same package and name across files instead.
///
/// A search from a workspace parameter also finds argument names that may
/// select it, directly or through one wrapper that forwards `...`. For
/// example, a search from `width` in `h()` can find `w` in `h(w = 10)`.
/// The name counts for each function the call may run. If the match depends
/// on an unknown `...`, Oak checks only necessary conditions.
///
/// A search can't start from an argument name. Oak doesn't follow S3
/// dispatch, so a search from a method's parameter misses argument names
/// in calls to the generic.
///
/// See [`SemanticModel::references_at()`].
pub fn find_references(
    db: &dyn Db,
    file: File,
    offset: TextSize,
    include_declaration: bool,
) -> Vec<FileRange> {
    let Some(references) = SemanticModel::new(db, file).references_at(offset) else {
        return Vec::new();
    };
    let (sites, declarations) = match references {
        References::Bound { uses, definitions } => (uses, definitions),
        References::SameSpelling { sites } => (sites, Vec::new()),
    };
    let mut refs: Vec<FileRange> = sites.into_iter().map(FileRange::from).collect();
    if include_declaration {
        refs.extend(declarations.into_iter().filter_map(|definition| {
            Some(FileRange {
                file: definition.file(db),
                range: definition.name_range(db)?,
            })
        }));
    }
    sort_file_ranges(&mut refs, db, file);

    // Installed-package sources are read-only, so references there are noise we
    // drop. The one exception is the package the cursor sits in: when the user
    // has navigated into a library, they want references within that same
    // package. Workspace hits are on the other hand always kept.
    let cursor_package = file.package(db);
    refs.retain(|reference| {
        !is_library_file(db, reference.file) || reference.file.package(db) == cursor_package
    });

    refs
}

/// Whether `file` belongs to an installed (library) package root.
fn is_library_file(db: &dyn Db, file: File) -> bool {
    file.root(db)
        .is_some_and(|root| root.kind(db) == RootKind::Library)
}

/// Sort current file first, then other files alphabetically by URL, with
/// source order within each file. Deduplicates identical (file, range) pairs.
pub(crate) fn sort_file_ranges(ranges: &mut Vec<FileRange>, db: &dyn Db, primary: File) {
    ranges.sort_by_cached_key(|range| file_range_key(db, primary, range));
    ranges.dedup_by(|a, b| a.file == b.file && a.range == b.range);
}

pub(crate) fn file_range_key(
    db: &dyn Db,
    primary: File,
    site: &FileRange,
) -> (bool, String, TextSize) {
    (
        site.file != primary,
        site.file.path(db).to_url().to_string(),
        site.range.start(),
    )
}
