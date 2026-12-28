//! Shared test helpers for the oak_ide integration suite.

use std::path::Path;

use aether_path::FilePath;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::DbInputs;
use oak_db::EnvironmentStatus;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_db::PackageFiles;
use oak_db::Root;
use oak_db::RootKind;
use oak_db::SourceDb;
use oak_ide::call_site_at;
use oak_ide::CallArgument;
use oak_ide::CallSite;
use oak_ide::FileRange;
use oak_ide::RenameEdit;
use oak_package_metadata::namespace::Namespace;
use oak_scan::DbScan;
use salsa::Setter;
use stdext::SortedVec;
use url::Url;

pub fn file_url(name: &str) -> Url {
    // `Url::to_file_path` on Windows requires a drive-letter prefix, so
    // synthesize one for tests. Linux is happy with rootless paths.
    if cfg!(windows) {
        Url::parse(&format!("file:///C:/project/R/{name}")).unwrap()
    } else {
        Url::parse(&format!("file:///project/R/{name}")).unwrap()
    }
}

pub fn lib_url(name: &str) -> Url {
    Url::parse(&format!("file:///library/{name}")).unwrap()
}

pub fn workspace_url(name: &str) -> Url {
    Url::parse(&format!("file:///workspace/{name}")).unwrap()
}

/// A file outside the workspace, so lookup uses the default environment.
pub fn scratch_file(db: &OakDatabase) -> File {
    File::new(
        db,
        FilePath::from_url(&file_url("scratch.R")),
        FileRevision::zero(),
        None,
        None,
    )
}

pub fn upsert(db: &mut OakDatabase, name: &str, contents: &str) -> File {
    db.upsert_editor(FilePath::from_url(&file_url(name)), contents.to_string())
}

pub fn cell_url(notebook: &str, handle: usize) -> Url {
    Url::parse(&format!(
        "vscode-notebook-cell:/project/R/{notebook}#W{handle}s"
    ))
    .unwrap()
}

pub fn open_notebook(db: &mut OakDatabase, notebook: &str, sources: &[&str]) -> Vec<File> {
    let handles: Vec<usize> = (0..sources.len()).collect();
    open_notebook_with_handles(db, notebook, &handles, sources)
}

pub fn open_notebook_with_handles(
    db: &mut OakDatabase,
    notebook: &str,
    handles: &[usize],
    sources: &[&str],
) -> Vec<File> {
    let cells: Vec<File> = handles
        .iter()
        .zip(sources)
        .map(|(&handle, contents)| {
            db.upsert_editor(
                FilePath::from_url(&cell_url(notebook, handle)),
                contents.to_string(),
            )
        })
        .collect();
    db.set_notebook_cells(FilePath::from_url(&file_url(notebook)), cells.clone());
    cells
}

pub fn offset_of(db: &OakDatabase, file: File, needle: &str) -> TextSize {
    TextSize::from(file.source_text(db).rfind(needle).unwrap() as u32)
}

/// The last occurrence of `needle` not immediately preceded by `:`.
/// This skips `foo` in `pkg::foo` when looking for a bare name.
pub fn last_unqualified_offset(db: &OakDatabase, file: File, needle: &str) -> TextSize {
    let text = file.source_text(db);
    let (start, _) = text
        .rmatch_indices(needle)
        .find(|(start, _)| !text[..*start].ends_with(':'))
        .unwrap();
    TextSize::from(start as u32)
}

pub fn offset(n: u32) -> TextSize {
    TextSize::from(n)
}

pub fn range(start: u32, end: u32) -> TextRange {
    TextRange::new(TextSize::from(start), TextSize::from(end))
}

/// Project results to in-file ranges (single-file tests).
pub fn ranges(refs: &[FileRange]) -> Vec<TextRange> {
    refs.iter().map(|r| r.range).collect()
}

/// Project results to `(file, range)` pairs (cross-file tests).
pub fn pairs(refs: &[FileRange]) -> Vec<(File, TextRange)> {
    refs.iter().map(|r| (r.file, r.range)).collect()
}

/// Project rename edits to in-file ranges (single-file tests).
pub fn edit_ranges(edits: &[RenameEdit]) -> Vec<TextRange> {
    edits.iter().map(|e| e.range).collect()
}

/// Project rename edits to `(file, range)` pairs (cross-file tests).
pub fn edit_pairs(edits: &[RenameEdit]) -> Vec<(File, TextRange)> {
    edits.iter().map(|e| (e.file, e.range)).collect()
}

