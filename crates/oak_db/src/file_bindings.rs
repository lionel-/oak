use std::collections::BTreeMap;

use aether_syntax::AnyRExpression;
use aether_syntax::RSyntaxNode;
use oak_core::syntax_ext::function_literal;
use oak_core::syntax_ext::RIdentifierExt;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::ScopeId;

use crate::definition::trace_replacements_locally;
use crate::definition::value_node;
use crate::definition::LocalReplacementTrace;
use crate::definition::OriginOrder;
use crate::Db;
use crate::Definition;
use crate::ExportEntry;
use crate::File;
use crate::Package;

/// What a top-level name is bound to, as far as the syntax shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub enum BindingKind {
    /// Every indexed definition assigns a function expression or a
    /// `.Primitive()` call, including values passed to `assign()`.
    Function,
    /// At least one binding has an unclassified value or is forwarded by
    /// `source()`. This includes non-function values, aliases, and names with
    /// both function and non-function definitions.
    Unknown,
}

impl BindingKind {
    /// The kind of a name bound both as `self` and as `other`: a function only
    /// if both are. At runtime the last binding usually wins, but conditional
    /// bindings and `.onLoad()` overrides make "last" unreliable, so any doubt
    /// gives unknown.
    pub fn merge(self, other: BindingKind) -> BindingKind {
        match (self, other) {
            (BindingKind::Function, BindingKind::Function) => BindingKind::Function,
            _ => BindingKind::Unknown,
        }
    }
}

/// Top-level names with their [`BindingKind`], sorted by name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Bindings {
    entries: BTreeMap<String, BindingKind>,
}

impl Bindings {
    pub(crate) fn from_entries(entries: BTreeMap<String, BindingKind>) -> Self {
        Self { entries }
    }

    pub fn get(&self, name: &str) -> Option<BindingKind> {
        self.entries.get(name).copied()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, BindingKind)> {
        self.entries
            .iter()
            .map(|(name, kind)| (name.as_str(), *kind))
    }

    fn insert(&mut self, name: &str, kind: BindingKind) {
        match self.entries.get_mut(name) {
            Some(existing) => *existing = existing.merge(kind),
            None => {
                self.entries.insert(name.to_string(), kind);
            },
        }
    }
}

#[salsa::tracked]
impl File {
    /// Classify the names from [`File::exports()`] using local definitions.
    /// Names forwarded by `source()` have unknown kinds.
    ///
    /// Keeping kinds in a separate query prevents a kind-only edit, such as
    /// `f <- 1` becoming `f <- function() 1`, from invalidating name resolution.
    /// Caching avoids recomputing kinds from [`File::parse()`], whose syntax
    /// trees may be evicted. Unchanged names and kinds retain the query's
    /// result revision.
    #[salsa::tracked(returns(ref))]
    pub fn bindings(self, db: &dyn Db) -> Bindings {
        let index = self.semantic_index(db);
        let root = self.parse(db).syntax();

        let mut bindings = Bindings::default();
        for (name, entries) in self.exports(db).iter() {
            let kind = if entries.iter().all(|entry| *entry == ExportEntry::Local) {
                local_kind(db, self, index, &root, name)
            } else {
                BindingKind::Unknown
            };
            bindings.insert(name, kind);
        }
        bindings
    }
}

#[salsa::tracked]
impl Package {
    /// Merge [`File::bindings()`] across [`Package::files()`]. A name bound in
    /// several files is a function only if every file classifies it as one.
    ///
    /// Re-exports through `importFrom()` and `export()` have no local binding.
    /// [`Package::resolve()`] follows them to their source package. This query
    /// does not follow re-exports, so it cannot enter a re-export cycle.
    #[salsa::tracked(returns(ref))]
    pub fn bindings(self, db: &dyn Db) -> Bindings {
        let mut bindings = Bindings::default();
        for file in self.files(db) {
            for (name, kind) in file.bindings(db).iter() {
                bindings.insert(name, kind);
            }
        }
        bindings
    }
}

impl<'db> Definition<'db> {
    /// Classify this definition using the same syntax rules as
    /// [`File::bindings()`]. A `source()` import, parameter or loop variable
    /// has [`BindingKind::Unknown`].
    ///
    /// Reads the definition's syntax tree. For top-level names, prefer
    /// [`File::bindings()`], which caches the kind merged across definitions.
    pub fn binding_kind(self, db: &'db dyn Db) -> BindingKind {
        let root = self.file(db).parse(db).syntax();
        definition_kind(self.kind(db), &root)
    }
}

// Replacement writes take the kind of the definitions they modify in this
// file, from `trace_replacements_locally()`.
fn local_kind(
    db: &dyn Db,
    file: File,
    index: &SemanticIndex,
    root: &RSyntaxNode,
    name: &str,
) -> BindingKind {
    let file_scope = ScopeId::from(0);
    let exported = index
        .export(name)
        .filter_map(|(def_id, _)| file.definition(db, file_scope, def_id));
    merged_kind(
        db,
        file,
        root,
        &trace_replacements_locally(db, exported, OriginOrder::FirstSeen),
    )
}

/// A name is a function only if every origin of `trace` assigns one. `root`
/// is `file`'s syntax tree. The kind is unknown when a replacement's root may
/// read a binding outside its file, or when there are no origins. A
/// definition in another file, such as one a `source()` import forwards to,
/// also has unknown kind. Reading the other file's [`File::bindings()`]
/// instead could form a query cycle, as when a sourced file modifies a
/// binding of the file that sources it.
pub(crate) fn merged_kind(
    db: &dyn Db,
    file: File,
    root: &RSyntaxNode,
    trace: &LocalReplacementTrace<'_>,
) -> BindingKind {
    if trace.leaves_file {
        return BindingKind::Unknown;
    }
    trace
        .origins
        .iter()
        .map(|definition| {
            if definition.file(db) == file {
                definition_kind(definition.kind(db), root)
            } else {
                BindingKind::Unknown
            }
        })
        .reduce(BindingKind::merge)
        .unwrap_or(BindingKind::Unknown)
}

fn definition_kind(kind: &DefinitionKind, root: &RSyntaxNode) -> BindingKind {
    match value_node(kind, root) {
        Some(value) if is_function_value(&value) => BindingKind::Function,
        _ => BindingKind::Unknown,
    }
}

fn is_function_value(value: &AnyRExpression) -> bool {
    match value {
        AnyRExpression::RCall(call) => matches!(
            call.function(),
            Ok(AnyRExpression::RIdentifier(ident)) if ident.name_text() == ".Primitive"
        ),
        _ => function_literal(value.clone()).is_some(),
    }
}
