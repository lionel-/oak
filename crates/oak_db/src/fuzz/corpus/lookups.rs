//! Edited scenarios that call every feature-facing lookup and
//! `File::export_values()` without a cycle.
//!
//! The comparison campaign skips every checkpoint after the first cycle
//! recovery, and every generated seed contains a source cycle. These seeds
//! have neither a source cycle nor a re-export cycle, so their checkpoints and
//! those of their acyclic descendants are compared.

use oak_semantic::fuzz::Expr;
use oak_semantic::fuzz::Replacement;
use oak_semantic::fuzz::Stmt;

use super::file_specs;
use super::package_spec;
use super::program;
use super::query;
use super::replace;
use super::scripts;
use crate::fuzz::build::binding;
use crate::fuzz::build::function_def;
use crate::fuzz::build::library;
use crate::fuzz::build::source;
use crate::fuzz::scenario::Query;
use crate::fuzz::scenario::Scenario;
use crate::fuzz::scenario::Site;
use crate::fuzz::spec::FileId;
use crate::fuzz::spec::Owner;
use crate::fuzz::spec::PackageId;
use crate::fuzz::spec::PackageKind;
use crate::fuzz::spec::WorkspaceSpec;
use crate::NamespaceVisibility;

/// `c.R` sources `b.R`, which sources `a.R`. Renaming `a.R`'s definition and
/// cutting `b.R`'s edge change what `c.R`'s lookups find without forming a
/// cycle. `c.R` ends with a use of `val_0` so the [`Site::LastIdentifier`]
/// lookups resolve a use through the chain rather than start at a definition.
pub(super) fn script_lookups_follow_a_rename_along_a_chain() -> Scenario {
    let initial = scripts(vec![
        ("a.R", program(vec![binding("val_0")])),
        ("b.R", program(vec![source("a.R"), binding("val_1")])),
        (
            "c.R",
            program(vec![source("b.R"), binding("val_2"), Stmt::use_of("val_0")]),
        ),
    ]);
    let ops = vec![
        query(Query::LazyLookup(FileId(2), "val_0".to_string())),
        query(Query::SuppliersAt(FileId(2), Site::LastIdentifier)),
        query(Query::VariableAt(FileId(2), Site::LastIdentifier)),
        query(Query::ResolvedUsesOf(FileId(2), "val_0".to_string())),
        query(Query::VisibleNamesAt(FileId(2), Site::Eof)),
        replace(FileId(0), program(vec![binding("val_3")])),
        query(Query::LazyLookup(FileId(2), "val_0".to_string())),
        query(Query::LazySuppliers(FileId(2), "val_3".to_string())),
        query(Query::ResolvedUsesOf(FileId(2), "val_0".to_string())),
        query(Query::VisibleNamesAt(FileId(2), Site::Eof)),
        replace(FileId(1), program(vec![binding("val_1")])),
        query(Query::ResolveAt(FileId(2), Site::LastIdentifier)),
        query(Query::VariableAt(FileId(2), Site::LastIdentifier)),
        replace(FileId(1), program(vec![source("a.R"), binding("val_1")])),
        query(Query::SuppliersAt(FileId(2), Site::LastIdentifier)),
        query(Query::LazySuppliers(FileId(2), "val_0".to_string())),
    ];
    let mut scenario = Scenario::cold(
        initial,
        Query::ResolveAt(FileId(2), Site::LastIdentifier),
        ops,
    );
    scenario.supply_lazy_uses();
    scenario
}

