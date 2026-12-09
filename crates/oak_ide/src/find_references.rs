use std::collections::BTreeMap;
use std::collections::HashSet;

use biome_rowan::TextSize;
use oak_db::all_used_files;
use oak_db::trace_replacements;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Identifier;
use oak_db::MemberKind;
use oak_db::Name;
use oak_db::NamespaceVisibility;
use oak_db::Package;
use oak_db::RootKind;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::ScopeId;

use crate::rename::ensure_editable_definitions;
use crate::FileRange;

/// Find all references to the symbol at `offset` in `file`.
///
/// Uses `resolve_at()` to confirm each candidate: a textual mention of the same
/// name is only included when it resolves to the same definition set. A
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
    // Only `Targets::Linked` can fail.
    match references(db, file, offset, include_declaration, Targets::Reaching) {
        Ok(refs) => refs,
        Err(err) => {
            log::error!("Can't find references: {err:?}");
            Vec::new()
        },
    }
}

/// The sites [`crate::rename()`] edits: references with declarations, with
/// targets widened by [`Targets::Linked`].
///
/// Errors when widening reaches a definition in an installed package. Its
/// declaration would be dropped from the sites while the uses that read it
/// are edited, so those uses would no longer read it.
pub(crate) fn rename_sites(
    db: &dyn Db,
    file: File,
    offset: TextSize,
) -> anyhow::Result<Vec<FileRange>> {
    references(db, file, offset, true, Targets::Linked)
}

/// Which definitions [`collect_definition_references()`] searches for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Targets {
    /// The definitions the cursor resolves to, traced through replacement
    /// writes. A use matches when it may resolve to any of them.
    Reaching,
    /// The definitions linked to the cursor's through uses: a use that may
    /// resolve to a target makes every definition it may resolve to a
    /// target, until no use adds one. After `if (c) x <- 1 else x <- 2`, a
    /// use of `x` reads either binding, so renaming one must rename the
    /// other to keep the use valid. A replacement write such as `x$a <- v`
    /// is a target in its own right, linked through its root use to the
    /// bindings it modifies.
    Linked,
}

fn references(
    db: &dyn Db,
    file: File,
    offset: TextSize,
    include_declaration: bool,
    targets: Targets,
) -> anyhow::Result<Vec<FileRange>> {
    let Some(identifier) = Identifier::classify(db, file, offset) else {
        return Ok(Vec::new());
    };

    let mut refs = match identifier {
        Identifier::Variable { .. } => {
            find_variable_references(db, file, offset, include_declaration, targets)?
        },
        Identifier::Member { name, kind, .. } => {
            find_member_references(db, file, name.text(db).as_str(), kind)
        },
        Identifier::NamespaceAccess {
            package,
            name,
            visibility,
            ..
        } => find_namespace_references(
            db,
            file,
            package,
            name,
            visibility,
            include_declaration,
            targets,
        )?,
    };

    // Installed-package sources are read-only, so references there are noise we
    // drop. The one exception is the package the cursor sits in: when the user
    // has navigated into a library, they want references within that same
    // package. Workspace hits are on the other hand always kept.
    let cursor_package = file.package(db);
    refs.retain(|reference| {
        !is_library_file(db, reference.file) || reference.file.package(db) == cursor_package
    });

    Ok(refs)
}

/// Whether `file` belongs to an installed (library) package root.
fn is_library_file(db: &dyn Db, file: File) -> bool {
    file.root(db)
        .is_some_and(|root| root.kind(db) == RootKind::Library)
}

fn find_variable_references(
    db: &dyn Db,
    file: File,
    offset: TextSize,
    include_declaration: bool,
    targets: Targets,
) -> anyhow::Result<Vec<FileRange>> {
    let Some((name, range, mut target_defs)) = file.resolve_variable_at(db, offset) else {
        return Ok(Vec::new());
    };
    if targets == Targets::Linked {
        // `linked_uses()` links a root use to its write as well as to the
        // definitions it reads, so a cursor on the root of `x$a <- v` starts
        // from both. This matters when the root reads no binding.
        target_defs.extend(file.replacement_rooted_at(db, name, range));
    }
    collect_definition_references(db, file, name, target_defs, include_declaration, targets)
}

