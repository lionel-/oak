//! The work [`place_load()`] does for the type of one read, cold on a fresh
//! database and warm on repeated reads, and what an input change that keeps
//! the read's type re-executes.
//!
//! Most read `place_load()` directly rather than through `SemanticModel`,
//! which infers every expression of the read's scope and memoizes the result,
//! so a warm read there would not run lookup at all.
//!
//! The fixtures follow `oak_db`'s `tests/lookup_cost.rs`. Plain reads and
//! call heads share the walk, but only call heads classify the members.

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use aether_path::FilePath;
use biome_rowan::TextSize;
use oak_db::lookup_counts;
use oak_db::reset_lookup_counts;
use oak_db::Db;
use oak_db::DbInputs;
use oak_db::EnvironmentStatus;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::LookupCounts;
use oak_db::Name;
use oak_db::NamespaceVisibility;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_db::PackageFiles;
use oak_db::Root;
use oak_db::RootKind;
use oak_db::Scope;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::semantic_index::SourceRank;
use oak_semantic::semantic_index::UseId;
use salsa::plumbing::AsId;
use salsa::Setter;
use tempfile::TempDir;

use crate::place_load::place_load;
use crate::value_trace::value_steps;
use crate::Resolver;
use crate::SemanticModel;
use crate::Type;

type Events = Arc<Mutex<Vec<salsa::Event>>>;

/// The work of one read: the untracked lookup work from [`LookupCounts`] and
/// the executions of tracked queries that the value path reads. A warm read
/// of `end_of_file_place()` executes nothing, so `work.end_of_file_reads`
/// counts its reads.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Cost {
    work: LookupCounts,
    cross_file_layers: usize,
    inherited_layers: usize,
    binding_at_source_call: usize,
    source_call_binds: usize,
    resolve_export: usize,
    end_of_file_place: usize,
    source_call_place: usize,
    infer_definition_types: usize,
}

struct CostDb {
    db: OakDatabase,
    events: Events,
    /// Holds the `DESCRIPTION` files of the library and of workspace
    /// packages, which queries read from disk.
    disk: TempDir,
}

impl CostDb {
    fn new() -> Self {
        let events = Events::default();
        let db = OakDatabase::with_event_callback({
            let events = Arc::clone(&events);
            move |event| events.lock().unwrap().push(event)
        });
        Self {
            db,
            events,
            disk: TempDir::new().unwrap(),
        }
    }

    /// Executions of the queries whose key's `Debug` representation contains
    /// `name`. [`salsa::attach()`] lets that formatter resolve query names.
    fn executions(&self, name: &str) -> usize {
        salsa::attach(&self.db, || {
            self.events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| match &event.kind {
                    salsa::EventKind::WillExecute { database_key } => {
                        format!("{database_key:?}").contains(name)
                    },
                    _ => false,
                })
                .count()
        })
    }

    /// The cost of the type of each read at `offsets`, in order.
    fn costs(&self, file: File, offsets: &[TextSize]) -> Vec<Cost> {
        offsets
            .iter()
            .map(|&offset| self.measured_read(file, offset).0)
            .collect()
    }

    /// The cost of the read at `offset` and its displayed type.
    fn measured_read(&self, file: File, offset: TextSize) -> (Cost, String) {
        let before = Executions::read(self);
        reset_lookup_counts();
        let scope = file.scope_at(&self.db, offset);
        let use_id = scope
            .use_sites(&self.db)
            .iter()
            .find(|(_, site)| site.range().start() == offset)
            .map(|(use_id, _)| use_id)
            .unwrap();
        let ty = place_load(&self.db, scope, use_id);
        // `load_contexts` counts the loader environments that tracked
        // queries rebuild cold, which these expectations don't pin.
        let work = LookupCounts {
            load_contexts: 0,
            ..lookup_counts()
        };
        let after = Executions::read(self);
        let cost = Cost {
            work,
            cross_file_layers: after.cross_file_layers - before.cross_file_layers,
            inherited_layers: after.inherited_layers - before.inherited_layers,
            binding_at_source_call: after.binding_at_source_call - before.binding_at_source_call,
            source_call_binds: after.source_call_binds - before.source_call_binds,
            resolve_export: after.resolve_export - before.resolve_export,
            end_of_file_place: after.end_of_file_place - before.end_of_file_place,
            source_call_place: after.source_call_place - before.source_call_place,
            infer_definition_types: after.infer_definition_types - before.infer_definition_types,
        };
        (cost, ty.display(&self.db).to_string())
    }
}

struct Executions {
    cross_file_layers: usize,
    inherited_layers: usize,
    binding_at_source_call: usize,
    source_call_binds: usize,
    resolve_export: usize,
    end_of_file_place: usize,
    source_call_place: usize,
    infer_definition_types: usize,
}

impl Executions {
    fn read(db: &CostDb) -> Self {
        Self {
            cross_file_layers: db.executions("cross_file_layers"),
            inherited_layers: db.executions("inherited_layers"),
            binding_at_source_call: db.executions("binding_at_source_call"),
            source_call_binds: db.executions("source_call_binds"),
            resolve_export: db.executions("resolve_export"),
            end_of_file_place: db.executions("end_of_file_place"),
            source_call_place: db.executions("source_call_place"),
            infer_definition_types: db.executions("infer_definition_types"),
        }
    }
}

/// The installed library: name, `NAMESPACE` text and source of the single
/// `R/` file (`None` for a package without fetched sources). `relay`
/// re-exports `f` from `p`, which defines it, and `h` from `q`, which doesn't
/// export it.
const LIBRARY: [(&str, &str, Option<&str>); 4] = [
    (
        "stats",
        "export(filter)\n",
        Some("filter <- function(x) x\n"),
    ),
    ("p", "export(f)\n", Some("f <- function() 1\n")),
    ("q", "export(f)\n", Some("f <- function() 2\n")),
    (
        "relay",
        "export(f)\nexport(h)\nimportFrom(p, f)\nimportFrom(q, h)\n",
        None,
    ),
];

/// Install [`LIBRARY`], each package with a minimal `DESCRIPTION`.
fn install_library(cost: &mut CostDb) {
    install_packages(cost, &LIBRARY);
}

/// Install `packages` as the library, given as in [`LIBRARY`], each with a
/// minimal `DESCRIPTION`. Returns the packages in input order.
fn install_packages(cost: &mut CostDb, packages: &[(&str, &str, Option<&str>)]) -> Vec<Package> {
    let db = &mut cost.db;
    let mut roots = Vec::new();
    let mut installed = Vec::new();
    for &(name, namespace, source) in packages {
        let package_dir = cost.disk.path().join(name);
        let description = write_description(&package_dir, name);
        let package = Package::new(
            &*db,
            FilePath::from_path_buf(description).unwrap(),
            name.to_string(),
            FileRevision::zero(),
            FileRevision::zero(),
            None,
            Some(Namespace::parse(namespace).unwrap()),
            PackageFiles::default(),
            Vec::new(),
        );
        let files: Vec<File> = source
            .map(|text| {
                File::new(
                    &*db,
                    FilePath::from_path_buf(package_dir.join(format!("R/{name}.R"))).unwrap(),
                    FileRevision::zero(),
                    Some(text.to_string()),
                    Some(package),
                )
            })
            .into_iter()
            .collect();
        package.set_source_files(db, files);
        let root = Root::new(
            &*db,
            FilePath::from_path_buf(package_dir).unwrap(),
            RootKind::Library,
            Vec::new(),
            vec![package],
            Vec::new(),
        );
        roots.push(root);
        installed.push(package);
    }
    db.default_environment()
        .set_status(db)
        .to(EnvironmentStatus::Resolved(roots.clone()));
    db.library_roots().set_roots(db).to(roots);
    installed
}

/// Write a `DESCRIPTION` for `name` without dependencies into `package_dir`
/// and return its path.
fn write_description(package_dir: &Path, name: &str) -> PathBuf {
    fs::create_dir_all(package_dir).unwrap();
    let description = package_dir.join("DESCRIPTION");
    fs::write(
        &description,
        format!("Package: {name}\nVersion: 1.0.0\nDepends: \n"),
    )
    .unwrap();
    description
}

