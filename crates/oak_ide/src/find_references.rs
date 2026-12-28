use std::collections::BTreeMap;
use std::collections::HashSet;

use biome_rowan::TextSize;
use oak_db::all_used_files;
use oak_db::navigation_targets;
use oak_db::workspace_files;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Identifier;
use oak_db::MemberKind;
use oak_db::Name;
use oak_db::NamespaceVisibility;
use oak_db::Package;
use oak_db::Resolution;
use oak_db::RootKind;
use oak_index::semantic_index::DefinitionKind;
use oak_index::ScopeId;
use oak_semantic::ResolvedCursor;
use oak_semantic::Resolver;

use crate::rename::ensure_editable_definitions;
use crate::rename::ensure_editable_use;
use crate::rename::ensure_parameters_stay_local;
use crate::rename::Renamable;
use crate::FileRange;

/// Find all references to the symbol at `offset` in `file`.
///
/// A use matches if it shares a reaching definition with the cursor. A
/// `pkg::sym` cursor on a package we know about resolves `sym` to its
/// definition and runs the same confirmation path. Member-name cursors (`$`/`@`
/// RHS) and `pkg::sym` cursors on an unknown package fall back to a structural
/// cross-file scan.
pub fn find_references(
    db: &dyn Db,
    file: File,
    offset: TextSize,
    include_declaration: bool,
) -> Vec<FileRange> {
    let Some(identifier) = Identifier::classify(db, file, offset) else {
        return Vec::new();
    };

    let mut refs = match identifier {
        Identifier::Variable { name, range } => {
            let cursor = Resolver::new(db).resolve_at(file, range.start());
            collect_definition_references(
                db,
                file,
                name,
                &cursor.linked().definitions,
                include_declaration,
                Some(&cursor),
            )
        },
        Identifier::Member { name, kind, .. } => {
            find_member_references(db, file, name.text(db).as_str(), kind)
        },
        Identifier::NamespaceAccess {
            package,
            name,
            visibility,
            ..
        } => find_namespace_references(db, file, package, name, visibility, include_declaration),
    };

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
pub(crate) fn is_library_file(db: &dyn Db, file: File) -> bool {
    file.root(db)
        .is_some_and(|root| root.kind(db) == RootKind::Library)
}

#[derive(Default)]
pub(crate) struct RenameSites<'db> {
    /// Unsorted, possibly with duplicates.
    pub(crate) sites: Vec<FileRange>,
    /// The parameter among the linked definitions, wherever the cursor is.
    pub(crate) parameter: Option<Definition<'db>>,
}

/// A replacement root links its write as well as the definitions it reads.
/// Start with both, even if the root reads no binding.
pub(crate) fn rename_sites<'db>(
    db: &'db dyn Db,
    file: File,
    variable: Renamable<'db>,
) -> anyhow::Result<RenameSites<'db>> {
    let mut targets = variable.definitions;
    if let Some(write) = file.replacement_rooted_at(db, variable.name, variable.range) {
        ensure_editable_definitions(db, &[write])?;
        targets.push(write);
    }
    if targets.is_empty() {
        return Ok(RenameSites::default());
    }
    let mut results = linked_uses(db, file, variable.name, &mut targets, &variable.cursor)?;
    let parameter = ensure_parameters_stay_local(db, variable.name, &targets)?;
    // A replacement may acquire an origin only through a later use.
    if targets
        .iter()
        .all(|&definition| is_replacement(db, definition))
    {
        return Ok(RenameSites::default());
    }
    add_declarations(db, &targets, &mut results);
    Ok(RenameSites {
        sites: results,
        parameter,
    })
}