/// Find every reference to the binding of `target_defs`, as [`Targets`]
/// selects it.
///
/// Uses before and after a replacement write refer to the same binding. The
/// write's root is listed once as a use, not as a declaration.
fn collect_definition_references<'db>(
    db: &'db dyn Db,
    file: File,
    name: Name<'db>,
    target_defs: Vec<Definition<'db>>,
    include_declaration: bool,
    targets: Targets,
) -> anyhow::Result<Vec<FileRange>> {
    let trace = trace_replacements(db, target_defs);

    // Rust-Analyzer does a pure text search across all files, then resolves
    // each occurrences. We are more aligned with ty: we filter files by a text
    // search, but then we walk a post-parse tree. ty walks a raw AST, we walk
    // the index via `resolved_uses_of()`. The latter is more to the point.
    let (target_defs, mut results) = match targets {
        Targets::Reaching => {
            if trace.origins.is_empty() {
                return Ok(Vec::new());
            }
            let results = reaching_uses(db, file, name, &trace.origins);
            (trace.origins, results)
        },
        Targets::Linked => {
            let mut target_defs = trace.replacements;
            target_defs.extend(trace.origins);
            let results = linked_uses(db, file, name, &mut target_defs);
            // Checked on the closure rather than the trace: in
            // `if (c) { x$a <- 1; x } else x <- 2; x`, the write's root
            // reaches no binding, but the last use links the write to
            // `x <- 2`.
            if target_defs.iter().all(|&def| is_replacement(db, def)) {
                return Ok(Vec::new());
            }
            ensure_editable_definitions(db, &target_defs)?;
            (target_defs, results)
        },
    };

    // Bare `foo` and `pkg::foo` name the same binding when `foo` is a
    // package-level definition, so include the qualified sites too. Locally
    // scoped symbols (params, locals) can't be reached through `::`.
    // `linked_uses()` already includes them.
    if targets == Targets::Reaching && !is_locally_scoped(db, &target_defs) {
        let packages = target_packages(db, &target_defs);
        collect_package_qualified_uses(db, file, packages, name, &mut results);
    }

    if include_declaration {
        for &def in &target_defs {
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

    sort_file_ranges(&mut results, db, file);
    Ok(results)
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
) -> Vec<FileRange> {
    let targets: HashSet<Definition<'db>> = target_defs.iter().copied().collect();
    let mut results = Vec::new();

    for file in reference_files(db, file, name, target_defs) {
        for resolved in file.resolved_uses_of(db, name) {
            let origins = trace_replacements(db, resolved.definitions).origins;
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

/// Add to `target_defs` every definition that a use of `name` may resolve to
/// along with a target, until no use adds one, and return those uses.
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
/// definitions. The candidate files are those of [`reference_files()`],
/// which change only when a file-scope definition joins locally scoped
/// targets: then every matching file can hold a use of the name.
fn linked_uses<'db>(
    db: &'db dyn Db,
    file: File,
    name: Name<'db>,
    target_defs: &mut Vec<Definition<'db>>,
) -> Vec<FileRange> {
    let mut targets: HashSet<Definition<'db>> = target_defs.iter().copied().collect();
    let mut searched_files: HashSet<File> = HashSet::new();
    let mut searched_packages: HashSet<Package> = HashSet::new();
    let mut searched_targets = 0;
    let mut unmatched: Vec<(LinkedSite, Vec<Definition<'db>>)> = Vec::new();
    let mut matched = Vec::new();
    let mut qualified_files: Option<Vec<File>> = None;
    let mut locally_scoped = is_locally_scoped(db, target_defs);
    let mut candidate_files = reference_files(db, file, name, target_defs);

    loop {
        for candidate_file in candidate_files.drain(..) {
            if !searched_files.insert(candidate_file) {
                continue;
            }
            for resolved in candidate_file.resolved_uses_of(db, name) {
                let site = FileRange {
                    file: candidate_file,
                    range: resolved.range,
                };
                let mut linked = resolved.definitions;
                linked.extend(resolved.replacement);
                unmatched.push((LinkedSite::Use(site), linked));
            }
        }

        for package in target_packages(db, &target_defs[searched_targets..]) {
            if !searched_packages.insert(package) {
                continue;
            }
            let files = qualified_files
                .get_or_insert_with(|| all_matching_files(db, file, name.text(db).as_str()));
            let sites = package_qualified_uses(db, files, package, name);
            if sites.is_empty() {
                continue;
            }
            let linked = package.resolve(db, name, NamespaceVisibility::Internal);
            unmatched.push((LinkedSite::Qualified(sites), linked));
        }
        searched_targets = target_defs.len();

        let mut added = false;
        unmatched.retain(|(site, linked)| {
            if !linked.iter().any(|def| targets.contains(def)) {
                return true;
            }
            for &def in linked {
                if targets.insert(def) {
                    target_defs.push(def);
                    added = true;
                }
            }
            match site {
                LinkedSite::Use(site) => matched.push(site.clone()),
                LinkedSite::Qualified(sites) => matched.extend(sites.iter().cloned()),
            }
            false
        });
        if !added {
            break;
        }

        if locally_scoped && !is_locally_scoped(db, target_defs) {
            locally_scoped = false;
            candidate_files = reference_files(db, file, name, target_defs);
        }
    }

    matched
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
        all_matching_files(db, file, name.text(db).as_str())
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
    targets: Targets,
) -> anyhow::Result<Vec<FileRange>> {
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
        let defs = trace_replacements(db, defs).origins;
        if !defs.is_empty() {
            return collect_definition_references(
                db,
                primary,
                name,
                defs,
                include_declaration,
                targets,
            );
        }
    }

    let mut results = Vec::new();

    let name = name.text(db).as_str();
    let files = all_matching_files(db, primary, name);
    collect_namespace_uses(db, &files, package, name, &[target], &mut results);

    sort_file_ranges(&mut results, db, primary);
    Ok(results)
}

/// Searches the workspace, its dependencies, and `cursor_file`'s package.
///
/// The cursor package may not be a workspace dependency, but references within
/// it must still be found.
fn all_matching_files(db: &dyn Db, cursor_file: File, text: &str) -> Vec<File> {
    let cursor_package_files = cursor_file
        .package(db)
        .into_iter()
        .flat_map(|package| package.files(db).iter().chain(package.scripts(db)));

    let mut seen = HashSet::new();
    all_used_files(db)
        .iter()
        .chain(cursor_package_files)
        .filter(|&&file| seen.insert(file) && file.source_text(db).contains(text))
        .copied()
        .collect()
}

/// Sort current file first, then other files alphabetically by URL, with
/// source order within each file. Deduplicates identical (file, range) pairs.
fn sort_file_ranges(ranges: &mut Vec<FileRange>, db: &dyn Db, primary: File) {
    ranges.sort_by_cached_key(|r| {
        (
            r.file != primary,
            r.file.path(db).to_url().to_string(),
            r.range.start(),
        )
    });
    ranges.dedup_by(|a, b| a.file == b.file && a.range == b.range);
}