/// The text of `file` after its edits, which must be in source order without
/// overlaps.
pub fn edited_text(db: &OakDatabase, file: File, edits: &[RenameEdit]) -> String {
    let source = file.source_text(db);
    let mut text = String::new();
    let mut end = 0;
    for edit in edits.iter().filter(|edit| edit.file == file) {
        let start = usize::from(edit.range.start());
        assert!(end <= start);
        text.push_str(&source[end..start]);
        text.push_str(&edit.new_text);
        end = usize::from(edit.range.end());
    }
    text.push_str(&source[end..]);
    text
}

pub fn place_in_workspace_scripts(db: &mut OakDatabase, files: Vec<File>) {
    // Root path must be an ancestor of the files' URLs (see `file_url`), as a
    // real scan guarantees: `File::root` resolves an unpackaged file to the
    // root whose scan reached it, and `source()` anchoring reads that root's
    // path.
    let raw = if cfg!(windows) {
        "file:///C:/project/R/"
    } else {
        "file:///project/R/"
    };
    let url = FilePath::from_url(&Url::parse(raw).unwrap());
    let root = Root::new(db, url, RootKind::Workspace, files, vec![], vec![]);
    db.workspace_roots().set_roots(db).to(vec![root]);
}

/// Install `name` as a library package exporting `exports`, with one file at
/// `R/{file_name}`. Returns the package file.
pub fn install_library_package(
    db: &mut OakDatabase,
    name: &str,
    exports: &[&str],
    file_name: &str,
    contents: &str,
) -> File {
    let files = install_pkg(db, RootKind::Library, name, exports, &[(
        file_name, contents,
    )]);
    files[0]
}

/// Install library packages as `install_library_package()` does, each with a
/// `DESCRIPTION` in `dir` that declares `depends`. A package with `contents`
/// exports `foo` from `R/foo.R`; one with empty `contents` exports nothing.
/// The other helpers leave
/// `DESCRIPTION` unreadable, so an attach of their packages has an unknown
/// `Depends` closure and an eager attach lookup reaches a gap in front of
/// it. Returns each package's file in input order.
pub fn install_described_library_packages(
    db: &mut OakDatabase,
    dir: &Path,
    packages: &[(&str, &str, &str)],
) -> Vec<File> {
    packages
        .iter()
        .map(|&(name, depends, contents)| {
            let exports: &[&str] = if contents.is_empty() { &[] } else { &["foo"] };
            let file = install_library_package(db, name, exports, "foo.R", contents);
            let Some(package) = file.package(db) else {
                panic!("`{name}` has no package");
            };
            let package_dir = dir.join(name);
            let description = package_dir.join("DESCRIPTION");
            let mut text = format!("Package: {name}\nVersion: 1.0\n");
            if !depends.is_empty() {
                text.push_str(&format!("Depends: {depends}\n"));
            }
            if let Err(err) = std::fs::create_dir_all(&package_dir)
                .and_then(|()| std::fs::write(&description, text))
            {
                panic!("Can't write `{}`: {err:?}", description.display());
            }
            let Some(path) = FilePath::from_path_buf(description) else {
                panic!("`DESCRIPTION` path is not a file path");
            };
            package.set_description_path(db).to(path);
            file
        })
        .collect()
}

/// Install a library package with `files` under `R/`. Returns files in input
/// order.
pub fn install_library_package_files(
    db: &mut OakDatabase,
    name: &str,
    exports: &[&str],
    files: &[(&str, &str)],
) -> Vec<File> {
    install_pkg(db, RootKind::Library, name, exports, files)
}

/// Install `name` as a workspace package exporting `exports`, with one file at
/// `R/{file_name}`. Returns the package file.
pub fn install_workspace_package(
    db: &mut OakDatabase,
    name: &str,
    exports: &[&str],
    file_name: &str,
    contents: &str,
) -> File {
    let files = install_pkg(db, RootKind::Workspace, name, exports, &[(
        file_name, contents,
    )]);
    files[0]
}

/// Install a workspace package with `files` under `R/`. Returns files in input
/// order.
pub fn install_workspace_package_files(
    db: &mut OakDatabase,
    name: &str,
    exports: &[&str],
    files: &[(&str, &str)],
) -> Vec<File> {
    install_pkg(db, RootKind::Workspace, name, exports, files)
}

