use aether_path::FilePath;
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
use oak_package_metadata::namespace::Namespace;
use oak_scan::DbScan;
use oak_semantic::value_steps;
use oak_semantic::SemanticModel;
use salsa::Setter;
use stdext::SortedVec;
use url::Url;

pub fn file_url(name: &str) -> Url {
    project_url(&format!("R/{name}"))
}

/// `Url::to_file_path()` on Windows requires a drive-letter prefix.
pub fn project_url(path: &str) -> Url {
    if cfg!(windows) {
        Url::parse(&format!("file:///C:/project/{path}")).unwrap()
    } else {
        Url::parse(&format!("file:///project/{path}")).unwrap()
    }
}

pub fn upsert(db: &mut OakDatabase, name: &str, contents: &str) -> File {
    db.upsert_editor(FilePath::from_url(&file_url(name)), contents.to_string())
}

/// Creates workspace scripts from `(path, contents)` pairs, with paths
/// relative to the workspace root, such as a Shiny app's `app.R` and `R/`
/// files. Returns files in input order.
pub fn workspace_scripts(db: &mut OakDatabase, scripts: &[(&str, &str)]) -> Vec<File> {
    let files: Vec<File> = scripts
        .iter()
        .map(|(path, contents)| {
            File::new(
                db,
                FilePath::from_url(&project_url(path)),
                FileRevision::zero(),
                Some(contents.to_string()),
                None,
            )
        })
        .collect();
    let root = Root::new(
        db,
        FilePath::from_url(&project_url("")),
        RootKind::Workspace,
        files.clone(),
        Vec::new(),
        Vec::new(),
    );
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

/// Installs `name` as a library package with `files` under `R/`, also listed
/// in the default environment. `exports` gives its `NAMESPACE` exports, and
/// `None` leaves it without a `NAMESPACE`, as `base` is. Returns files in
/// input order.
pub fn install_package(
    db: &mut OakDatabase,
    name: &str,
    exports: Option<&[&str]>,
    files: &[(&str, &str)],
) -> Vec<File> {
    add_package(db, RootKind::Library, name, exports, files)
}

/// A workspace package with `files` under `R/`, which load as collation
/// siblings. Returns files in input order.
pub fn workspace_package(db: &mut OakDatabase, name: &str, files: &[(&str, &str)]) -> Vec<File> {
    add_package(db, RootKind::Workspace, name, Some(&[]), files)
}

fn add_package(
    db: &mut OakDatabase,
    kind: RootKind,
    name: &str,
    exports: Option<&[&str]>,
    files: &[(&str, &str)],
) -> Vec<File> {
    let url = |path: &str| match kind {
        RootKind::Library => Url::parse(&format!("file:///library/{name}/{path}")).unwrap(),
        RootKind::Workspace => project_url(&format!("{name}/{path}")),
    };
    let namespace = exports.map(|exports| Namespace {
        exports: SortedVec::from_vec(exports.iter().map(|name| name.to_string()).collect()),
        ..Default::default()
    });
    let package = Package::new(
        db,
        FilePath::from_url(&url("DESCRIPTION")),
        name.to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        namespace,
        PackageFiles::default(),
        Vec::new(),
    );
    let files: Vec<File> = files
        .iter()
        .map(|(file_name, contents)| {
            File::new(
                db,
                FilePath::from_url(&url(&format!("R/{file_name}"))),
                FileRevision::zero(),
                Some(contents.to_string()),
                Some(package),
            )
        })
        .collect();
    package.set_source_files(db, files.clone());
    let root = Root::new(
        db,
        FilePath::from_url(&url("")),
        kind,
        Vec::new(),
        vec![package],
        Vec::new(),
    );
    if kind == RootKind::Workspace {
        db.workspace_roots().set_roots(db).to(vec![root]);
        return files;
    }
    let mut roots = db.library_roots().roots(db).clone();
    roots.push(root);
    db.default_environment()
        .set_status(db)
        .to(EnvironmentStatus::Resolved(roots.clone()));
    db.library_roots().set_roots(db).to(roots);
    files
}

/// The displayed type at the last occurrence of `needle` in `file`, `None`
/// when [`SemanticModel::type_at()`] has none.
pub fn type_at(db: &OakDatabase, file: File, needle: &str) -> Option<String> {
    let offset = TextSize::from(file.source_text(db).rfind(needle).unwrap() as u32);
    SemanticModel::new(db, file)
        .type_at(offset)
        .map(|ty| ty.display(db).to_string())
}

/// The displayed type at the last occurrence of `needle` in a single file
/// with `contents`.
pub fn type_in(contents: &str, needle: &str) -> Option<String> {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", contents);
    type_at(&db, file, needle)
}

/// The value-path steps at the last occurrence of `needle` in `file`
/// ([`value_steps()`]), read through `place_load()` directly rather than
/// through inference, so no inference query is active when the read starts.
pub fn value_steps_at(db: &OakDatabase, file: File, needle: &str) -> Vec<String> {
    let offset = TextSize::from(file.source_text(db).rfind(needle).unwrap() as u32);
    let scope = file.scope_at(db, offset);
    let use_id = scope
        .use_sites(db)
        .iter()
        .find(|(_, site)| site.range().start() == offset)
        .map(|(use_id, _)| use_id)
        .unwrap();
    value_steps(db, scope, use_id)
}

pub fn shown(ty: &str) -> Option<String> {
    Some(ty.to_string())
}