/// A workspace of scripts under the temporary directory, so their paths are
/// absolute on every platform. The scripts are not written to disk.
fn workspace_scripts(cost: &mut CostDb, scripts: &[(&str, &str)]) -> Vec<File> {
    let db = &mut cost.db;
    let workspace_dir = cost.disk.path().join("w");
    let files: Vec<File> = scripts
        .iter()
        .map(|(path, contents)| {
            File::new(
                &*db,
                FilePath::from_path_buf(workspace_dir.join(path)).unwrap(),
                FileRevision::zero(),
                Some(contents.to_string()),
                None,
            )
        })
        .collect();
    let root = Root::new(
        &*db,
        FilePath::from_path_buf(workspace_dir).unwrap(),
        RootKind::Workspace,
        files.clone(),
        Vec::new(),
        Vec::new(),
    );
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

/// A workspace package `mypkg` with a minimal `DESCRIPTION`, an empty
/// `NAMESPACE` and these `R/` files in collation order.
fn workspace_package(cost: &mut CostDb, sources: &[(&str, &str)]) -> Vec<File> {
    let db = &mut cost.db;
    let package_dir = cost.disk.path().join("w/mypkg");
    let description = write_description(&package_dir, "mypkg");
    let package = Package::new(
        &*db,
        FilePath::from_path_buf(description).unwrap(),
        String::from("mypkg"),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(Namespace::default()),
        PackageFiles::default(),
        Vec::new(),
    );
    let files: Vec<File> = sources
        .iter()
        .map(|(path, source)| {
            File::new(
                &*db,
                FilePath::from_path_buf(package_dir.join(format!("R/{path}"))).unwrap(),
                FileRevision::zero(),
                Some(source.to_string()),
                Some(package),
            )
        })
        .collect();
    package.set_source_files(db, files.clone());
    let root = Root::new(
        &*db,
        FilePath::from_path_buf(package_dir).unwrap(),
        RootKind::Workspace,
        Vec::new(),
        vec![package],
        Vec::new(),
    );
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

/// The offsets of every occurrence of `needle` in `file`.
fn offsets(db: &OakDatabase, file: File, needle: &str) -> Vec<TextSize> {
    file.source_text(db)
        .match_indices(needle)
        .map(|(offset, _)| TextSize::from(offset as u32))
        .collect()
}

/// `helper.R`, sourced by two files that attach packages first, reads
/// `filter` twice in a function body that binds it.
#[test]
fn test_definite_lexical_use() {
    let mut cost = CostDb::new();
    install_library(&mut cost);
    let files = workspace_scripts(&mut cost, &[
        ("main.R", "library(p)\nsource(\"helper.R\")\n"),
        ("other.R", "library(relay)\nsource(\"helper.R\")\n"),
        (
            "helper.R",
            "library(q)\nf <- function() {\n  filter <- 1\n  filter\n}\n",
        ),
    ]);
    let offset = *offsets(&cost.db, files[2], "filter").last().unwrap();
    assert_eq!(cost.costs(files[2], &[offset, offset]), vec![
        Cost {
            work: LookupCounts {
                step_evaluations: 1,
                tail_expansions: 1,
                ..LookupCounts::default()
            },
            cross_file_layers: 1,
            infer_definition_types: 1,
            ..Cost::default()
        },
        Cost {
            work: LookupCounts {
                step_evaluations: 1,
                ..LookupCounts::default()
            },
            ..Cost::default()
        },
    ]);
}

/// A function body nested in another reads `filter`, which it binds
/// conditionally and the outer body binds definitely.
#[test]
fn test_nested_conditional_lexical_use() {
    let mut cost = CostDb::new();
    install_library(&mut cost);
    let files = workspace_scripts(&mut cost,&[(
        "main.R",
        "f <- function() {\n  filter <- 1\n  g <- function() {\n    if (cond) filter <- 2\n    filter\n  }\n}\n",
    )]);
    let offset = *offsets(&cost.db, files[0], "filter").last().unwrap();
    assert_eq!(cost.costs(files[0], &[offset, offset]), vec![
        Cost {
            work: LookupCounts {
                step_evaluations: 2,
                ..LookupCounts::default()
            },
            infer_definition_types: 2,
            ..Cost::default()
        },
        Cost {
            work: LookupCounts {
                step_evaluations: 2,
                ..LookupCounts::default()
            },
            ..Cost::default()
        },
    ]);
}

/// `main.R` attaches `relay`, then reads `f`, which `relay` re-exports from
/// `p`, and `h`, which `relay` re-exports from `q` without a definition.
#[test]
fn test_routed_package_hit_and_miss() {
    let mut cost = CostDb::new();
    install_library(&mut cost);
    let files = workspace_scripts(&mut cost, &[("main.R", "library(relay)\nf\nh\n")]);
    let f = offsets(&cost.db, files[0], "f\n")[0];
    let h = offsets(&cost.db, files[0], "h\n")[0];
    let warm = || Cost {
        work: LookupCounts {
            step_evaluations: 2,
            alternative_builds: 1,
            alternative_chains: 1,
            tail_expansions: 1,
            ..LookupCounts::default()
        },
        ..Cost::default()
    };
    assert_eq!(cost.costs(files[0], &[f, f, h, h]), vec![
        Cost {
            work: LookupCounts {
                step_evaluations: 2,
                alternative_builds: 1,
                alternative_chains: 1,
                tail_expansions: 2,
                ..LookupCounts::default()
            },
            cross_file_layers: 1,
            inherited_layers: 1,
            resolve_export: 1,
            ..Cost::default()
        },
        warm(),
        warm(),
        warm(),
    ]);
}

/// `a.R` reads `x` three times from function bodies, which see the end of
/// the collation, where the later sibling `b.R` binds it.
#[test]
fn test_repeated_end_of_file_sibling_reads() {
    let mut cost = CostDb::new();
    install_library(&mut cost);
    let files = workspace_package(&mut cost, &[
        (
            "a.R",
            "f <- function() x\ng <- function() x\nh <- function() x\n",
        ),
        ("b.R", "x <- 1\n"),
    ]);
    let mut reads = offsets(&cost.db, files[0], "x\n");
    reads.insert(1, reads[0]);
    let work = LookupCounts {
        step_evaluations: 2,
        alternative_builds: 1,
        file_layer_bindings: 1,
        end_of_file_reads: 1,
        ..LookupCounts::default()
    };
    let warm = Cost {
        work,
        ..Cost::default()
    };
    assert_eq!(cost.costs(files[0], &reads), vec![
        Cost {
            work,
            cross_file_layers: 1,
            inherited_layers: 1,
            resolve_export: 1,
            end_of_file_place: 1,
            infer_definition_types: 1,
            ..Cost::default()
        },
        warm,
        warm,
        warm,
    ]);
}

/// `main.R` binds `y` before its `source("helper.R")`. A read of `f`, which
/// neither file binds, asks the call whether it binds `f` but doesn't infer
/// `main.R`'s `y <- 1L`. A later read of `y` infers it, once.
#[test]
fn test_sourced_read_of_another_name_does_not_infer_the_call_definition() {
    let mut cost = CostDb::new();
    let files = workspace_scripts(&mut cost, &[
        ("main.R", "y <- 1L\nsource(\"helper.R\")\n"),
        ("helper.R", "f\ny\n"),
    ]);
    let helper = files[1];
    let f = offsets(&cost.db, helper, "f\n")[0];
    let y = offsets(&cost.db, helper, "y\n")[0];
    let reads = [f, y].map(|offset| {
        let (cost, ty) = cost.measured_read(helper, offset);
        (
            cost.source_call_binds,
            cost.source_call_place,
            cost.infer_definition_types,
            ty,
        )
    });
    assert_eq!(reads, [
        (1, 0, 0, String::from("Unknown")),
        (1, 1, 1, String::from("1L")),
    ]);
}

/// `helper.R` binds `y` at its own top level before reading it, which ends
/// the path, so the read doesn't reach `main.R`'s call: neither
/// `source_call_place()` nor the inference of `main.R`'s `y <- 1L` runs, and
/// only `helper.R`'s `y <- 2L` is inferred.
#[test]
fn test_sourced_read_bound_by_its_own_top_level_does_not_infer_the_call_definition() {
    let mut cost = CostDb::new();
    let files = workspace_scripts(&mut cost, &[
        ("main.R", "y <- 1L\nsource(\"helper.R\")\n"),
        ("helper.R", "y <- 2L\ny\n"),
    ]);
    let helper = files[1];
    let y = offsets(&cost.db, helper, "y\n")[0];
    let (cost, ty) = cost.measured_read(helper, y);
    assert_eq!(
        (
            cost.source_call_binds,
            cost.source_call_place,
            cost.infer_definition_types,
            ty,
        ),
        (0, 0, 1, String::from("2L"))
    );
}

/// `helper.R` is sourced twice by `main.R`, between two attaches, and once by
/// `other.R`, so its sourcing contexts have three calls. It reads `f`, which
/// it doesn't bind, `y`, which it binds conditionally, and `x`, which its own
/// top level binds, so `x`'s sourcing paths end at that top level.
fn sourced_fixture(cost: &mut CostDb) -> (File, [TextSize; 3]) {
    install_library(cost);
    let files = workspace_scripts(cost, &[
        (
            "main.R",
            "library(p)\nsource(\"helper.R\")\nlibrary(q)\nsource(\"helper.R\")\n",
        ),
        ("other.R", "y <- 2\nsource(\"helper.R\")\n"),
        ("helper.R", "if (cond) y <- 1\nf\ny\nx <- 1\nx\n"),
    ]);
    let helper = files[2];
    let f = offsets(&cost.db, helper, "f\n")[0];
    let y = *offsets(&cost.db, helper, "y\n").last().unwrap();
    let x = *offsets(&cost.db, helper, "x\n").last().unwrap();
    (helper, [f, y, x])
}

/// The costs, cold then warm, of the `read`th read of [`sourced_fixture()`].
fn sourced_costs(read: usize) -> Vec<Cost> {
    let mut cost = CostDb::new();
    let (file, reads) = sourced_fixture(&mut cost);
    cost.costs(file, &[reads[read], reads[read]])
}

#[test]
fn test_sourced_file_unbound_read() {
    assert_eq!(sourced_costs(0), vec![
        Cost {
            work: LookupCounts {
                step_evaluations: 10,
                alternative_builds: 1,
                alternative_chains: 4,
                tail_expansions: 8,
                source_call_views: 4,
                source_call_bindings: 3,
                file_layer_bindings: 3,
                ..LookupCounts::default()
            },
            cross_file_layers: 3,
            inherited_layers: 3,
            binding_at_source_call: 3,
            source_call_binds: 3,
            resolve_export: 2,
            ..Cost::default()
        },
        Cost {
            work: LookupCounts {
                step_evaluations: 10,
                alternative_builds: 1,
                alternative_chains: 4,
                tail_expansions: 3,
                source_call_bindings: 3,
                file_layer_bindings: 3,
                ..LookupCounts::default()
            },
            ..Cost::default()
        },
    ]);
}

#[test]
fn test_sourced_file_conditionally_bound_read() {
    assert_eq!(sourced_costs(1), vec![
        Cost {
            work: LookupCounts {
                step_evaluations: 13,
                alternative_builds: 1,
                alternative_chains: 4,
                tail_expansions: 8,
                source_call_views: 4,
                source_call_bindings: 3,
                file_layer_bindings: 3,
                ..LookupCounts::default()
            },
            cross_file_layers: 3,
            inherited_layers: 3,
            binding_at_source_call: 3,
            source_call_binds: 3,
            resolve_export: 1,
            source_call_place: 2,
            infer_definition_types: 2,
            ..Cost::default()
        },
        Cost {
            work: LookupCounts {
                step_evaluations: 13,
                alternative_builds: 1,
                alternative_chains: 4,
                tail_expansions: 3,
                source_call_bindings: 3,
                file_layer_bindings: 3,
                ..LookupCounts::default()
            },
            ..Cost::default()
        },
    ]);
}

#[test]
fn test_sourced_file_read_bound_by_its_own_top_level() {
    let work = LookupCounts {
        step_evaluations: 1,
        ..LookupCounts::default()
    };
    assert_eq!(sourced_costs(2), vec![
        Cost {
            work,
            cross_file_layers: 1,
            infer_definition_types: 1,
            ..Cost::default()
        },
        Cost {
            work,
            ..Cost::default()
        },
    ]);
}

/// The call view has no later writes, so lookup reuses the child's own
/// step and infers no end-of-file or sourcing-call place.
#[test]
fn test_sourced_file_lazy_read_bound_by_its_own_top_level() {
    let mut cost = CostDb::new();
    let files = workspace_scripts(&mut cost, &[
        ("main.R", "source(\"helper.R\")\n"),
        ("helper.R", "x <- 1L\ng <- function() x\n"),
    ]);
    let helper = files[1];
    let read = *offsets(&cost.db, helper, "x\n").last().unwrap();
    let reads = [0, 1].map(|_| cost.measured_read(helper, read));
    let work = LookupCounts {
        step_evaluations: 2,
        file_layer_bindings: 1,
        ..LookupCounts::default()
    };
    assert_eq!(reads, [
        (
            Cost {
                work: LookupCounts {
                    tail_expansions: 1,
                    source_call_views: 1,
                    ..work
                },
                cross_file_layers: 2,
                infer_definition_types: 1,
                ..Cost::default()
            },
            String::from("1L")
        ),
        (
            Cost {
                work,
                ..Cost::default()
            },
            String::from("1L")
        ),
    ]);
}

/// The later writes are shared across reads. Changing an unrelated write
/// or replacing one write by two of the same type does not reinfer `y`.
#[test]
fn lazy_reads_after_source_depend_on_the_demanded_value() {
    for prefix in ["x <- 1\n", ""] {
        let mut cost = CostDb::new();
        let main = "source('h.R')\nx <- 2\nz <- 0\nx <- 3\n";
        let files = workspace_scripts(&mut cost, &[
            ("main.R", main),
            (
                "h.R",
                &format!("{prefix}f <- function() {{ y <- x; x; y\n}}"),
            ),
        ]);
        let reader = files[1];
        let y = definition_of_y(&cost.db, reader);
        for (edit, expected, reads) in [
            (main.to_string(), "2 | 3", 1),
            (main.replace("z <- 0", "z <- 100"), "2 | 3", 1),
            (
                main.replace("x <- 2", "if (k) x <- 2 else x <- 2"),
                "2 | 3",
                1,
            ),
            (main.replace("x <- 2", "x <- 4"), "4 | 3", 2),
        ] {
            files[0]
                .set_source_text_override(&mut cost.db)
                .to(Some(edit));
            let expected = if prefix.is_empty() {
                expected.to_string()
            } else {
                format!("1 | {expected}")
            };
            for needle in ["y\n", "x;"] {
                let ty = place_load_at(&cost.db, reader, needle, place_load);
                assert_eq!(ty.display(&cost.db).to_string(), expected);
            }
            assert_eq!(cost.inferences_of(y), reads);
        }
    }
}

/// A function in `main.R` sources `helper.R`, so `helper.R`'s top-level read
/// of `f` runs while that call runs and reads `main.R` as an uncertain file
/// layer. The known call `load()` adds the view at that call: two source call
/// views, one binding at the call, one more chain and file layer binding,
/// and the inference of `f`'s definition, which the view supplies.
#[test]
fn test_sourced_file_read_under_a_function_body_source_call() {
    let mut cost = CostDb::new();
    install_library(&mut cost);
    let files = workspace_scripts(&mut cost, &[
        (
            "main.R",
            "f <- function() 1\nload <- function() source(\"helper.R\")\nload()\n",
        ),
        ("helper.R", "f\n"),
    ]);
    let offset = offsets(&cost.db, files[1], "f\n")[0];
    assert_eq!(cost.costs(files[1], &[offset, offset]), vec![
        Cost {
            work: LookupCounts {
                step_evaluations: 7,
                alternative_builds: 1,
                alternative_chains: 3,
                tail_expansions: 3,
                source_call_views: 2,
                source_call_bindings: 1,
                file_layer_bindings: 2,
                ..LookupCounts::default()
            },
            cross_file_layers: 2,
            inherited_layers: 2,
            binding_at_source_call: 1,
            source_call_binds: 1,
            resolve_export: 1,
            source_call_place: 1,
            infer_definition_types: 1,
            ..Cost::default()
        },
        Cost {
            work: LookupCounts {
                step_evaluations: 7,
                alternative_builds: 1,
                alternative_chains: 3,
                tail_expansions: 2,
                source_call_bindings: 1,
                file_layer_bindings: 2,
                ..LookupCounts::default()
            },
            ..Cost::default()
        },
    ]);
}

#[test]
fn test_sourced_file_read_under_an_uncalled_function_body_source_call() {
    let mut cost = CostDb::new();
    install_library(&mut cost);
    let files = workspace_scripts(&mut cost, &[
        (
            "main.R",
            "f <- function() 1\nload <- function() source(\"helper.R\")\n",
        ),
        ("helper.R", "f\n"),
    ]);
    let offset = offsets(&cost.db, files[1], "f\n")[0];
    assert_eq!(cost.costs(files[1], &[offset, offset]), vec![
        Cost {
            work: LookupCounts {
                step_evaluations: 6,
                alternative_builds: 1,
                alternative_chains: 2,
                tail_expansions: 3,
                file_layer_bindings: 1,
                ..LookupCounts::default()
            },
            cross_file_layers: 2,
            inherited_layers: 2,
            resolve_export: 1,
            ..Cost::default()
        },
        Cost {
            work: LookupCounts {
                step_evaluations: 6,
                alternative_builds: 1,
                alternative_chains: 2,
                tail_expansions: 2,
                file_layer_bindings: 1,
                ..LookupCounts::default()
            },
            ..Cost::default()
        },
    ]);
}

impl CostDb {
    /// Executions of `infer_definition_types()` for the definition `id` so
    /// far.
    fn inferences_of(&self, id: salsa::Id) -> usize {
        self.executions(&format!("infer_definition_types({id:?})"))
    }
}

/// The id of the definition of `y` that its read at the end of `file`
/// reaches.
fn definition_of_y(db: &OakDatabase, file: File) -> salsa::Id {
    let offset = *offsets(db, file, "y\n").last().unwrap();
    let [definition] = Resolver::new(db)
        .resolve_at(file, offset)
        .into_definitions()[..]
    else {
        panic!("one definition of `y` reaches its read");
    };
    definition.as_id()
}

/// The type of the read of `y` at the end of `file`, and the steps that fold
/// the last read `needle` ([`value_steps()`]), which `y`'s definition reads.
fn observe_y(db: &OakDatabase, file: File, needle: &str) -> (String, Vec<String>) {
    let ty = place_load_at(db, file, "y\n", place_load);
    let steps = place_load_at(db, file, needle, value_steps);
    (ty.display(db).to_string(), steps)
}

fn steps(steps: &[&str]) -> Vec<String> {
    steps.iter().map(|step| step.to_string()).collect()
}

/// `load` at the last occurrence of `needle` in `file`.
fn place_load_at<'db, T>(
    db: &'db OakDatabase,
    file: File,
    needle: &str,
    load: impl FnOnce(&'db dyn Db, Scope<'db>, UseId) -> T,
) -> T {
    let offset = *offsets(db, file, needle).last().unwrap();
    let scope = file.scope_at(db, offset);
    let use_id = scope
        .use_sites(db)
        .iter()
        .find(|(_, site)| site.range().start() == offset)
        .map(|(use_id, _)| use_id)
        .unwrap();
    load(db, scope, use_id)
}

/// The defining file reruns inference on a body edit. Its end-of-file
/// binding still has the same identity, so the reader need not rerun.
#[test]
fn test_function_body_edit_keeps_the_readers_type() {
    let mut cost = CostDb::new();
    let files = workspace_package(&mut cost, &[
        ("a.R", "x <- function(a) a\n"),
        ("b.R", "y <- x\ny\n"),
    ]);
    let y = definition_of_y(&cost.db, files[1]);
    for (revision, text, expected) in [
        (1, None, "function(a)"),
        (2, Some("x <- function(a) { a + 1 }\n"), "function(a)"),
        (3, Some("x <- function(b) b\n"), "function(b)"),
    ] {
        if let Some(text) = text {
            files[0]
                .set_source_text_override(&mut cost.db)
                .to(Some(text.to_string()));
        }
        let ty = place_load_at(&cost.db, files[1], "y\n", place_load);
        assert_eq!(ty.display(&cost.db).to_string(), expected);
        assert_eq!(cost.executions("infer_definition_types"), revision + 1);
        assert_eq!(cost.inferences_of(y), 1);
        assert_eq!(cost.executions("infer_scope_types"), 0);
    }
}

/// Shifting offsets, editing a sibling, or changing the body or formals
/// preserves the function's identity. Only replacing the literal reruns inference.
#[test]
fn test_package_edits_reinfer_the_reader_only_when_the_function_changes() {
    for value in ["f", "p::f"] {
        let mut cost = CostDb::new();
        let package = install_packages(&mut cost, &[P])[0];
        let source = package.source_files(&cost.db)[0];
        let sibling = package_source(&cost, package, "other.R", "other <- 1");
        package.set_source_files(&mut cost.db, vec![source, sibling]);
        let reader = workspace_scripts(&mut cost, &[(
            "main.R",
            &format!("library(p)\ny <- {value}\ny\n"),
        )])[0];
        let offset = offsets(&cost.db, reader, "y\n")[0];
        for (edited, text, header, executions) in [
            (source, "f <- function() 1", "function()", 1),
            (sibling, "other <- 2", "function()", 1),
            (source, "# moved\nf <- function() 1", "function()", 1),
            (source, "f <- function() { 2 }", "function()", 1),
            (source, "f <- function(x) x", "function(x)", 1),
            (source, "f <- 1", "Unknown", 2),
        ] {
            edited
                .set_source_text_override(&mut cost.db)
                .to(Some(text.to_string()));
            let Some(ty) = SemanticModel::new(&cost.db, reader).type_at(offset) else {
                panic!("Missing y")
            };
            assert_eq!(ty.display(&cost.db).to_string(), header);
            assert_eq!(cost.executions("infer_scope_types"), executions);
            assert_eq!(cost.executions("infer_definition_types"), executions);
        }
    }
}

/// The identity of the donor matters to navigation even when neither
/// donor has a site. Inference depends only on the binding and value.
#[test]
fn a_donor_switch_backdates_values_and_keeps_the_new_dependency() {
    for (name, import) in [
        ("f", None),
        ("outer::f", None),
        ("f", Some("importFrom(outer, f)")),
        ("f", Some("import(outer)")),
        ("w::f", None),
    ] {
        let mut cost = CostDb::new();
        let [outer, relay, first, second] = install_packages(&mut cost, &[
            ("outer", "export(f)\nimportFrom(w, f)", None),
            ("w", "export(f)\nimportFrom(p, f)", None),
            ("p", "export(f)", None),
            ("q", "export(f)", None),
        ])[..] else {
            panic!("Missing packages")
        };
        let source = format!("y <- {name}\n{name}()\ny\n");
        let reader = if let Some(namespace) = import {
            let file = workspace_package(&mut cost, &[("main.R", &source)])[0];
            let (Some(package), Ok(namespace)) =
                (file.package(&cost.db), Namespace::parse(namespace))
            else {
                panic!("Missing importer")
            };
            package
                .set_namespace_override(&mut cost.db)
                .to(Some(namespace));
            file
        } else {
            workspace_scripts(&mut cost, &[(
                "main.R",
                &format!("library(outer)\n{source}"),
            )])[0]
        };
        let offset = offsets(&cost.db, reader, "y\n")[0];
        let read = |cost: &CostDb| {
            let Some(ty) = SemanticModel::new(&cost.db, reader).type_at(offset) else {
                panic!("Missing y")
            };
            ty.display(&cost.db).to_string()
        };
        let counts = |cost: &CostDb| {
            ["infer_scope_types", "infer_definition_types", "callee_type"]
                .map(|query| cost.executions(query))
        };
        let route =
            |cost: &CostDb| outer.supplying_route(&cost.db, "f", NamespaceVisibility::Exported);
        assert_eq!(read(&cost), "Unknown");
        assert_eq!(cost.executions("namespace_sites"), 0);
        let before = counts(&cost);
        assert_eq!(route(&cost), Some(vec![outer, relay, first]));
        let Ok(namespace) = Namespace::parse("export(f)\nimportFrom(q, f)") else {
            panic!("Invalid namespace")
        };
        relay
            .set_namespace_override(&mut cost.db)
            .to(Some(namespace));
        assert_eq!(read(&cost), "Unknown");
        assert_eq!(counts(&cost), before);
        assert_eq!(route(&cost), Some(vec![outer, relay, second]));
        let values = cost.executions("namespace_value");
        let old = package_source(&cost, first, "p.R", "f <- function(old) old");
        first.set_source_files(&mut cost.db, vec![old]);
        assert_eq!(read(&cost), "Unknown");
        assert_eq!(counts(&cost), before);
        assert_eq!(cost.executions("namespace_value"), values);
        let new = package_source(&cost, second, "q.R", "f <- function(new) new");
        second.set_source_files(&mut cost.db, vec![new]);
        assert_eq!(read(&cost), "function(new)");
        assert_eq!(counts(&cost), [
            before[0] + 1,
            before[1] + 1,
            before[2] + usize::from(name == "f")
        ]);
        let binding = Name::new(&cost.db, "f");
        assert_eq!(
            outer.resolve(&cost.db, binding, NamespaceVisibility::Exported),
            new.resolve_export(&cost.db, binding)
        );
    }
}

/// Neither accepting nor rejecting the argument of an undeclared function
/// changes the result. Editing its formals should not invalidate the caller.
#[test]
fn an_undeclared_call_does_not_read_the_signature() {
    let mut cost = CostDb::new();
    let package = install_packages(&mut cost, &[P])[0];
    let source = package.source_files(&cost.db)[0];
    let reader = workspace_scripts(&mut cost, &[("main.R", "library(p)\ny <- f(1)\ny\n")])[0];
    let offset = offsets(&cost.db, reader, "y\n")[0];
    for text in ["f <- function() 1", "f <- function(x) 1"] {
        source
            .set_source_text_override(&mut cost.db)
            .to(Some(text.to_string()));
        assert_eq!(
            SemanticModel::new(&cost.db, reader).type_at(offset),
            Some(Type::Unknown)
        );
        assert_eq!(cost.executions("FunctionId < 'db >::signature"), 0);
        assert_eq!(cost.executions("infer_scope_types"), 1);
        assert_eq!(cost.executions("infer_definition_types"), 1);
    }
}

/// Reading an attached function depends on whether lazy data masks that
/// name, not on the full list of datasets.
#[test]
fn test_only_a_same_named_dataset_reinfers_the_reader() {
    let mut cost = CostDb::new();
    let package = install_packages(&mut cost, &[P])[0];
    let reader = workspace_scripts(&mut cost, &[("main.R", "library(p)\ny <- f\ny\n")])[0];
    let offset = offsets(&cost.db, reader, "y\n")[0];
    for (names, header, executions) in [
        (vec![], "function()", 1),
        (vec![String::from("other")], "function()", 1),
        (vec![String::from("f")], "Unknown", 2),
    ] {
        package.set_lazy_data(&mut cost.db, names);
        let Some(ty) = SemanticModel::new(&cost.db, reader).type_at(offset) else {
            panic!("Missing y")
        };
        assert_eq!(ty.display(&cost.db).to_string(), header);
        assert_eq!(cost.executions("infer_scope_types"), executions);
        assert_eq!(cost.executions("infer_definition_types"), executions);
    }
}

/// Fetching base sources doesn't change the selected declaration. Neither
/// the reader's scope nor its definition should need another inference.
#[test]
fn test_base_sources_arrive_without_reinferring_the_reader() {
    for value in ["stop", "base::stop"] {
        let mut cost = CostDb::new();
        let base = install_packages(&mut cost, &[("base", "", None)])[0];
        let source = package_source(&cost, base, "stop.R", "stop <- function(msg) msg");
        let reader = workspace_scripts(&mut cost, &[("main.R", &format!("y <- {value}\ny\n"))])[0];
        let offset = offsets(&cost.db, reader, "y\n")[0];
        for sources in [vec![], vec![source]] {
            base.set_source_files(&mut cost.db, sources);
            let Some(ty) = SemanticModel::new(&cost.db, reader).type_at(offset) else {
                panic!("Missing y")
            };
            assert_eq!(
                ty.display(&cost.db).to_string(),
                "function(..., call. = TRUE, domain = NULL) -> Never"
            );
            assert_eq!(cost.executions("infer_scope_types"), 1);
            assert_eq!(cost.executions("infer_definition_types"), 1);
        }
    }
}

fn package_source(cost: &CostDb, package: Package, file: &str, text: &str) -> File {
    let path = cost
        .disk
        .path()
        .join(package.name(&cost.db))
        .join("R")
        .join(file);
    let Some(path) = FilePath::from_path_buf(path) else {
        panic!("Invalid package source path")
    };
    File::new(
        &cost.db,
        path,
        FileRevision::zero(),
        Some(text.to_string()),
        Some(package),
    )
}

/// `c.R` binds `y` to `x`, which the loader siblings `b.R` and, behind it,
/// `a.R` bind. Each edit to `b.R` sets its text and then checks `y`'s type,
/// the steps of the read of `x`, and whether `y`'s inference re-executed:
///
/// - An edit that changes `b.R`'s definitions of `x` but not their type or
///   definedness leaves `y`'s inference as it was: the walk reads the
///   sibling through `export_binding()` and the value through
///   `end_of_file_place()`, which both backdate.
/// - A new literal re-infers `y`, though `export_binding()` backdates,
///   because `end_of_file_place()` changes.
/// - A conditional binding no longer covers the name, so the walk reaches
///   `a.R` and `y` joins both values.
/// - Without a binding, `b.R` contributes nothing, without reading its
///   end-of-file value, and `y` takes `a.R`'s value. A definite binding
///   covers the name again.
#[test]
fn test_sibling_edits_reinfer_the_reader_only_when_the_value_changes() {
    let mut cost = CostDb::new();
    let files = workspace_package(&mut cost, &[
        ("a.R", "x <- \"a\"\n"),
        ("b.R", "x <- 1\n"),
        ("c.R", "y <- x\ny\n"),
    ]);
    let y = definition_of_y(&cost.db, files[2]);
    let covered = |ty: &str| {
        (
            String::from(ty),
            steps(&["own chain", "top level: undefined", "file b.R: definite"]),
        )
    };
    assert_eq!(
        (observe_y(&cost.db, files[2], "x\n"), cost.inferences_of(y)),
        (covered("1"), 1)
    );

    let mut edit = |text: &str| {
        files[1]
            .set_source_text_override(&mut cost.db)
            .to(Some(String::from(text)));
        let observed = observe_y(&cost.db, files[2], "x\n");
        (observed, cost.inferences_of(y))
    };
    assert_eq!(edit("if (cond) x <- 1 else x <- 1\n"), (covered("1"), 1));
    assert_eq!(edit("x <- 2\n"), (covered("2"), 2));
    assert_eq!(
        edit("if (cond) x <- 1\n"),
        (
            (
                String::from("1 | \"a\""),
                steps(&[
                    "own chain",
                    "top level: undefined",
                    "file b.R: possible",
                    "file a.R: definite"
                ])
            ),
            3
        )
    );
    assert_eq!(
        edit("z <- 1\n"),
        (
            (
                String::from("\"a\""),
                steps(&[
                    "own chain",
                    "top level: undefined",
                    "file b.R: undefined",
                    "file a.R: definite"
                ])
            ),
            4
        )
    );
    assert_eq!(edit("x <- 3\n"), (covered("3"), 5));
}

/// `helper.R` binds `y` to `x` in a function body, which reads `main.R`, the
/// file that sources it, at the call. An edit to `main.R` that changes its
/// definitions of `x` but not their type or definedness leaves `y`'s
/// inference as it was.
#[test]
fn test_lazy_file_layer_edit_that_keeps_the_value_does_not_reinfer_the_reader() {
    let mut cost = CostDb::new();
    let files = workspace_scripts(&mut cost, &[
        ("main.R", "x <- 1\nsource(\"helper.R\")\n"),
        ("helper.R", "g <- function() {\n  y <- x\n  y\n}\n"),
    ]);
    let y = definition_of_y(&cost.db, files[1]);
    let before = observe_y(&cost.db, files[1], "x\n");
    assert_eq!(
        before,
        (
            String::from("1"),
            steps(&[
                "lexical: undefined",
                "own chain",
                "base stub: undefined",
                "chain from main.R",
                "sourcing main.R: definite"
            ])
        )
    );
    assert_eq!(cost.inferences_of(y), 1);

    files[0]
        .set_source_text_override(&mut cost.db)
        .to(Some(String::from(
            "if (cond) x <- 1 else x <- 1\nsource(\"helper.R\")\n",
        )));
    assert_eq!(observe_y(&cost.db, files[1], "x\n"), before);
    assert_eq!(cost.inferences_of(y), 1);
}

/// The conditional export stays possible. Fetching its definition changes
/// the value from Unknown to a function and reinfers `y` once.
#[test]
fn test_sources_of_a_conditional_export_supply_a_new_value() {
    let mut cost = CostDb::new();
    let [cond] = install_packages(&mut cost, &[("cond", "if (unix) export(filter)\n", None)])[..]
    else {
        panic!("one package installed");
    };
    let files = workspace_scripts(&mut cost, &[("main.R", "library(cond)\ny <- filter\ny\n")]);
    let y = definition_of_y(&cost.db, files[0]);
    let before = observe_y(&cost.db, files[0], "filter");
    assert_eq!(
        before,
        (
            String::from("Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "package cond: possible",
                "base stub: undefined",
            ])
        )
    );
    assert_eq!(cost.inferences_of(y), 1);

    let source = package_source(&cost, cond, "cond.R", "filter <- function(x) x\n");
    cond.set_source_files(&mut cost.db, vec![source]);
    assert_eq!(
        observe_y(&cost.db, files[0], "filter"),
        (String::from("function(x)"), before.1)
    );
    assert_eq!(cost.inferences_of(y), 2);
}