/// Add a workspace package with `files` under `R/` in a root of its own,
/// keeping the workspace roots already installed. `namespace` is the text of
/// its `NAMESPACE` file. Returns files in input order.
pub fn add_workspace_package(
    db: &mut OakDatabase,
    name: &str,
    namespace: &str,
    files: &[(&str, &str)],
) -> Vec<File> {
    let namespace = Namespace::parse(namespace).unwrap();
    let (root, files) = new_pkg_root(db, RootKind::Workspace, name, namespace, files);
    let mut roots = db.workspace_roots().roots(db).clone();
    roots.push(root);
    db.workspace_roots().set_roots(db).to(roots);
    files
}

/// Like [`add_workspace_package()`], but in a library that the default
/// environment lists.
pub fn add_library_package(
    db: &mut OakDatabase,
    name: &str,
    namespace: &str,
    files: &[(&str, &str)],
) {
    let namespace = Namespace::parse(namespace).unwrap();
    let (root, _) = new_pkg_root(db, RootKind::Library, name, namespace, files);
    add_library_root(db, root);
}

fn add_library_root(db: &mut OakDatabase, root: Root) {
    let mut roots = db.library_roots().roots(db).clone();
    roots.push(root);
    db.default_environment()
        .set_status(db)
        .to(EnvironmentStatus::Resolved(roots.clone()));
    db.library_roots().set_roots(db).to(roots);
}

fn install_pkg(
    db: &mut OakDatabase,
    kind: RootKind,
    name: &str,
    exports: &[&str],
    sources: &[(&str, &str)],
) -> Vec<File> {
    let namespace = Namespace {
        exports: SortedVec::from_vec(exports.iter().map(|s| s.to_string()).collect()),
        ..Default::default()
    };
    let (root, files) = new_pkg_root(db, kind, name, namespace, sources);
    match kind {
        // Append rather than replace, so a test can install several library
        // packages into the database. Also list them in the default environment
        // so lookups from scratch files can find them.
        RootKind::Library => add_library_root(db, root),
        RootKind::Workspace => {
            db.workspace_roots().set_roots(db).to(vec![root]);
        },
    };
    files
}

fn new_pkg_root(
    db: &mut OakDatabase,
    kind: RootKind,
    name: &str,
    namespace: Namespace,
    sources: &[(&str, &str)],
) -> (Root, Vec<File>) {
    let (pkg_url, root_url) = match kind {
        RootKind::Library => (lib_url(&format!("{name}/DESCRIPTION")), lib_url(name)),
        RootKind::Workspace => (
            workspace_url(&format!("{name}/DESCRIPTION")),
            workspace_url(name),
        ),
    };
    let file_url = |file_name: &str| match kind {
        RootKind::Library => lib_url(&format!("{name}/R/{file_name}")),
        RootKind::Workspace => workspace_url(&format!("{name}/R/{file_name}")),
    };
    let pkg = Package::new(
        db,
        FilePath::from_url(&pkg_url),
        name.to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(namespace),
        PackageFiles::default(),
        Vec::new(),
    );
    let files: Vec<File> = sources
        .iter()
        .map(|&(file_name, contents)| {
            File::new(
                db,
                FilePath::from_url(&file_url(file_name)),
                FileRevision::zero(),
                Some(contents.to_string()),
                Some(pkg),
            )
        })
        .collect();
    pkg.set_source_files(db, files.clone());
    let root = Root::new(
        db,
        FilePath::from_url(&root_url),
        kind,
        Vec::new(),
        vec![pkg],
        Vec::new(),
    );
    (root, files)
}

pub fn call_site_at_cursor(code: &str) -> Option<CallSite> {
    let mut db = OakDatabase::new();
    let (file, cursor) = upsert_at_cursor(&mut db, code);
    call_site_at(&file.syntax_tree(&db), cursor)
}

/// Upserts `code` as `test.R` without its `<|>` cursor marker, and returns
/// the cursor's offset.
pub fn upsert_at_cursor(db: &mut OakDatabase, code: &str) -> (File, TextSize) {
    const CURSOR: &str = "<|>";
    let Some(cursor) = code.find(CURSOR) else {
        panic!("no cursor in {code:?}");
    };
    let text = code.replacen(CURSOR, "", 1);
    let file = upsert(db, "test.R", &text);
    (file, offset(cursor as u32))
}

pub fn argument(name: Option<&str>, value: Option<&str>, start: u32, end: u32) -> CallArgument {
    CallArgument {
        name: name.map(str::to_string),
        value: value.map(str::to_string),
        range: range(start, end),
    }
}

/// The package named `name` as the default environment sees it, for tests
/// whose libraries come from `set_library_paths()` or that only use
/// workspace packages.
pub fn default_package(db: &dyn SourceDb, name: &str) -> Option<Package> {
    db.default_environment().package_by_name(db, name)
}