/// A script attaches `lib0`, which re-exports `exp_a` and `exp_b` from the
/// workspace package `pkgw`. Renaming `pkgw`'s definition moves the end of
/// both chains, and dropping the attach removes them from the script's view.
/// The script ends with a use of `exp_a` so the [`Site::LastIdentifier`]
/// lookups resolve a use through the attach rather than start at a definition.
pub(super) fn package_lookups_follow_a_reexport_rename() -> Scenario {
    let initial = WorkspaceSpec {
        installed: vec!["base".to_string()],
        packages: vec![
            package_spec("lib0", PackageKind::Library, &["exp_a", "exp_b"], &[
                ("exp_a", "pkgw"),
                ("exp_b", "pkgw"),
            ]),
            package_spec("pkgw", PackageKind::Workspace, &["exp_a", "exp_b"], &[]),
        ],
        files: {
            let mut files = file_specs(Owner::Package(PackageId(1)), vec![(
                "R/a.R",
                program(vec![function_def("exp_a", vec![])]),
            )]);
            files.extend(file_specs(Owner::Script, vec![(
                "a.R",
                program(vec![
                    library("lib0"),
                    binding("val_a"),
                    Stmt::use_of("exp_a"),
                ]),
            )]));
            files
        },
        facts: Default::default(),
        depends: Default::default(),
    };
    let ops = vec![
        query(Query::LazyLookup(FileId(1), "exp_a".to_string())),
        query(Query::LazySuppliers(FileId(1), "exp_a".to_string())),
        query(Query::VisibleNamesAt(FileId(1), Site::Eof)),
        query(Query::SuppliersAt(FileId(1), Site::LastIdentifier)),
        replace(FileId(0), program(vec![function_def("exp_b", vec![])])),
        query(chain_entry("exp_a")),
        query(chain_entry("exp_b")),
        query(Query::LazyLookup(FileId(1), "exp_b".to_string())),
        query(Query::VariableAt(FileId(1), Site::LastIdentifier)),
        query(Query::ResolvedUsesOf(FileId(1), "exp_b".to_string())),
        query(Query::VisibleNamesAt(FileId(1), Site::Eof)),
        replace(
            FileId(1),
            program(vec![binding("val_a"), Stmt::use_of("exp_a")]),
        ),
        query(Query::ResolveAt(FileId(1), Site::LastIdentifier)),
        query(Query::LazySuppliers(FileId(1), "exp_b".to_string())),
        replace(FileId(0), program(vec![function_def("exp_a", vec![])])),
        query(chain_entry("exp_a")),
    ];
    let mut scenario = Scenario::cold(initial, chain_entry("exp_a"), ops);
    scenario.supply_lazy_uses();
    scenario
}

/// `b.R` sources `a.R` and binds `val_1` to `a.R`'s `val_0`, `val_2` in both
/// branches of an `if`, `val_3` to a `c()` fold, and `val_4` to a `base::c()`
/// fold, whose value survives because it needs no lookup of `c`. The edits
/// change `a.R`'s constant without renaming it, make the branches disagree,
/// write through `names()`, and restore `a.R`, so `export_values()` on both
/// files changes while every name stays put.
pub(super) fn script_values_follow_a_constant_across_files() -> Scenario {
    let constant = |value: Expr| program(vec![Stmt::bind("val_0", value)]);
    let sourcing = |otherwise: Expr| {
        program(vec![
            source("a.R"),
            Stmt::bind("val_1", Expr::Ident("val_0".to_string())),
            Stmt::If {
                condition: Expr::Logical(None),
                then: vec![Stmt::bind("val_2", Expr::Str("a".to_string()))],
                otherwise: vec![Stmt::bind("val_2", otherwise)],
            },
            Stmt::bind("val_3", Expr::Apply {
                package: None,
                name: "c".to_string(),
                args: vec![Expr::Ident("val_0".to_string()), Expr::Num(2)],
            }),
            Stmt::bind("val_4", Expr::Apply {
                package: Some("base".to_string()),
                name: "c".to_string(),
                args: vec![Expr::Ident("val_0".to_string()), Expr::Num(2)],
            }),
            Stmt::use_of("val_1"),
        ])
    };
    let initial = scripts(vec![
        ("a.R", constant(Expr::Num(1))),
        ("b.R", sourcing(Expr::Str("a".to_string()))),
    ]);
    let ops = vec![
        query(Query::ExportValues(FileId(0))),
        replace(FileId(0), constant(Expr::Str("say".to_string()))),
        query(Query::ExportValues(FileId(1))),
        query(Query::ResolveAt(FileId(1), Site::LastIdentifier)),
        replace(FileId(1), sourcing(Expr::Logical(Some(true)))),
        query(Query::ExportValues(FileId(1))),
        replace(
            FileId(0),
            program(vec![
                Stmt::bind("val_0", Expr::Logical(None)),
                Stmt::Replace {
                    target: "val_0".to_string(),
                    form: Replacement::Names,
                    value: Expr::Null,
                },
            ]),
        ),
        query(Query::ExportValues(FileId(0))),
        query(Query::ExportValues(FileId(1))),
        replace(FileId(0), constant(Expr::Num(1))),
        query(Query::ExportValues(FileId(1))),
        query(Query::VariableAt(FileId(1), Site::LastIdentifier)),
    ];
    Scenario::cold(initial, Query::ExportValues(FileId(1)), ops)
}

fn chain_entry(name: &str) -> Query {
    Query::PackageResolve(
        PackageId(0),
        name.to_string(),
        NamespaceVisibility::Exported,
    )
}