/// References use direct intersection, not the transitive rename closure.
fn collect_definition_references<'db>(
    db: &'db dyn Db,
    file: File,
    name: Name<'db>,
    target_defs: &[Definition<'db>],
    include_declaration: bool,
    cursor: Option<&ResolvedCursor<'db>>,
) -> Vec<FileRange> {
    let targets = navigation_targets(db, target_defs.iter().copied()).origins;
    if targets.is_empty() {
        return Vec::new();
    }
    let mut results = reaching_uses(db, file, name, &targets, cursor);
    if !is_locally_scoped(db, &targets) {
        let packages = target_packages(db, &targets);
        collect_package_qualified_uses(db, file, packages, name, &mut results);
    }
    if include_declaration {
        add_declarations(db, &targets, &mut results);
    }
    sort_file_ranges(&mut results, db, file);
    results
}

fn add_declarations(db: &dyn Db, targets: &[Definition], results: &mut Vec<FileRange>) {
    for &def in targets {
        // A replacement's name is its root, which the uses already list.
        if is_replacement(db, def) {
            continue;
        }
        if let Some(range) = def.name_range(db) {
            results.push(FileRange {
                file: def.file(db),
                range,
            });
        }
    }
}

fn is_replacement(db: &dyn Db, def: Definition<'_>) -> bool {
    matches!(def.kind(db), DefinitionKind::Replacement { .. })
}

/// The uses of `name` that may resolve to one of `target_defs`, both traced
/// through replacement writes.
fn reaching_uses<'db>(
    db: &'db dyn Db,
    file: File,
    name: Name<'db>,
    target_defs: &[Definition<'db>],
    cursor: Option<&ResolvedCursor<'db>>,
) -> Vec<FileRange> {
    let targets: HashSet<Definition<'db>> = target_defs.iter().copied().collect();
    let mut results = Vec::new();

    let resolver = Resolver::new(db);
    let cursor_package = file.package(db);
    for file in reference_files(db, file, name, target_defs) {
        if is_library_file(db, file) && file.package(db) != cursor_package {
            continue;
        }
        for resolved in resolver.resolve_uses_of(file, name, cursor) {
            let origins = navigation_targets(db, resolved.resolution.definitions).origins;
            if origins.iter().any(|origin| targets.contains(origin)) {
                results.push(FileRange {
                    file,
                    range: resolved.range,
                });
            }
        }
    }

    results
}