/// `helper.R` binds `y` to `x`, which it reads as of `main.R`'s top-level
/// `source("helper.R")`, behind `main.R`'s earlier `source("defs.R")`. Each
/// edit to `main.R` sets its text and then checks `y`'s type, the steps of
/// the read of `x`, and whether `y`'s inference re-executed:
///
/// - An edit that changes `main.R`'s definitions of `x` in front of the call
///   but not their type or definedness, and an edit after the call, leave
///   `y`'s inference as it was: the walk reads the call through
///   `source_call_binds()` and the value through `source_call_place()`,
///   which both backdate.
/// - A new literal re-infers `y`.
/// - A conditional write joins with `defs.R`'s binding, which reaches the
///   call on the other path.
/// - Without the write, `defs.R`'s binding is the value at the call.
#[test]
fn test_source_call_edits_reinfer_the_reader_only_when_the_value_changes() {
    let mut cost = CostDb::new();
    let files = workspace_scripts(&mut cost, &[
        (
            "main.R",
            "source(\"defs.R\")\nx <- 1\nsource(\"helper.R\")\n",
        ),
        ("defs.R", "x <- \"a\"\n"),
        ("helper.R", "y <- x\ny\n"),
    ]);
    let helper = files[2];
    let y = definition_of_y(&cost.db, helper);
    let at_call = |ty: &str| {
        (
            String::from(ty),
            steps(&[
                "own chain",
                "top level: undefined",
                "base stub: undefined",
                "chain from main.R",
                "top level: undefined",
                "sourcing main.R: definite",
            ]),
        )
    };
    assert_eq!(
        (observe_y(&cost.db, helper, "x\n"), cost.inferences_of(y)),
        (at_call("1"), 1)
    );

    let mut edit = |text: &str| {
        files[0]
            .set_source_text_override(&mut cost.db)
            .to(Some(format!("source(\"defs.R\")\n{text}")));
        let observed = observe_y(&cost.db, helper, "x\n");
        (observed, cost.inferences_of(y))
    };
    assert_eq!(
        edit("if (k) x <- 1 else x <- 1\nsource(\"helper.R\")\n"),
        (at_call("1"), 1)
    );
    assert_eq!(
        edit("if (k) x <- 1 else x <- 1\nsource(\"helper.R\")\nx <- \"after\"\n"),
        (at_call("1"), 1)
    );
    assert_eq!(
        edit("x <- 2\nsource(\"helper.R\")\nx <- \"after\"\n"),
        (at_call("2"), 2)
    );
    assert_eq!(
        edit("if (k) x <- 1\nsource(\"helper.R\")\nx <- \"after\"\n"),
        (at_call("\"a\" | 1"), 3)
    );
    assert_eq!(
        edit("source(\"helper.R\")\nx <- \"after\"\n"),
        (at_call("\"a\""), 4)
    );
}

