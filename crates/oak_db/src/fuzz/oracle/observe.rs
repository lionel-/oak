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

use biome_rowan::AstNode;
use biome_rowan::AstPtr;
use biome_rowan::TextRange;
use oak_semantic::semantic_index::DefinitionKind;

use crate::fuzz::run::Answer;
use crate::test_path::path_name;
use crate::BindingKind;
use crate::Db;
use crate::Definition;
use crate::VisibleBinding;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Observation {
    /// Preserve order and duplicates: `File::resolve_at()` returns definitions
    /// in lookup order, then source order within a scope.
    Definitions(Vec<Resolved>),
    VisibleNames {
        entries: Vec<ObservedName>,
        incomplete: bool,
    },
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
                            // The path distinguishes two installs of the same name
                            // without querying either package's metadata.
                            VisibleBinding::PackageExport { package, kind } => {
                                ObservedBinding::PackageExport {
                                    description_path: path_name(package.description_path(db)),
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
    }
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
