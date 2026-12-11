//! Named package and re-export scenarios.

use std::collections::BTreeMap;

use super::file_specs;
use super::package_spec;
use super::program;
use super::query;
use super::replace;
use super::scripts_with;
use crate::fuzz::build::binding;
use crate::fuzz::build::function_def;
use crate::fuzz::build::library;
use crate::fuzz::build::reader;
use crate::fuzz::build::source;
use crate::fuzz::scenario::Op;
use crate::fuzz::scenario::Query;
use crate::fuzz::scenario::Scenario;
use crate::fuzz::scenario::Site;
use crate::fuzz::spec::DependsEdit;
use crate::fuzz::spec::FactsEdit;
use crate::fuzz::spec::FileId;
use crate::fuzz::spec::Owner;
use crate::fuzz::spec::PackageId;
use crate::fuzz::spec::PackageKind;
use crate::fuzz::spec::WorkspaceSpec;
use crate::NamespaceVisibility;

/// `pkga` has no local definition, so resolution follows its import to `pkgb`.
pub(super) fn acyclic_reexport_chain_resolves_to_the_definition() -> Scenario {
    let initial = WorkspaceSpec {
        installed: vec!["base".to_string()],
        packages: vec![
            package_spec("pkga", PackageKind::Workspace, &["exp_a"], &[(
                "exp_a", "pkgb",
            )]),
            package_spec("pkgb", PackageKind::Workspace, &["exp_a"], &[]),
        ],
        files: file_specs(Owner::Package(PackageId(1)), vec![(
            "R/a.R",
            program(vec![function_def("exp_a", vec![])]),
        )]),
        facts: Default::default(),
        depends: Default::default(),
    };
    Scenario::cold(
        initial,
        Query::PackageResolve(
            PackageId(0),
            "exp_a".to_string(),
            NamespaceVisibility::Exported,
        ),
        vec![],
    )
}

/// Neither package defines `exp_a` locally. Following their mutual re-exports
/// re-enters `Package::resolve()` with the same key.
pub(super) fn mutual_reexport_has_no_terminal_definition() -> Scenario {
    let initial = WorkspaceSpec {
        installed: vec![],
        packages: vec![
            package_spec("lib0", PackageKind::Library, &["exp_a"], &[(
                "exp_a", "lib1",
            )]),
            package_spec("lib1", PackageKind::Library, &["exp_a"], &[(
                "exp_a", "lib0",
            )]),
        ],
        // Library packages own no files. A lone script keeps the workspace
        // non-empty so `validate()` accepts the scenario.
        files: file_specs(Owner::Script, vec![(
            "a.R",
            program(vec![binding("val_a")]),
        )]),
        facts: Default::default(),
        depends: Default::default(),
    };
    Scenario::cold(
        initial,
        Query::PackageResolve(
            PackageId(0),
            "exp_a".to_string(),
            NamespaceVisibility::Exported,
        ),
        vec![],
    )
}

/// `lib0` re-exports from `lib1`, which re-exports from the workspace package
/// `pkgw`, which defines `exp_a` locally. Separates chain depth (two hops
/// through metadata-only packages) from the mutual-cycle case.
pub(super) fn reexport_chain_terminates_at_a_local_export() -> Scenario {
    let initial = WorkspaceSpec {
        installed: vec![],
        packages: vec![
            package_spec("lib0", PackageKind::Library, &["exp_a"], &[(
                "exp_a", "lib1",
            )]),
            package_spec("lib1", PackageKind::Library, &["exp_a"], &[(
                "exp_a", "pkgw",
            )]),
            package_spec("pkgw", PackageKind::Workspace, &["exp_a"], &[]),
        ],
        files: file_specs(Owner::Package(PackageId(2)), vec![(
            "R/a.R",
            program(vec![function_def("exp_a", vec![])]),
        )]),
        facts: Default::default(),
        depends: Default::default(),
    };
    Scenario::cold(
        initial,
        Query::PackageResolve(
            PackageId(0),
            "exp_a".to_string(),
            NamespaceVisibility::Exported,
        ),
        vec![],
    )
}