/// `leaf.R` binds `y` to `x`, which it reads as of the calls of `mid.R`'s
/// sourcing files `a.R` and `b.R`, lifted through `mid.R`'s
/// `source("leaf.R")`. An edit to `a.R` that changes its definitions of `x`
/// in front of its call but not their type or definedness leaves `y`'s
/// inference as it was.
#[test]
fn test_lifted_grandparent_call_edit_that_keeps_the_value_does_not_reinfer_the_reader() {
    let mut cost = CostDb::new();
    let files = workspace_scripts(&mut cost, &[
        ("a.R", "x <- 1L\nsource(\"mid.R\")\n"),
        ("b.R", "x <- \"b\"\nsource(\"mid.R\")\n"),
        ("mid.R", "source(\"leaf.R\")\n"),
        ("leaf.R", "y <- x\ny\n"),
    ]);
    let leaf = files[3];
    let y = definition_of_y(&cost.db, leaf);
    let before = observe_y(&cost.db, leaf, "x\n");
    assert_eq!(
        before,
        (
            String::from("1L | \"b\""),
            steps(&[
                "own chain",
                "top level: undefined",
                "base stub: undefined",
                "chain from mid.R",
                "top level: undefined",
                "sourcing mid.R: undefined",
                "sourcing a.R (uncertain): possible",
                "sourcing b.R (uncertain): possible",
                "base stub: undefined",
            ])
        )
    );
    assert_eq!(cost.inferences_of(y), 1);

    files[0]
        .set_source_text_override(&mut cost.db)
        .to(Some(String::from(
            "if (k) x <- 1L else x <- 1L\nsource(\"mid.R\")\n",
        )));
    assert_eq!(observe_y(&cost.db, leaf, "x\n"), before);
    assert_eq!(cost.inferences_of(y), 1);
}