/// Follow workspace uses of `name` until none adds a definition to
/// `target_defs`. An installed definition prevents the rename. Installed
/// uses neither link definitions nor contribute edits.
///
/// A replacement write's root use links the write itself with the
/// definitions the root resolves to. Uses resolve without tracing
/// replacements, so in `x <- 1; x$a <- 2; x$b <- 3` the root of `x$b`
/// resolves to the write `x$a`, whose own root links it to `x <- 1`.
///
/// A qualified use `p::x` is linked like a bare use, through what
/// [`Package::resolve()`] returns for `x` in `p`. After
/// `if (c) x <- 1 else x <- 2` in `p`, it links both bindings. A package is
/// considered once it is one of the [`target_packages()`], and links only
/// when some `p::x` or `p:::x` site selects it: without one, the two
/// bindings stay apart unless a bare use links them. A file-scope
/// write `x$a <- 2` in `p` joins the targets through its root, but a later
/// `x <- 10` in `p` is what `p::x` names, so `p::x` doesn't link the write
/// unless `x <- 10` is a target too.
///
/// Each use and each package is resolved once. A use that meets no target
/// yet is kept for later rounds, since a later use may add one of its
/// definitions. A search confined to the cursor file expands to the
/// workspace if a file-scope definition joins the targets.
fn linked_uses<'db>(
    db: &'db dyn Db,
    file: File,
    name: Name<'db>,
    target_defs: &mut Vec<Definition<'db>>,
    cursor: &ResolvedCursor<'db>,
) -> anyhow::Result<Vec<FileRange>> {
    let resolver = Resolver::new(db);
    let mut targets: HashSet<Definition<'db>> = target_defs.iter().copied().collect();
    let mut searched_files: HashSet<File> = HashSet::new();
    let mut searched_packages: HashSet<Package> = HashSet::new();
    let mut searched_targets = 0;
    let mut unmatched: Vec<(LinkedSite, Resolution<'db>)> = Vec::new();
    let mut matched = Vec::new();
    let mut qualified_files = Vec::new();
    let text = name.text(db).as_str();
    let mut locally_scoped = is_locally_scoped(db, target_defs);
    let mut candidate_files = if locally_scoped {
        std::slice::from_ref(&file).iter()
    } else {
        workspace_files(db).iter()
    };

    loop {
        for &candidate_file in &mut candidate_files {
            if !searched_files.insert(candidate_file) {
                continue;
            }
            let source = candidate_file.source_text(db);
            if source.contains(text) {
                qualified_files.push(candidate_file);
            } else if !locally_scoped && !has_name_escape(source) {
                continue;
            }
            for resolved in resolver.resolve_uses_of(candidate_file, name, Some(cursor)) {
                let site = FileRange {
                    file: candidate_file,
                    range: resolved.range,
                };
                let mut linked = resolved.resolution;
                linked.definitions.extend(resolved.replacement);
                unmatched.push((LinkedSite::Use(site), linked));
            }
        }

        for package in target_packages(db, &target_defs[searched_targets..]) {
            if !searched_packages.insert(package) {
                continue;
            }
            let sites = package_qualified_uses(db, &qualified_files, package, name);
            if sites.is_empty() {
                continue;
            }
            let linked = package.resolve(db, name, NamespaceVisibility::Internal);
            unmatched.push((LinkedSite::Qualified(sites), Resolution {
                definitions: linked,
                ..Resolution::default()
            }));
        }
        searched_targets = target_defs.len();

        let mut added = false;
        let mut pending = Vec::new();
        for (site, linked) in unmatched.drain(..) {
            if !linked.definitions.iter().any(|def| targets.contains(def)) {
                pending.push((site, linked));
                continue;
            }
            ensure_editable_use(db, name, &linked)?;
            ensure_editable_definitions(db, &linked.definitions)?;
            for def in linked.definitions {
                if targets.insert(def) {
                    target_defs.push(def);
                    added = true;
                }
            }
            match site {
                LinkedSite::Use(site) => matched.push(site),
                LinkedSite::Qualified(sites) => matched.extend(sites),
            }
        }
        unmatched = pending;
        if !added {
            break;
        }

        if locally_scoped && !is_locally_scoped(db, target_defs) {
            locally_scoped = false;
            candidate_files = workspace_files(db).iter();
        }
    }

    Ok(matched)
}

/// A site that links the definitions it may resolve to in [`linked_uses()`].
enum LinkedSite {
    Use(FileRange),
    /// The `p::name` and `p:::name` sites that select one package. Never
    /// empty.
    Qualified(Vec<FileRange>),
}

/// The `package::name` and `package:::name` sites in `files` whose file
/// resolves `package` to this copy.
fn package_qualified_uses<'db>(
    db: &'db dyn Db,
    files: &[File],
    package: Package,
    name: Name<'db>,
) -> Vec<FileRange> {
    let mut sites = Vec::new();
    collect_namespace_uses(
        db,
        files,
        package.name(db).as_str(),
        name.text(db).as_str(),
        &[Some(package)],
        &mut sites,
    );
    sites
}