/// Renaming `pkgw`'s terminal definition transfers resolution between `exp_a` and `exp_b` without changing declarations or re-export edges.
pub(super) fn rename_moves_the_end_of_a_reexport_chain() -> Scenario {
    let initial = WorkspaceSpec {
        installed: vec![],
        packages: vec![
            package_spec("lib0", PackageKind::Library, &["exp_a", "exp_b"], &[
                ("exp_a", "lib1"),
                ("exp_b", "lib1"),
            ]),
            package_spec("lib1", PackageKind::Library, &["exp_a", "exp_b"], &[
                ("exp_a", "pkgw"),
                ("exp_b", "pkgw"),
            ]),
            package_spec("pkgw", PackageKind::Workspace, &["exp_a", "exp_b"], &[]),
        ],
        files: file_specs(Owner::Package(PackageId(2)), vec![(
            "R/a.R",
            program(vec![function_def("exp_a", vec![])]),
        )]),
        facts: Default::default(),
        depends: Default::default(),
    };
    let ops = vec![
        // Warm `exp_b` before the edit so its first resolution cannot observe the renamed definition.
        query(chain_entry("exp_b")),
        replace(FileId(0), program(vec![function_def("exp_b", vec![])])),
        query(chain_entry("exp_a")),
        query(chain_entry("exp_b")),
        replace(FileId(0), program(vec![function_def("exp_a", vec![])])),
        query(chain_entry("exp_a")),
        query(chain_entry("exp_b")),
    ];
    Scenario::cold(initial, chain_entry("exp_a"), ops)
}

fn chain_entry(name: &str) -> Query {
    Query::PackageResolve(
        PackageId(0),
        name.to_string(),
        NamespaceVisibility::Exported,
    )
}

/// A script attaches `lib0`, which re-exports `exp_a` from the workspace
/// package `pkgw`. The lazy lookup reaches `Package::resolve()` through the
/// attach's `ImportLayer::Package`, not through a direct `PackageResolve` entry.
pub(super) fn attached_package_consumer_resolves_a_reexport() -> Scenario {
    let initial = WorkspaceSpec {
        installed: vec!["base".to_string()],
        packages: vec![
            package_spec("lib0", PackageKind::Library, &["exp_a"], &[(
                "exp_a", "pkgw",
            )]),
            package_spec("pkgw", PackageKind::Workspace, &["exp_a"], &[]),
        ],
        files: {
            let mut files = file_specs(Owner::Package(PackageId(1)), vec![(
                "R/a.R",
                program(vec![function_def("exp_a", vec![])]),
            )]);
            files.extend(file_specs(Owner::Script, vec![(
                "a.R",
                program(vec![library("lib0"), reader(&["exp_a"])]),
            )]));
            files
        },
        facts: Default::default(),
        depends: Default::default(),
    };
    Scenario::cold(
        initial,
        Query::LazyLookup(FileId(1), "exp_a".to_string()),
        vec![],
    )
}

/// Adding `pkgw` to `lib0`'s `Depends:` makes `library(lib0)` expose `pkgw`'s
/// exports. Starting with a `DESCRIPTION` tests invalidation from a nonzero
/// revision. Removing the file tests the transition back to zero.
pub(super) fn depends_edit_attaches_and_detaches() -> Scenario {
    let initial = WorkspaceSpec {
        installed: vec!["base".to_string()],
        packages: vec![
            package_spec("lib0", PackageKind::Library, &[], &[]),
            package_spec("pkgw", PackageKind::Workspace, &["exp_a"], &[]),
        ],
        files: {
            let mut files = file_specs(Owner::Package(PackageId(1)), vec![(
                "R/a.R",
                program(vec![function_def("exp_a", vec![])]),
            )]);
            files.extend(file_specs(Owner::Script, vec![(
                "a.R",
                program(vec![library("lib0"), reader(&["exp_a"])]),
            )]));
            files
        },
        facts: Default::default(),
        depends: BTreeMap::from([("lib0".to_string(), Vec::new())]),
    };
    let lookup = Query::LazyLookup(FileId(1), "exp_a".to_string());
    Scenario::cold(initial, lookup.clone(), vec![
        Op::Depends(DependsEdit {
            package: "lib0".to_string(),
            depends: Some(vec!["pkgw".to_string()]),
        }),
        query(lookup.clone()),
        Op::Depends(DependsEdit {
            package: "lib0".to_string(),
            depends: None,
        }),
        query(lookup),
    ])
}