/// The executions of `source_call_binds()` and `source_call_place()` for a
/// top-level read of `x` in `helper.R`, which `main.R` sources three times,
/// cold then warm.
fn repeated_call_executions(main: &str) -> [(usize, usize); 2] {
    let mut cost = CostDb::new();
    let files = workspace_scripts(&mut cost, &[("main.R", main), ("helper.R", "x\n")]);
    let read = offsets(&cost.db, files[1], "x\n")[0];
    let costs = cost.costs(files[1], &[read, read]);
    [0, 1].map(|index| {
        (
            costs[index].source_call_binds,
            costs[index].source_call_place,
        )
    })
}

#[test]
fn test_consecutive_calls_read_each_call_once() {
    let main = "x <- 1\nsource(\"helper.R\")\nsource(\"helper.R\")\nsource(\"helper.R\")\n";
    assert_eq!(repeated_call_executions(main), [(3, 3), (0, 0)]);
}

#[test]
fn test_calls_with_unrelated_writes_between_them_read_each_call_once() {
    let main =
        "x <- 1\nsource(\"helper.R\")\nz <- 1\nsource(\"helper.R\")\nw <- 2\nsource(\"helper.R\")\n";
    assert_eq!(repeated_call_executions(main), [(3, 3), (0, 0)]);
}

#[test]
fn test_calls_with_writes_to_the_name_between_them_read_each_call_once() {
    let main =
        "x <- 1\nsource(\"helper.R\")\nx <- 2\nsource(\"helper.R\")\nx <- 3\nsource(\"helper.R\")\n";
    assert_eq!(repeated_call_executions(main), [(3, 3), (0, 0)]);
}

/// `leaf.R` reads `x` through `mid.R`'s `source("leaf.R")`, lifted to both of
/// `main.R`'s calls of `mid.R`, so one step joins two ranks. Each rank
/// executes `source_call_binds()` and `source_call_place()` once, with its
/// own definition of `x`. The third `source_call_binds()` is `mid.R`'s own
/// call, which doesn't bind `x`, so it reads no place.
#[test]
fn test_lifted_call_view_joins_the_value_at_each_rank() {
    let mut cost = CostDb::new();
    let files = workspace_scripts(&mut cost, &[
        (
            "main.R",
            "x <- 1L\nsource(\"mid.R\")\nx <- \"two\"\nsource(\"mid.R\")\n",
        ),
        ("mid.R", "source(\"leaf.R\")\n"),
        ("leaf.R", "x\n"),
    ]);
    let leaf = files[2];
    let read = offsets(&cost.db, leaf, "x\n")[0];
    let reads = [0, 1].map(|_| {
        let (cost, ty) = cost.measured_read(leaf, read);
        (
            cost.source_call_binds,
            cost.source_call_place,
            cost.infer_definition_types,
            ty,
        )
    });
    let ty = String::from("1L | \"two\"");
    assert_eq!(reads, [(3, 2, 2, ty.clone()), (0, 0, 0, ty)]);
    assert_eq!(
        place_load_at(&cost.db, leaf, "x\n", value_steps),
        steps(&[
            "own chain",
            "top level: undefined",
            "base stub: undefined",
            "chain from mid.R",
            "top level: undefined",
            "sourcing mid.R: undefined",
            "sourcing main.R: definite",
        ])
    );
}