fn is_locally_scoped(db: &dyn Db, target_defs: &[Definition<'_>]) -> bool {
    let file_scope = ScopeId::from(0);
    target_defs.iter().all(|d| d.scope(db) != file_scope)
}

fn reference_files<'db>(
    db: &'db dyn Db,
    file: File,
    name: Name<'db>,
    target_defs: &[Definition<'db>],
) -> Vec<File> {
    if is_locally_scoped(db, target_defs) {
        vec![file]
    } else {
        let text = name.text(db).as_str();
        matching_files(db, file, |source| {
            source.contains(text) || has_name_escape(source)
        })
    }
}

/// The packages whose `pkg::name` names the binding of `target_defs`: those
/// owning a file-scope definition among them.
///
/// Only file-scope definitions bind the package-level name. A local binding
/// can join the targets through a shared use, as when the root of
/// `local({ if (flag) x <- 1; x$a <- 2 })` in package `p` may read `q`'s
/// imported `x`, but that doesn't make `p::x` the same symbol.
fn target_packages<'db>(db: &'db dyn Db, target_defs: &[Definition<'db>]) -> Vec<Package> {
    let file_scope = ScopeId::from(0);
    target_defs
        .iter()
        .filter(|def| def.scope(db) == file_scope)
        .filter_map(|def| def.file(db).package(db))
        .collect()
}

/// Add `pkg::name` / `pkg:::name` sites for these package-level bindings.
///
/// Bare `name` and `pkg::name` are the same symbol when `name` is defined in
/// package `pkg`, so a reference search from the bare name should surface the
/// qualified sites too. We scan structurally. The `pkg::` text alone doesn't
/// confirm the symbol: each site's file resolves `pkg` in its own
/// environment, and the site counts only when that selects one of
/// `packages`.
///
/// The packages can include several installed copies of one package, e.g.
/// when a helper sourced from two environments resolves a bare name in each.
/// A qualified site that selects any of these copies is a reference.
///
/// The reverse direction (cursor on `pkg::name` also finding bare `name`) runs
/// through [`find_namespace_references`], which resolves `name` in `pkg` and
/// hands the definitions to `collect_definition_references`.
fn collect_package_qualified_uses<'db>(
    db: &'db dyn Db,
    cursor_file: File,
    packages: impl IntoIterator<Item = Package>,
    name: Name<'db>,
    results: &mut Vec<FileRange>,
) {
    let mut copies: BTreeMap<&str, Vec<Option<Package>>> = BTreeMap::new();
    for package in packages {
        let copies = copies.entry(package.name(db).as_str()).or_default();
        if !copies.contains(&Some(package)) {
            copies.push(Some(package));
        }
    }
    if copies.is_empty() {
        return;
    }
    let name = name.text(db).as_str();
    let files = all_matching_files(db, cursor_file, name);
    for (package, targets) in copies {
        collect_namespace_uses(db, &files, package, name, &targets, results);
    }
}

/// Collect `package::name` and `package:::name` sites whose
/// [`File::environment()`] resolves `package` to one of `targets`. The same
/// name can select different installed copies in different files. A `None`
/// target keeps sites where lookup also fails.
fn collect_namespace_uses(
    db: &dyn Db,
    files: &[File],
    package: &str,
    name: &str,
    targets: &[Option<Package>],
    results: &mut Vec<FileRange>,
) {
    for &file in files {
        let ranges = file.namespace_uses_of(db, package, name);
        if ranges.is_empty() {
            continue;
        }
        if !targets.contains(&file.package_by_name(db, package)) {
            continue;
        }
        results.extend(ranges.into_iter().map(|range| FileRange { file, range }));
    }
}

fn find_member_references(db: &dyn Db, file: File, name: &str, kind: MemberKind) -> Vec<FileRange> {
    let mut results = Vec::new();

    for file in all_matching_files(db, file, name) {
        for range in file.member_uses_of(db, name, kind) {
            results.push(FileRange { file, range });
        }
    }

    sort_file_ranges(&mut results, db, file);
    results
}