/// The attaching script enters the mutual re-export cycle through file
/// resolution, exercising recovery from a consumer request.
pub(super) fn attached_package_consumer_degrades_on_a_reexport_cycle() -> Scenario {
    let initial = WorkspaceSpec {
        installed: vec!["base".to_string()],
        packages: vec![
            package_spec("lib0", PackageKind::Library, &["exp_a"], &[(
                "exp_a", "lib1",
            )]),
            package_spec("lib1", PackageKind::Library, &["exp_a"], &[(
                "exp_a", "lib0",
            )]),
        ],
        files: file_specs(Owner::Script, vec![(
            "a.R",
            program(vec![library("lib0"), reader(&["exp_a"])]),
        )]),
        facts: Default::default(),
        depends: Default::default(),
    };
    Scenario::cold(
        initial,
        Query::LazyLookup(FileId(0), "exp_a".to_string()),
        vec![],
    )
}

/// `pkgc`'s own NAMESPACE carries `importFrom(pkgd, exp_a)` with no matching
/// `export()`, so a file inside `pkgc` sees `exp_a` through
/// `ImportLayer::From`, the collation-wide re-export layer, rather than
/// through an attach.
pub(super) fn namespace_import_layer_consumer_resolves_a_reexport() -> Scenario {
    let initial = WorkspaceSpec {
        installed: vec!["base".to_string()],
        packages: vec![
            package_spec("pkgc", PackageKind::Workspace, &[], &[("exp_a", "pkgd")]),
            package_spec("pkgd", PackageKind::Workspace, &["exp_a"], &[]),
        ],
        files: {
            let mut files = file_specs(Owner::Package(PackageId(0)), vec![(
                "R/a.R",
                program(vec![binding("val_c"), reader(&["exp_a"])]),
            )]);
            files.extend(file_specs(Owner::Package(PackageId(1)), vec![(
                "R/a.R",
                program(vec![function_def("exp_a", vec![])]),
            )]));
            files
        },
        facts: Default::default(),
        depends: Default::default(),
    };
    Scenario::cold(
        initial,
        Query::LazyLookup(FileId(0), "exp_a".to_string()),
        vec![],
    )
}

/// `lib0` exports `source`, so attaching it binds `source` as a plain export
/// (no registered effect) that shadows `base`'s `source()` effect through
/// `package_binding()`, before the search reaches `base`.
pub(super) fn package_export_shadows_the_source_effect() -> Scenario {
    let initial = WorkspaceSpec {
        installed: vec!["base".to_string()],
        packages: vec![package_spec("lib0", PackageKind::Library, &["source"], &[])],
        files: {
            let mut files = file_specs(Owner::Script, vec![(
                "a.R",
                program(vec![library("lib0"), source("b.R")]),
            )]);
            files.extend(file_specs(Owner::Script, vec![(
                "b.R",
                program(vec![binding("val_b")]),
            )]));
            files
        },
        facts: Default::default(),
        depends: Default::default(),
    };
    Scenario::cold(initial, Query::Diagnostics(FileId(0)), vec![])
}

/// Warm the same visible-names query across package settlement and changes to
/// the complete export list. Base supplies lower-priority exports throughout.
pub(super) fn export_name_facts_change_visible_names() -> Scenario {
    let mut initial = scripts_with(&["base", "coveragepkg"], vec![(
        "a.R",
        program(vec![
            library("coveragepkg"),
            library("patternpkg"),
            function_def("shared", vec![]),
        ]),
    )]);
    let mut pattern = package_spec("patternpkg", PackageKind::Library, &[], &[]);
    pattern.export_patterns.push("^[[:alpha:]]".to_string());
    initial.packages.push(pattern);
    initial.facts.apply(&FactsEdit::Ingest {
        package: "base".to_string(),
        export_names: Some(vec!["library".to_string(), "shared".to_string()]),
    });

    let ingest = |export_names| FactsEdit::Ingest {
        package: "patternpkg".to_string(),
        export_names,
    };
    let visible = Query::VisibleNamesAt(FileId(0), Site::Eof);
    let ops = [
        FactsEdit::Jobs(true),
        FactsEdit::Ingest {
            package: "coveragepkg".to_string(),
            export_names: None,
        },
        FactsEdit::Fail {
            package: "patternpkg".to_string(),
        },
        ingest(Some(vec![])),
        ingest(Some(vec![
            "shared".to_string(),
            "pattern_only".to_string(),
            "shared".to_string(),
        ])),
        ingest(None),
    ]
    .into_iter()
    .flat_map(|edit| [Op::Facts(edit), query(visible.clone())])
    .collect();
    Scenario::cold(initial, visible, ops)
}