/// A `source()` call whose target isn't in the workspace adds no import, so
/// the later call of `helper.R` sees only `main.R`'s own write of `x`, and
/// every write at a call resolves to a definition. Calls in a `source()`
/// cycle are dropped from the index, so they have no writes either.
#[test]
fn test_unresolved_source_call_leaves_no_write_at_a_later_call() {
    let mut cost = CostDb::new();
    let main = "x <- 1L\nsource(\"missing.R\")\nsource(\"helper.R\")\nx\n";
    let files = workspace_scripts(&mut cost, &[("main.R", main), ("helper.R", "x\n")]);
    let read_in_main = *offsets(&cost.db, files[0], "x\n").last().unwrap();
    let own_write = Resolver::new(&cost.db)
        .resolve_at(files[0], read_in_main)
        .into_definitions();
    let x = Name::new(&cost.db, "x");
    let Some(at_call) = files[0].binding_at_source_call(&cost.db, SourceRank::from(1), x) else {
        panic!("`x` is bound at the call of `helper.R`");
    };
    assert_eq!(
        (at_call.definitions(), at_call.is_definite()),
        (&own_write[..], true)
    );
    assert_eq!(own_write.len(), 1);
    let helper = files[1];
    let ty = place_load_at(&cost.db, helper, "x\n", place_load);
    assert_eq!(
        (
            ty.display(&cost.db).to_string(),
            place_load_at(&cost.db, helper, "x\n", value_steps),
        ),
        (
            String::from("1L"),
            steps(&[
                "own chain",
                "top level: undefined",
                "base stub: undefined",
                "chain from main.R",
                "top level: undefined",
                "sourcing main.R: definite",
            ])
        )
    );
}

/// Two reads of `x` in `helper.R`, at the same calls of `main.R`, share the
/// results of `source_call_binds()` and `source_call_place()`, which are keyed
/// by the call and not by the reading use. The second read executes neither.
#[test]
fn test_distinct_uses_at_the_same_calls_share_the_call_results() {
    let mut cost = CostDb::new();
    let main = "x <- 1\nsource(\"helper.R\")\nx <- 2\nsource(\"helper.R\")\n";
    let files = workspace_scripts(&mut cost, &[("main.R", main), ("helper.R", "x\nx\n")]);
    let reads = offsets(&cost.db, files[1], "x\n");
    let executions = cost
        .costs(files[1], &reads)
        .iter()
        .map(|cost| (cost.source_call_binds, cost.source_call_place))
        .collect::<Vec<_>>();
    assert_eq!(executions, vec![(2, 2), (0, 0)]);
}

/// `helper.R` binds `y` to `f`, which `main.R` binds before its
/// `source("helper.R")` and `p`, attached earlier, exports. Each edit to
/// `main.R` changes whether its binding covers `f` at the call, which
/// `source_call_binds()` reports: the `binds` side decides whether the
/// sourcing step contributes, and the `bound` side whether the walk goes on
/// to `p`. The count is the cumulative executions of `y`'s inference.
///
/// `p` rather than `stats`: `stats` is a default package, so the own chain
/// would see its `f` literal too and add that function to every type.
#[test]
fn test_source_call_coverage_edits_requery_the_reader() {
    let mut cost = CostDb::new();
    install_library(&mut cost);
    let files = workspace_scripts(&mut cost, &[
        ("main.R", "library(p)\nf <- 1L\nsource(\"helper.R\")\n"),
        ("helper.R", "y <- f\ny\n"),
    ]);
    let helper = files[1];
    let y = definition_of_y(&cost.db, helper);
    let expected = |ty: &str, sourcing: &str, inferences: usize| {
        let mut steps = vec![
            "own chain",
            "top level: undefined",
            "package stats: undefined",
            "base stub: undefined",
            "chain from main.R",
            "top level: undefined",
        ];
        steps.push(sourcing);
        if sourcing != "sourcing main.R: definite" {
            steps.push("package p: definite");
        }
        (String::from(ty), self::steps(&steps), inferences)
    };
    let observe = |cost: &CostDb| {
        let (ty, steps) = observe_y(&cost.db, helper, "f\n");
        (ty, steps, cost.inferences_of(y))
    };
    assert_eq!(
        observe(&cost),
        expected("1L", "sourcing main.R: definite", 1)
    );

    let mut edit = |text: &str| {
        files[0]
            .set_source_text_override(&mut cost.db)
            .to(Some(format!("library(p)\n{text}source(\"helper.R\")\n")));
        observe(&cost)
    };
    assert_eq!(
        edit("if (k) f <- 1L\n"),
        expected("1L | function()", "sourcing main.R: possible", 2)
    );
    assert_eq!(
        edit(""),
        expected("function()", "sourcing main.R: undefined", 3)
    );
    assert_eq!(
        edit("f <- 1L\n"),
        expected("1L", "sourcing main.R: definite", 4)
    );
}

// The scaling shapes of `oak_db`'s `tests/lookup_scaling.rs`, read through
// `place_load()` at the same use. Each expectation is a function of the shape's
// size, checked at every size of the sweep. Step evaluations match the goto
// walk's, including the lattice's exponential visits, but the tracked queries
// keyed by a sourcing call, `source_call_binds()` and `source_call_place()`,
// execute at most once per edge, cold, and not at all warm.

const SIZES: [usize; 3] = [2, 4, 8];

/// `p` exports `f`, which is a function in its namespace.
const P: (&str, &str, Option<&str>) = ("p", "export(f)\n", Some("f <- function() 1\n"));

#[test]
fn test_repeated_calls() {
    for between in ["", "other <- 1\n", "f <- 1\n"] {
        let bound = usize::from(between == "f <- 1\n");
        for size in SIZES {
            let base_visits = if bound == 1 { 2 } else { size + 1 };
            let cold = Cost {
                work: LookupCounts {
                    step_evaluations: size + 1 + base_visits,
                    alternative_builds: 1,
                    alternative_chains: size + 1,
                    tail_expansions: 3,
                    source_call_views: size + 1,
                    source_call_bindings: size,
                    file_layer_bindings: size,
                    ..LookupCounts::default()
                },
                cross_file_layers: 2,
                inherited_layers: 2,
                binding_at_source_call: size,
                source_call_binds: size,
                source_call_place: bound * (size - 1),
                infer_definition_types: bound * (size - 1),
                ..Cost::default()
            };
            let warm = Cost {
                work: LookupCounts {
                    step_evaluations: size + 1 + base_visits,
                    alternative_builds: 1,
                    alternative_chains: size + 1,
                    tail_expansions: 2,
                    source_call_bindings: size,
                    file_layer_bindings: size,
                    ..LookupCounts::default()
                },
                ..Cost::default()
            };
            let ty = if bound == 1 { "1" } else { "Unknown" };
            assert_eq!(
                repeated_calls_read(between, size),
                ([cold, warm], String::from(ty))
            );
        }
    }
}