/// References for a `pkg::name` cursor.
///
/// For a known `pkg` (a workspace or installed package in the db), reference
/// searches include unexported bindings for both `::` and `:::`. `Internal`
/// visibility finds those bindings but does not follow `importFrom()`. If
/// internal lookup finds no definition, only `::` falls back to `Exported`
/// to reach re-exports. R's `:::` cannot reach names that `pkg` only imports.
///
/// `pkg` resolves in `primary`'s environment, as `::` does at runtime.
///
/// If lookup finds no package or no definition of `name`, match qualified
/// uses by text. Keep only sites that resolve `pkg` to the same copy as
/// `primary`, or that also fail to resolve `pkg`.
fn find_namespace_references<'db>(
    db: &'db dyn Db,
    primary: File,
    package: Name<'db>,
    name: Name<'db>,
    visibility: NamespaceVisibility,
    include_declaration: bool,
) -> Vec<FileRange> {
    let package = package.text(db).as_str();
    let target = primary.package_by_name(db, package);

    if let Some(target) = target {
        let mut defs = target.resolve(db, name, NamespaceVisibility::Internal);
        if defs.is_empty() && visibility == NamespaceVisibility::Exported {
            defs = target.resolve(db, name, NamespaceVisibility::Exported);
        }
        // If a replacement has no non-replacement definition, as in
        // `foo$a <- 1` with no other binding of `foo`, match qualified uses
        // by text.
        let defs = navigation_targets(db, defs).origins;
        if !defs.is_empty() {
            return collect_definition_references(
                db,
                primary,
                name,
                &defs,
                include_declaration,
                None,
            );
        }
    }

    let mut results = Vec::new();

    let name = name.text(db).as_str();
    let files = all_matching_files(db, primary, name);
    collect_namespace_uses(db, &files, package, name, &[target], &mut results);

    sort_file_ranges(&mut results, db, primary);
    results
}

/// Only bare uses include decoded string heads. A lambda or a newline
/// escape is not evidence that the file could contain the missing name.
fn has_name_escape(source: &str) -> bool {
    source.split('\\').skip(1).any(|tail| {
        matches!(
            tail.as_bytes().first(),
            Some(b'x' | b'u' | b'U' | b'0'..=b'7')
        )
    })
}

fn all_matching_files(db: &dyn Db, cursor_file: File, text: &str) -> Vec<File> {
    matching_files(db, cursor_file, |source| source.contains(text))
}

/// Searches the workspace, its dependencies, and `cursor_file`'s package.
///
/// The cursor package may not be a workspace dependency, but references within
/// it must still be found.
fn matching_files(db: &dyn Db, cursor_file: File, matches: impl Fn(&str) -> bool) -> Vec<File> {
    let cursor_package_files = cursor_file
        .package(db)
        .into_iter()
        .flat_map(|package| package.files(db).iter().chain(package.scripts(db)));

    let mut seen = HashSet::new();
    all_used_files(db)
        .iter()
        .chain(cursor_package_files)
        .filter(|&&file| seen.insert(file) && matches(file.source_text(db)))
        .copied()
        .collect()
}

/// Sort current file first, then other files alphabetically by URL, with
/// source order within each file. Deduplicates identical (file, range) pairs.
pub(crate) fn sort_file_ranges(ranges: &mut Vec<FileRange>, db: &dyn Db, primary: File) {
    ranges.sort_by_cached_key(|r| {
        (
            r.file != primary,
            r.file.path(db).to_url().to_string(),
            r.range.start(),
        )
    });
    ranges.dedup_by(|a, b| a.file == b.file && a.range == b.range);
}

#[cfg(test)]
mod tests {
    use aether_path::FilePath;
    use oak_db::OakDatabase;
    use oak_scan::DbScan;
    use url::Url;

    use super::all_matching_files;
    use super::has_name_escape;

    #[test]
    fn ordinary_escapes_do_not_trigger_searches() {
        let mut db = OakDatabase::new();
        let file = db.upsert_editor(
            FilePath::from_url(&Url::parse("file:///main.R").unwrap()),
            r#"g <- \(x) paste(x, "\n", "\\d+")"#.to_owned(),
        );
        assert!(!has_name_escape(file.source_text(&db)));
        assert_eq!(all_matching_files(&db, file, "rare"), []);
        for escape in [r"\x66", r"\u0066", r"\U00000066", r"\146"] {
            assert!(has_name_escape(escape));
        }
    }
}
