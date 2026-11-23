//! Library readiness across resolution outcomes and reruns, failure reporting
//! in notebooks, and semantic-index memo validity after `pending` writes.

use aether_path::FilePath;
use salsa::Setter;
use url::Url;

use crate::test_path::file_path;
use crate::tests::test_db::library_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::Environment;
use crate::EnvironmentFailure;
use crate::EnvironmentFailureKind;
use crate::EnvironmentStatus;
use crate::File;
use crate::FileRevision;
use crate::LibraryReadiness;
use crate::Notebook;
use crate::Root;

/// Use the default environment for a file outside every workspace root.
/// Start unresolved to match the host's initialization.
fn default_file(db: &mut TestDb) -> (File, Environment) {
    let file = File::new(
        db,
        file_path("a.R"),
        FileRevision::zero(),
        Some(String::from("x <- 1\n")),
        None,
    );
    let default = db.default_environment();
    default.set_status(db).to(EnvironmentStatus::Unresolved);
    assert_eq!(file.environment(db), default);
    (file, default)
}

fn startup_failure() -> EnvironmentFailure {
    EnvironmentFailure::new(EnvironmentFailureKind::Startup, "R exited with status 1")
}

fn resolve(db: &mut TestDb, environment: Environment) -> Vec<Root> {
    let roots = vec![library_root(db, "lib")];
    environment
        .set_status(db)
        .to(EnvironmentStatus::Resolved(roots.clone()));
    roots
}

#[test]
fn test_first_run_in_flight() {
    let mut db = TestDb::new();
    let (file, default) = default_file(&mut db);
    default.update_pending(&mut db, true);

    assert_eq!(file.library_readiness(&db), LibraryReadiness {
        environment: default,
        libraries: None,
        failure: None,
        pending: true,
    });
}

#[test]
fn test_resolved_idle() {
    let mut db = TestDb::new();
    let (file, default) = default_file(&mut db);
    let roots = resolve(&mut db, default);

    assert_eq!(file.library_readiness(&db), LibraryReadiness {
        environment: default,
        libraries: Some(roots.as_slice()),
        failure: None,
        pending: false,
    });
}

#[test]
fn test_rerun_in_flight_after_success_keeps_old_roots() {
    let mut db = TestDb::new();
    let (file, default) = default_file(&mut db);
    let roots = resolve(&mut db, default);
    default.update_pending(&mut db, true);

    assert_eq!(file.library_readiness(&db), LibraryReadiness {
        environment: default,
        libraries: Some(roots.as_slice()),
        failure: None,
        pending: true,
    });
}

#[test]
fn test_failed_with_no_earlier_success() {
    let mut db = TestDb::new();
    let (file, default) = default_file(&mut db);
    default.set_failure(&mut db).to(Some(startup_failure()));

    assert_eq!(file.library_readiness(&db), LibraryReadiness {
        environment: default,
        libraries: None,
        failure: Some(&startup_failure()),
        pending: false,
    });
}

#[test]
fn test_failed_after_success_keeps_old_roots() {
    let mut db = TestDb::new();
    let (file, default) = default_file(&mut db);
    let roots = resolve(&mut db, default);
    default.set_failure(&mut db).to(Some(startup_failure()));

    assert_eq!(file.library_readiness(&db), LibraryReadiness {
        environment: default,
        libraries: Some(roots.as_slice()),
        failure: Some(&startup_failure()),
        pending: false,
    });
}

#[test]
fn test_rerun_in_flight_after_failure_keeps_failure() {
    let mut db = TestDb::new();
    let (file, default) = default_file(&mut db);
    default.set_failure(&mut db).to(Some(startup_failure()));
    default.update_pending(&mut db, true);

    assert_eq!(file.library_readiness(&db), LibraryReadiness {
        environment: default,
        libraries: None,
        failure: Some(&startup_failure()),
        pending: true,
    });

    let roots = resolve(&mut db, default);
    assert_eq!(file.library_readiness(&db), LibraryReadiness {
        environment: default,
        libraries: Some(roots.as_slice()),
        failure: Some(&startup_failure()),
        pending: true,
    });
}

#[test]
fn test_no_r_executable() {
    let mut db = TestDb::new();
    let (file, default) = default_file(&mut db);
    default
        .set_failure(&mut db)
        .to(Some(EnvironmentFailure::new(
            EnvironmentFailureKind::NoRExecutable,
            "no R executable was found",
        )));

    let readiness = file.library_readiness(&db);
    assert_eq!(readiness.libraries, None);
    assert_eq!(
        readiness.failure.map(|failure| failure.kind),
        Some(EnvironmentFailureKind::NoRExecutable)
    );
    assert!(!readiness.pending);
}

#[test]
fn test_only_first_notebook_cell_reports_failure() {
    let mut db = TestDb::new();
    let cells: Vec<File> = (0..2)
        .map(|handle| {
            let url = Url::parse(&format!("vscode-notebook-cell:/nb.ipynb#W{handle}s")).unwrap();
            File::new(
                &db,
                FilePath::from_url(&url),
                FileRevision::zero(),
                Some(String::new()),
                None,
            )
        })
        .collect();
    let notebook = Notebook::new(&db, file_path("nb.ipynb"), cells.clone());
    db.open_notebooks()
        .set_notebooks(&mut db)
        .to(vec![notebook]);
    let (script, default) = default_file(&mut db);
    default.set_failure(&mut db).to(Some(startup_failure()));

    assert_eq!(
        cells[0].library_readiness(&db),
        cells[1].library_readiness(&db)
    );
    assert!(cells[0].reports_environment_failure(&db));
    assert!(!cells[1].reports_environment_failure(&db));
    assert!(script.reports_environment_failure(&db));
}

/// `File::semantic_index()` does not depend on `pending`, so changing
/// `pending` must not re-execute the query.
#[test]
fn test_pending_writes_do_not_reexecute_semantic_index() {
    let mut db = TestDb::new();
    let (file, default) = default_file(&mut db);
    file.semantic_index(&db);
    assert_eq!(db.executions_for("semantic_index", file), 1);

    default.update_pending(&mut db, true);
    assert!(file.library_readiness(&db).pending);
    file.semantic_index(&db);

    default.update_pending(&mut db, false);
    assert!(!file.library_readiness(&db).pending);
    file.semantic_index(&db);

    assert_eq!(db.executions_for("semantic_index", file), 1);
}
