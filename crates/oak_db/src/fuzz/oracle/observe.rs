//! Projects query results onto owned values that can cross database
//! boundaries.
//!
//! Salsa identities are database-local, so the incremental and fresh results
//! compare workspace-relative paths, names, and ranges instead.
//!
//! This projection must not execute queries against the historical database.
//! `Definition::name_range()` calls `File::parse()`, which can warm state under
//! test. Use the `AstPtr` stored by `DefinitionKind` instead, accepting the
//! binding node range, including trivia, rather than the name-token range.

use std::collections::BTreeMap;

use biome_rowan::AstNode;
use biome_rowan::AstPtr;
use biome_rowan::TextRange;
use oak_index::semantic_index::DefinitionKind;
use oak_index::value::Value;
use oak_index::ExportFact;

use crate::fuzz::run::Answer;
use crate::test_path::path_name;
use crate::BindingKind;
use crate::Db;
use crate::Definition;
use crate::Package;
use crate::SupplierEvidence;
use crate::SupplierReport;
use crate::VisibleBinding;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Observation {
    /// Preserve order and duplicates: `File::resolve_at()` returns definitions
    /// in lookup order, then in the order of the index walk within a scope.
    Definitions(Vec<Resolved>),
    VisibleNames {
        entries: Vec<ObservedName>,
        incomplete: bool,
    },
    /// `None` when the offset is not on a name.
    Suppliers(Option<ObservedReport>),
    /// `None` when the offset is not on a variable.
    Variable(Option<ObservedVariable>),
    /// In the order of `File::uses_of()`.
    ResolvedUses(Vec<ObservedUse>),
    /// Sorted by name, since `File::export_values()` is a hash map.
    Values(BTreeMap<String, ExportFact<Value>>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservedReport {
    pub(crate) paths: Vec<ObservedPath>,
    pub(crate) uncertain_attach: bool,
    /// Description paths of the consulted packages, in first-encounter order.
    pub(crate) packages: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservedPath {
    /// `None` for the file's own context.
    pub(crate) sourcing_file: Option<String>,
    pub(crate) suppliers: Vec<ObservedSupplier>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservedSupplier {
    pub(crate) declared_by: Option<String>,
    pub(crate) evidence: ObservedEvidence,
    pub(crate) definite: bool,
}

/// A [`SupplierEvidence`] with each package replaced by its description path,
/// which tells two installs of the same name apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ObservedEvidence {
    UnidentifiedEnvironment,
    Definitions {
        definitions: Vec<Resolved>,
        route: Vec<String>,
    },
    MixedReexport {
        definitions: Vec<Resolved>,
    },
    Exported {
        route: Vec<String>,
    },
    LazyData {
        package: String,
        binds: bool,
    },
    PatternExport {
        package: String,
    },
    ConditionalExport {
        package: String,
    },
    UnknownPackage {
        name: String,
    },
    Unindexed {
        package: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservedVariable {
    pub(crate) name: String,
    pub(crate) range: TextRange,
    pub(crate) definitions: Vec<Resolved>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservedUse {
    pub(crate) range: TextRange,
    pub(crate) definitions: Vec<Resolved>,
    pub(crate) replacement: Option<Resolved>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservedName {
    pub(crate) name: String,
    pub(crate) bindings: Vec<ObservedBinding>,
    pub(crate) export_blocked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ObservedBinding {
    Definition {
        definition: Resolved,
        kind: BindingKind,
    },
    PackageExport {
        description_path: String,
        kind: BindingKind,
    },
}

/// Retains ranges to distinguish same-name bindings of the same kind in one
/// file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) kind: KindTag,
    pub(crate) range: TextRange,
    pub(crate) forward: Option<Forward>,
}

/// A [`DefinitionKind`] variant without database-local syntax pointers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KindTag {
    Assignment,
    SuperAssignment,
    Replacement,
    Parameter,
    ForVariable,
    Import,
    Assign,
}

/// Retains an `Import` target to distinguish forwarding bindings with the same
/// name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Forward {
    pub(crate) file: String,
    pub(crate) name: String,
}

pub(crate) fn observe<'db>(db: &'db dyn Db, answer: Answer<'db>) -> Observation {
    match answer {
        Answer::Definitions(definitions) => {
            Observation::Definitions(observe_definitions(db, definitions))
        },
        Answer::VisibleNames(names) => Observation::VisibleNames {
            entries: names
                .entries
                .iter()
                .map(|entry| ObservedName {
                    name: entry.name.text(db).to_string(),
                    bindings: entry
                        .bindings
                        .iter()
                        .map(|binding| match *binding {
                            VisibleBinding::Definition { definition, kind } => {
                                ObservedBinding::Definition {
                                    definition: resolved(db, definition),
                                    kind,
                                }
                            },
                            VisibleBinding::PackageExport { package, kind } => {
                                ObservedBinding::PackageExport {
                                    description_path: package_path(db, package),
                                    kind,
                                }
                            },
                        })
                        .collect(),
                    export_blocked: entry.export_blocked,
                })
                .collect(),
            incomplete: names.incomplete,
        },
        Answer::Suppliers(report) => {
            Observation::Suppliers(report.map(|report| observe_report(db, report)))
        },
        Answer::Variable(variable) => {
            Observation::Variable(variable.map(|(name, range, definitions)| ObservedVariable {
                name: name.text(db).to_string(),
                range: *range,
                definitions: observe_definitions(db, definitions),
            }))
        },
        Answer::ResolvedUses(uses) => Observation::ResolvedUses(
            uses.iter()
                .map(|resolved_use| ObservedUse {
                    range: resolved_use.range,
                    definitions: observe_definitions(db, &resolved_use.definitions),
                    replacement: resolved_use
                        .replacement
                        .map(|replacement| resolved(db, replacement)),
                })
                .collect(),
        ),
        Answer::Values(values) => Observation::Values(
            values
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        ),
    }
}

fn observe_report<'db>(db: &'db dyn Db, report: &SupplierReport<'db>) -> ObservedReport {
    ObservedReport {
        paths: report
            .paths
            .iter()
            .map(|path| ObservedPath {
                sourcing_file: path.sourcing_file.map(|file| path_name(file.path(db))),
                suppliers: path
                    .suppliers
                    .iter()
                    .map(|supplier| ObservedSupplier {
                        declared_by: supplier
                            .declared_by
                            .map(|package| package_path(db, package)),
                        evidence: observe_evidence(db, &supplier.evidence),
                        definite: supplier.definite,
                    })
                    .collect(),
            })
            .collect(),
        uncertain_attach: report.uncertain_attach,
        packages: report
            .packages
            .iter()
            .map(|package| package_path(db, *package))
            .collect(),
    }
}

fn observe_evidence<'db>(db: &'db dyn Db, evidence: &SupplierEvidence<'db>) -> ObservedEvidence {
    let route = |route: &[Package]| -> Vec<String> {
        route
            .iter()
            .map(|package| package_path(db, *package))
            .collect()
    };
    match evidence {
        SupplierEvidence::UnidentifiedEnvironment => ObservedEvidence::UnidentifiedEnvironment,
        SupplierEvidence::Definitions {
            definitions,
            route: packages,
        } => ObservedEvidence::Definitions {
            definitions: observe_definitions(db, definitions),
            route: route(packages),
        },
        SupplierEvidence::MixedReexport { definitions } => ObservedEvidence::MixedReexport {
            definitions: observe_definitions(db, definitions),
        },
        SupplierEvidence::Exported { route: packages } => ObservedEvidence::Exported {
            route: route(packages),
        },
        SupplierEvidence::LazyData { package, binds } => ObservedEvidence::LazyData {
            binds: *binds,
            package: package_path(db, *package),
        },
        SupplierEvidence::PatternExport { package } => ObservedEvidence::PatternExport {
            package: package_path(db, *package),
        },
        SupplierEvidence::ConditionalExport { package } => ObservedEvidence::ConditionalExport {
            package: package_path(db, *package),
        },
        SupplierEvidence::UnknownPackage { name } => {
            ObservedEvidence::UnknownPackage { name: name.clone() }
        },
        SupplierEvidence::Unindexed { package } => ObservedEvidence::Unindexed {
            package: package.map_or_else(|| String::from("base"), |base| package_path(db, base)),
        },
    }
}

/// The path distinguishes two installs of the same name without querying
/// either package's metadata.
fn package_path(db: &dyn Db, package: Package) -> String {
    path_name(package.description_path(db))
}

pub(crate) fn observe_definitions<'db>(
    db: &'db dyn Db,
    definitions: &[Definition<'db>],
) -> Vec<Resolved> {
    definitions.iter().map(|def| resolved(db, *def)).collect()
}

fn resolved<'db>(db: &'db dyn Db, definition: Definition<'db>) -> Resolved {
    let (kind, range, forward) = project(definition.kind(db));

    Resolved {
        path: path_name(definition.file(db).path(db)),
        name: definition.name(db).text(db).to_string(),
        kind,
        range,
        forward,
    }
}

fn project(kind: &DefinitionKind) -> (KindTag, TextRange, Option<Forward>) {
    match kind {
        DefinitionKind::Assignment(ptr) => (KindTag::Assignment, node_range(ptr), None),
        DefinitionKind::SuperAssignment(ptr) => (KindTag::SuperAssignment, node_range(ptr), None),
        DefinitionKind::Replacement { node, .. } => (KindTag::Replacement, node_range(node), None),
        DefinitionKind::Parameter(ptr) => (KindTag::Parameter, node_range(ptr), None),
        DefinitionKind::ForVariable(ptr) => (KindTag::ForVariable, node_range(ptr), None),
        DefinitionKind::Import { call, file, name } => {
            // Compare the raw URL text produced by resolution rather than
            // introducing separate path normalization.
            let forward = Forward {
                file: file.as_str().to_string(),
                name: name.clone(),
            };
            (KindTag::Import, node_range(call), Some(forward))
        },
        DefinitionKind::Assign { node, .. } => (KindTag::Assign, node_range(node), None),
    }
}

/// Reads `AstPtr`'s stored source range without resolving it against a syntax
/// tree.
fn node_range<N: AstNode>(ptr: &AstPtr<N>) -> TextRange {
    ptr.syntax_node_ptr().text_range()
}