#[test]
fn test_fan_in() {
    for (target, lazy, own) in [
        ("f\n", false, false),
        ("read <- function() f\n", true, false),
        ("f <- 1\nf\n", false, true),
    ] {
        for size in SIZES {
            let read = fan_in_read(target, size);
            if own {
                let cold = Cost {
                    work: LookupCounts {
                        step_evaluations: 1,
                        ..LookupCounts::default()
                    },
                    cross_file_layers: 1,
                    infer_definition_types: 1,
                    ..Cost::default()
                };
                let warm = Cost {
                    work: LookupCounts {
                        step_evaluations: 1,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                };
                assert_eq!(read, ([cold, warm], String::from("1")));
                continue;
            }
            let lazy = usize::from(lazy);
            let cold = Cost {
                work: LookupCounts {
                    step_evaluations: 2 * size + 2,
                    alternative_builds: 1,
                    alternative_chains: size + 1,
                    tail_expansions: 3 * size + 1,
                    source_call_views: size,
                    source_call_bindings: size,
                    file_layer_bindings: (1 + lazy) * size,
                    ..LookupCounts::default()
                },
                cross_file_layers: size + 1 + lazy * size,
                inherited_layers: size + 1,
                binding_at_source_call: size,
                source_call_binds: size,
                resolve_export: 1,
                ..Cost::default()
            };
            let warm = Cost {
                work: LookupCounts {
                    step_evaluations: 2 * size + 2,
                    alternative_builds: 1,
                    alternative_chains: size + 1,
                    tail_expansions: size + 1,
                    source_call_bindings: size,
                    file_layer_bindings: (1 + lazy) * size,
                    ..LookupCounts::default()
                },
                ..Cost::default()
            };
            assert_eq!(read, ([cold, warm], String::from("function()")));
        }
    }
}

#[test]
fn test_chain() {
    for root_binding in ["", "f <- 1\n"] {
        let bound = usize::from(!root_binding.is_empty());
        for depth in SIZES {
            let edges = depth - 1;
            let cold = Cost {
                work: LookupCounts {
                    step_evaluations: depth + 2 - bound,
                    alternative_builds: 1,
                    alternative_chains: 2,
                    tail_expansions: depth + 1,
                    source_call_views: edges,
                    source_call_bindings: edges,
                    file_layer_bindings: edges,
                    ..LookupCounts::default()
                },
                cross_file_layers: depth,
                inherited_layers: depth,
                binding_at_source_call: edges,
                source_call_binds: edges,
                source_call_place: bound,
                infer_definition_types: bound,
                ..Cost::default()
            };
            let warm = Cost {
                work: LookupCounts {
                    step_evaluations: depth + 2 - bound,
                    alternative_builds: 1,
                    alternative_chains: 2,
                    tail_expansions: 2,
                    source_call_bindings: edges,
                    file_layer_bindings: edges,
                    ..LookupCounts::default()
                },
                ..Cost::default()
            };
            let ty = if bound == 1 { "1" } else { "Unknown" };
            assert_eq!(
                chain_read(root_binding, depth),
                ([cold, warm], String::from(ty))
            );
        }
    }
}

/// The walk visits a shared ancestor's layers once in each parent's chain, so
/// step evaluations grow by `width^3` per added level, as in goto.
/// `source_call_binds()` executes once per edge, and `source_call_place()`
/// only at the root files' calls, where `f` is bound.
#[test]
fn test_lattice() {
    for root_binding in ["", "f <- 1\n"] {
        let bound = usize::from(!root_binding.is_empty());
        for (width, visits) in [(2, [6, 14, 22]), (3, [12, 39, 66])] {
            for (depth, visits) in (2..=4).zip(visits) {
                let files = width * depth + 1;
                let edges = width + (depth - 1) * width * width;
                let cold = Cost {
                    work: LookupCounts {
                        step_evaluations: 1 + visits + width + 1,
                        alternative_builds: 1,
                        alternative_chains: width + 1,
                        tail_expansions: files + width,
                        source_call_views: edges,
                        source_call_bindings: visits,
                        file_layer_bindings: visits,
                        ..LookupCounts::default()
                    },
                    cross_file_layers: files,
                    inherited_layers: files,
                    binding_at_source_call: edges,
                    source_call_binds: edges,
                    source_call_place: bound * width * width,
                    infer_definition_types: bound * width,
                    ..Cost::default()
                };
                let warm = Cost {
                    work: LookupCounts {
                        step_evaluations: 1 + visits + width + 1,
                        alternative_builds: 1,
                        alternative_chains: width + 1,
                        tail_expansions: width + 1,
                        source_call_bindings: visits,
                        file_layer_bindings: visits,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                };
                let ty = if bound == 1 { "1" } else { "Unknown" };
                assert_eq!(
                    lattice_read(width, depth, root_binding),
                    ([cold, warm], String::from(ty))
                );
            }
        }
    }
}

#[test]
fn test_fan_out() {
    for supplier in ["first", "last", "none"] {
        let (cold, warm, ty) = if supplier == "none" {
            let cold = Cost {
                work: LookupCounts {
                    step_evaluations: 2,
                    alternative_builds: 1,
                    alternative_chains: 1,
                    tail_expansions: 2,
                    ..LookupCounts::default()
                },
                cross_file_layers: 1,
                inherited_layers: 1,
                ..Cost::default()
            };
            let warm = Cost {
                work: LookupCounts {
                    step_evaluations: 2,
                    alternative_builds: 1,
                    alternative_chains: 1,
                    tail_expansions: 1,
                    ..LookupCounts::default()
                },
                ..Cost::default()
            };
            (cold, warm, "Unknown")
        } else {
            let cold = Cost {
                work: LookupCounts {
                    step_evaluations: 1,
                    tail_expansions: 1,
                    ..LookupCounts::default()
                },
                cross_file_layers: 1,
                resolve_export: 1,
                infer_definition_types: 1,
                ..Cost::default()
            };
            let warm = Cost {
                work: LookupCounts {
                    step_evaluations: 1,
                    ..LookupCounts::default()
                },
                ..Cost::default()
            };
            (cold, warm, "1")
        };
        for size in SIZES {
            assert_eq!(
                fan_out_read(supplier, size),
                ([cold, warm], String::from(ty))
            );
        }
    }
}

#[test]
fn test_unsourced_workspace() {
    let work = LookupCounts {
        step_evaluations: 2,
        alternative_builds: 1,
        alternative_chains: 1,
        tail_expansions: 1,
        ..LookupCounts::default()
    };
    let cold = Cost {
        work,
        cross_file_layers: 1,
        inherited_layers: 1,
        ..Cost::default()
    };
    let warm = Cost {
        work,
        ..Cost::default()
    };
    for size in SIZES {
        assert_eq!(
            unsourced_workspace_read(size),
            ([cold, warm], String::from("Unknown"))
        );
    }
}

fn repeated_calls_read(between: &str, size: usize) -> ([Cost; 2], String) {
    let calls = vec!["source('target.R')\n"; size].join(between);
    scaling_read(&[(String::from("caller.R"), calls)], "f\n", &[])
}

fn fan_in_read(target: &str, size: usize) -> ([Cost; 2], String) {
    let callers: Vec<(String, String)> = (0..size)
        .map(|index| {
            (
                format!("caller{index}.R"),
                String::from("library(p)\nsource('target.R')\n"),
            )
        })
        .collect();
    scaling_read(&callers, target, &[P])
}

fn chain_read(root_binding: &str, depth: usize) -> ([Cost; 2], String) {
    let mut scripts = Vec::new();
    for level in 1..depth {
        let next = if level + 1 == depth {
            String::from("target.R")
        } else {
            format!("f{}.R", level + 1)
        };
        let binding = if level == 1 { root_binding } else { "" };
        scripts.push((
            format!("f{level}.R"),
            format!("{binding}source('{next}')\n"),
        ));
    }
    scaling_read(&scripts, "f\n", &[])
}

/// `depth` levels of `width` files. Each file sources every file of the next
/// level, and the files of the last level source `target.R`.
fn lattice_read(width: usize, depth: usize, root_binding: &str) -> ([Cost; 2], String) {
    let mut scripts = Vec::new();
    for level in 0..depth {
        let calls: String = if level + 1 == depth {
            String::from("source('target.R')\n")
        } else {
            (0..width)
                .map(|column| format!("source('f{}_{column}.R')\n", level + 1))
                .collect()
        };
        let binding = if level == 0 { root_binding } else { "" };
        for column in 0..width {
            scripts.push((format!("f{level}_{column}.R"), format!("{binding}{calls}")));
        }
    }
    scaling_read(&scripts, "f\n", &[])
}

fn fan_out_read(supplier: &str, size: usize) -> ([Cost; 2], String) {
    let mut target = String::new();
    let mut children = Vec::new();
    for index in 0..size {
        let path = format!("child{index}.R");
        target.push_str(&format!("source('{path}')\n"));
        let binds = match supplier {
            "first" => index == 0,
            "last" => index + 1 == size,
            _ => false,
        };
        let contents = if binds { "f <- 1\n" } else { "other <- 1\n" };
        children.push((path, String::from(contents)));
    }
    target.push_str("f\n");
    scaling_read(&children, &target, &[])
}

fn unsourced_workspace_read(size: usize) -> ([Cost; 2], String) {
    let unused: Vec<(String, String)> = (1..size)
        .map(|index| (format!("unused{index}.R"), String::from("other <- 1\n")))
        .collect();
    scaling_read(&unused, "read <- function() f\n", &[])
}

/// The cold and warm costs of the read of `f` that ends `target.R`, and the
/// type both reads give, in a workspace of `scripts` and `target.R` with
/// `packages` installed.
fn scaling_read(
    scripts: &[(String, String)],
    target: &str,
    packages: &[(&str, &str, Option<&str>)],
) -> ([Cost; 2], String) {
    let mut cost = CostDb::new();
    if !packages.is_empty() {
        install_packages(&mut cost, packages);
    }
    let mut files: Vec<(&str, &str)> = scripts
        .iter()
        .map(|(path, contents)| (path.as_str(), contents.as_str()))
        .collect();
    files.push(("target.R", target));
    let file = workspace_scripts(&mut cost, &files)[scripts.len()];
    let Some(prefix) = target.strip_suffix("f\n") else {
        panic!("`target` must end with a read of `f`");
    };
    let offset = TextSize::from(prefix.len() as u32);
    let (cold, cold_ty) = cost.measured_read(file, offset);
    let (warm, warm_ty) = cost.measured_read(file, offset);
    assert_eq!(cold_ty, warm_ty);
    ([cold, warm], cold_ty)
}

#[test]
fn a_local_callee_reads_only_the_snapshots_it_needs() {
    let mut cost = CostDb::new();
    let helper = "
        function() {
            f <- function(outer) 1
            g <- function(outer) 2
            function() {
                f <- 1
                g <- function(inner) 3
                f(); f(); g(); g()
            }
        }
    ";
    let file = workspace_scripts(&mut cost, &[
        ("caller.R", "source('helper.R')"),
        ("helper.R", helper),
    ])[1];
    for (name, steps, inferences) in [("g()", 1, 1), ("f()", 2, 2)] {
        let warm = Cost {
            work: LookupCounts {
                step_evaluations: steps,
                ..LookupCounts::default()
            },
            ..Cost::default()
        };
        assert_eq!(cost.costs(file, &offsets(&cost.db, file, name)), [
            Cost {
                infer_definition_types: inferences,
                ..warm
            },
            warm
        ]);
    }
}

/// A lazy read in a sourced file can see a later overwrite by its caller.
/// Only a non-function there needs the caller's search path, and neither
/// case needs to resolve the bindings at the call itself.
#[test]
fn a_covered_callee_builds_caller_tails_only_for_non_functions() {
    for (write, expected, tails) in [
        ("function(later) 1", "function(own) | function(later)", 0),
        ("1", "function(own)", 1),
    ] {
        let mut cost = CostDb::new();
        let helper = workspace_scripts(&mut cost, &[
            ("main.R", &format!("source('helper.R'); f <- {write}")),
            ("helper.R", "f <- function(own) 0; h <- function() f()"),
        ])[1];
        let read = offsets(&cost.db, helper, "f()")[0];
        for cold in [1, 0] {
            let (counts, ty) = cost.measured_read(helper, read);
            assert_eq!(ty, expected);
            assert_eq!(counts.work.alternative_builds, tails);
            assert_eq!(counts.work.alternative_chains, tails);
            assert_eq!(counts.work.end_of_file_reads, 0);
            assert_eq!(counts.work.file_layer_bindings, 1);
            assert_eq!(counts.source_call_place, cold);
        }
        assert_eq!(cost.executions("writes_after_source_call"), 1);
        assert_eq!(cost.executions("has_writes_after_source"), 1);
        assert_eq!(cost.executions("binding_at_source_call"), 0);
        assert_eq!(cost.executions("end_of_file_place"), 0);
    }
}

#[test]
fn a_callee_depends_on_the_sibling_place_not_its_definition() {
    let mut cost = CostDb::new();
    let files = workspace_package(&mut cost, &[
        ("a.R", "f <- function(old) NULL"),
        ("b.R", "f <- 1"),
        ("c.R", "y <- f()\ny\n"),
    ]);
    let y = definition_of_y(&cost.db, files[2]);
    for (text, expected) in [
        ("f <- 1", 1),
        ("if (flag) f <- 1 else f <- 1", 1),
        ("f <- function() 1", 2),
        ("f <- function() 2", 2),
    ] {
        files[1]
            .set_source_text_override(&mut cost.db)
            .to(Some(text.to_string()));
        let ty = place_load_at(&cost.db, files[2], "y\n", place_load);
        assert_eq!(ty.display(&cost.db).to_string(), "Unknown");
        assert_eq!(cost.inferences_of(y), expected);
        assert_eq!(cost.executions("infer_scope_types"), 0);
    }
}

/// Unlike the direct reads above, measure a whole scope as hover infers it,
/// including calls that belong to separate definition queries.
#[test]
fn repeated_heads_share_a_walk_per_snapshot() {
    for prefix in ["", "function() {\n"] {
        let mut cost = CostDb::new();
        let calls: String = (0..100)
            .map(|i| format!("x{i} <- missing_head(1)\n"))
            .collect();
        let suffix = if prefix.is_empty() { "" } else { "}" };
        let source = format!("{prefix}{calls}{suffix}");
        let file = workspace_scripts(&mut cost, &[("main.R", &source)])[0];
        let offset = offsets(&cost.db, file, "missing_head")[99];
        for (text, walks) in [
            (&source, 1),
            (&source, 0),
            (&source.replace("x0 ", "z0 "), 1),
        ] {
            file.set_source_text_override(&mut cost.db)
                .to(Some(text.clone()));
            reset_lookup_counts();
            let ty = SemanticModel::new(&cost.db, file).type_at(offset);
            assert_eq!(ty, Some(Type::Unknown));
            assert_eq!(lookup_counts().alternative_builds, walks);
        }
    }
}

#[test]
fn repeated_heads_share_a_lazy_enclosing_snapshot() {
    let mut cost = CostDb::new();
    let file = workspace_scripts(&mut cost, &[(
        "main.R",
        r#"f <- function(x) x; function() { f <- 1; f(1); "f"(2) }"#,
    )])[0];
    let offset = offsets(&cost.db, file, "\"f\"")[0];
    reset_lookup_counts();
    let ty = SemanticModel::new(&cost.db, file).type_at(offset);
    assert_eq!(
        ty.map(|ty| ty.display(&cost.db).to_string()).as_deref(),
        Some("function(x)")
    );
    assert_eq!(lookup_counts().step_evaluations, 2);
}

#[test]
fn repeated_sourcing_paths_share_possible_attaches() {
    let mut cost = CostDb::new();
    install_packages(&mut cost, &[(
        "mask",
        "export(stop)",
        Some("stop <- function(...) 'safe'"),
    )]);
    let files = workspace_scripts(&mut cost, &[
        ("main.R", "if (flag) library(mask); source('mid.R')"),
        ("mid.R", "source('h.R'); source('h.R')"),
        ("h.R", "stop(1); stop(2)"),
    ]);
    let helper = files[2];
    let offsets = offsets(&cost.db, helper, "stop(");
    let uncertain = "(function(..., call. = TRUE, domain = NULL) -> Never) | Unknown";
    for &offset in &offsets {
        let (_, ty) = cost.measured_read(helper, offset);
        assert_eq!(ty, uncertain);
        assert_eq!(cost.executions("File::caller_attach_events"), 1);
    }

    // Moving the call rechecks the possible attaches, but only changing the answer
    // should re-run the head's inference.
    for (text, expected, checks, heads) in [
        (None, uncertain, 1, 1),
        (
            Some("# shift\nif (flag) library(mask); source('mid.R')"),
            uncertain,
            2,
            1,
        ),
        (
            Some("source('mid.R'); if (flag) library(mask)"),
            "function(..., call. = TRUE, domain = NULL) -> Never",
            3,
            2,
        ),
    ] {
        if let Some(text) = text {
            files[0]
                .set_source_text_override(&mut cost.db)
                .to(Some(text.to_string()));
        }
        let ty = SemanticModel::new(&cost.db, helper).type_at(offsets[0]);
        assert_eq!(
            ty.map(|ty| ty.display(&cost.db).to_string()).as_deref(),
            Some(expected)
        );
        assert_eq!(cost.executions("File::caller_attach_events"), checks);
        assert_eq!(cost.executions("callee_type("), heads);
    }
}

/// A caller can change which package might bind the head without changing
/// the unknown value it contributes. The report still has to change sides.
#[test]
fn a_possible_supplier_switch_backdates_the_head() {
    for code in ["f()", "run <- function() f()"] {
        let mut cost = CostDb::new();
        let packages = install_packages(&mut cost, &[
            ("p", "export(f)", Some("f <- function(first) 1")),
            ("q", "export(f)", Some("f <- function(second) 2")),
        ]);
        let files = workspace_scripts(&mut cost, &[
            ("main.R", "if (flag) library(p); source('h.R')"),
            ("h.R", code),
        ]);
        let helper = files[1];
        let offset = offsets(&cost.db, helper, "f()")[0];
        for (index, package) in packages.iter().enumerate() {
            if index == 1 {
                files[0]
                    .set_source_text_override(&mut cost.db)
                    .to(Some("if (flag) library(q); source('h.R')".to_string()));
            }
            let db = &cost.db;
            assert_eq!(
                SemanticModel::new(db, helper).type_at(offset),
                Some(Type::Unknown)
            );
            assert_eq!(cost.executions("File::caller_attach_events"), index + 1);
            assert_eq!(cost.executions("callee_type("), 1);
            assert_eq!(cost.executions("Package::namespace_decision"), index);
            assert_eq!(cost.executions("Package::namespace_value"), 0);
            assert_eq!(cost.executions("Package::namespace_sites"), index);
            assert_eq!(
                Resolver::new(db)
                    .resolve_at(helper, offset)
                    .into_definitions()
                    .iter()
                    .map(|def| def.file(db))
                    .collect::<Vec<_>>(),
                package.source_files(db)
            );
            let Some(report) = Resolver::new(db).suppliers_at(helper, offset) else {
                panic!("Missing report")
            };
            assert_eq!(report.packages, [*package]);
            assert!(report.uncertain_attach);
            assert_eq!(helper.untyped_supplying_package_at(db, offset), None);
        }
        let Ok(namespace) = Namespace::parse("export(other)") else {
            panic!("Invalid namespace")
        };
        for (index, package) in packages.iter().enumerate() {
            package
                .set_namespace_override(&mut cost.db)
                .to(Some(namespace.clone()));
            let db = &cost.db;
            assert_eq!(
                SemanticModel::new(db, helper).type_at(offset),
                Some(Type::Unknown)
            );
            assert_eq!(cost.executions("callee_type("), index + 1);
            let Some(report) = Resolver::new(db).suppliers_at(helper, offset) else {
                panic!("Missing report")
            };
            assert_eq!(report.packages, packages[index + 1..]);
            assert_eq!(report.uncertain_attach, index == 0);
            assert_eq!(
                Resolver::new(db)
                    .resolve_at(helper, offset)
                    .into_definitions()
                    .len(),
                1 - index
            );
        }
    }
}

/// Folding nested calls needs no extra lookup walks. Renaming a target
/// rebuilds the shared walk but does not invalidate the declaration.
#[test]
fn repeated_declared_calls_share_the_lookup_and_declaration() {
    let mut cost = CostDb::new();
    let source: String = (0..100)
        .map(|i| format!("x{i} <- c(c(TRUE, 1L), 'a')\n"))
        .collect();
    let file = workspace_scripts(&mut cost, &[("main.R", &source)])[0];
    let offset = offsets(&cost.db, file, "(c(")[99];
    for (text, walks) in [
        (&source, 1),
        (&source, 0),
        (&source.replace("x0 ", "z0 "), 1),
    ] {
        file.set_source_text_override(&mut cost.db)
            .to(Some(text.clone()));
        reset_lookup_counts();
        let ty = SemanticModel::new(&cost.db, file).type_at(offset);
        assert_eq!(
            ty.map(|ty| ty.display(&cost.db).to_string()),
            Some(String::from(r#"c("1", "1", "a")"#))
        );
        assert_eq!(lookup_counts().alternative_builds, walks);
        assert_eq!(cost.executions("FunctionId < 'db >::declaration"), 1);
    }
}

#[test]
fn unrelated_repeated_attaches_backdate_the_heads() {
    let mut cost = CostDb::new();
    install_packages(&mut cost, &[
        ("r", "export(unrelated)", None),
        ("s", "export(unrelated)", None),
        ("x", "export(other)", None),
    ]);
    let main = |package: &str| {
        format!("if (flag) library({package}); library(x); library({package}); source('h.R')")
    };
    let files = workspace_scripts(&mut cost, &[("main.R", &main("r")), ("h.R", "f(); g()")]);
    for package in ["r", "s"] {
        files[0]
            .set_source_text_override(&mut cost.db)
            .to(Some(main(package)));
        for needle in ["f()", "g()"] {
            let offset = offsets(&cost.db, files[1], needle)[0];
            assert_eq!(
                SemanticModel::new(&cost.db, files[1]).type_at(offset),
                Some(Type::Unknown)
            );
        }
        assert_eq!(cost.executions("callee_type("), 2);
    }
}

#[test]
fn a_possible_supplier_without_sources_does_not_reinfer_an_unknown_head() {
    let mut cost = CostDb::new();
    install_packages(&mut cost, &[
        ("p", "export(f)", None),
        ("q", "export(f)", None),
    ]);
    let files = workspace_scripts(&mut cost, &[
        ("main.R", "if (flag) library(p); source('h.R')"),
        ("h.R", "run <- function() f()"),
    ]);
    let offset = offsets(&cost.db, files[1], "f()")[0];
    for package in ["p", "q"] {
        files[0]
            .set_source_text_override(&mut cost.db)
            .to(Some(format!("if (flag) library({package}); source('h.R')")));
        assert_eq!(
            SemanticModel::new(&cost.db, files[1]).type_at(offset),
            Some(Type::Unknown)
        );
        assert_eq!(cost.executions("callee_type("), 1);
        assert_eq!(cost.executions("Package::namespace_value"), 0);
    }
}
