use aether_syntax::AnyRExpression;
use aether_syntax::AnyRParameterName;
use aether_syntax::RBinaryExpression;
use aether_syntax::RParameter;
use aether_syntax::RSyntaxNode;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::Direction;
use biome_rowan::TextRange;
use oak_core::syntax_ext::assignment_target_root;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RIdentifierExt;
use oak_semantic::semantic_index::DefinitionId;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::ScopedUseId;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use crate::Db;
use crate::File;
use crate::Name;

/// A name binding identified by `(file, scope, name)`.
///
/// `Definition` is a salsa-tracked entity. Identity is determined by the
/// untracked fields, so the same `(file, scope, name)` tuple maps to the same
/// salsa id across revisions, even when the source position of the binding
/// shifts. This mirrors ty's `Definition<'db>` shape (see
/// `crates/ty_python_semantic/src/semantic_index/definition.rs`).
///
/// `kind` is the binding's [`DefinitionKind`] from `oak_semantic`. Marked
/// `#[tracked]` so it isn't part of the entity's identity: edits that change
/// the AST update `kind` in place while the salsa id (keyed on `file`, `scope`,
/// `name`) stays stable. Without `#[tracked]`, every AST change would produce a
/// new entity id and invalidate all consumers, including those that only care
/// about identity.
///
/// Also `no_eq` because the embedded `AstPtr`s shift on any edit moving the
/// binding's line, so backdating would never fire. The point isn't backdating,
/// it's per-field invalidation.
#[salsa::tracked(debug)]
pub struct Definition<'db> {
    /// The file containing the binding.
    #[returns(copy)]
    pub file: File,
    /// The scope within `file` where the binding is introduced.
    #[returns(copy)]
    pub scope: ScopeId,
    /// The interned name being bound. Stable across revisions for the
    /// same identifier text.
    pub name: Name<'db>,
    /// The classified binding expression containing both the identifier and
    /// definition.
    #[tracked]
    #[no_eq]
    pub kind: DefinitionKind,
}

impl<'db> Definition<'db> {
    /// Source range of the bound name (the `x` in `x <- 1`, the `"x"` in
    /// `"x" <- 1`, the root `x` in `names(x)[2] <- v`, etc.). Returns `None`
    /// for `Import` kinds, which don't have a name token at the binding site
    /// (consumers follow the chain via [`File::resolve()`]).
    pub fn name_range(self, db: &'db dyn crate::Db) -> Option<TextRange> {
        let parse = self.file(db).parse(db);
        let root = parse.tree().syntax().clone();
        Some(name_node(self.kind(db), &root)?.text_trimmed_range())
    }

    /// Returns the formal parameters as written in the bound function's source.
    /// The value must be a function definition, either `function(...)` or
    /// `\(...)`. Other values, including `.Primitive()` calls, and bindings
    /// for parameters, loop variables or `source()` imports return `None`.
    ///
    /// Callers read one callee at a time, so this uses the memoized
    /// [`File::parse()`] tree without a separate tracked query.
    pub fn formals(self, db: &'db dyn crate::Db) -> Option<Vec<Formal>> {
        let root = self.file(db).parse(db).syntax();
        let AnyRExpression::RFunctionDefinition(function) = value_node(self.kind(db), &root)?
        else {
            return None;
        };
        let parameters = function.parameters().ok()?;

        let formals = parameters
            .items()
            .iter()
            .filter_map(|parameter| formal(&parameter.ok()?))
            .collect();
        Some(formals)
    }
}

/// What [`navigation_targets()`] and [`trace_replacements()`] find behind a
/// set of definitions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplacementTrace<'db> {
    /// The replacement writes met along the way, inputs included, in
    /// first-seen order without duplicates.
    pub replacements: Vec<Definition<'db>>,
    /// The other definitions: inputs that are not replacement writes, and the
    /// definitions reaching each replacement's root use, in first-seen order
    /// without duplicates.
    pub origins: Vec<Definition<'db>>,
}

/// What [`trace_replacements_locally()`] finds behind a set of definitions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LocalReplacementTrace<'db> {
    /// As [`ReplacementTrace::origins`], limited to the definitions each root
    /// reaches in its own file's semantic index, with `source()` imports
    /// replaced by the definitions they forward to.
    pub(crate) origins: Vec<Definition<'db>>,
    /// Whether some root may read a binding that `origins` doesn't list: it
    /// reaches no binding of its file on some path, or a `source()` import
    /// that forwards to no definition.
    pub(crate) leaves_file: bool,
}

/// The navigation targets of a lookup's `definitions`: each replacement write
/// is followed back to the bindings it modifies, through
/// [`trace_replacements()`]. Goto, references, rename and completions call
/// this on the definitions a lookup returns, whether the lookup is at a use
/// ([`File::resolve_at()`], [`File::resolved_uses_of()`]), behind a
/// `source()` import or a file's export (`File::resolve_definition()`,
/// `File::resolve_export()`), or in a package namespace
/// ([`Package::resolve()`]).
///
/// Raw lookup never calls this projection. Replacement traversal resolves
/// each root through `File::resolve_use()`, and the lookup walk, tracked
/// queries such as [`File::resolve()`] and `binding_at_source_call()`, and
/// rename's closure over uses all read the raw definitions. A raw answer
/// keeps each replacement write as a definition of its own, which a chain of
/// writes needs to link each write to the next.
///
/// [`Package::resolve()`]: crate::Package::resolve
pub fn navigation_targets<'db>(
    db: &'db dyn Db,
    definitions: impl IntoIterator<Item = Definition<'db>>,
) -> ReplacementTrace<'db> {
    trace_replacements(db, definitions)
}

/// Follows each replacement write such as `x$a <- v` to the definitions its
/// root use reads, recursively, so successive writes like
/// `x$a <- 1; x$b <- 2` lead back to `x`'s plain bindings. The root use
/// resolves as a cursor on it would, through [`File::resolve_at()`]'s
/// lookup, so a write in a sourced file can lead back to the sourcing file's
/// bindings at the `source()` call.
///
/// Navigation and kinds treat a replacement as part of the binding it
/// modifies, while each caller decides whether the writes themselves count.
/// A loop's back edge can make a replacement reach itself, directly or
/// through a file that sources its file twice. The trace visits each
/// definition once, which ends those cycles.
///
/// Tracked queries use [`trace_replacements_locally()`] instead, which stays
/// within each root's file.
pub(crate) fn trace_replacements<'db>(
    db: &'db dyn Db,
    definitions: impl IntoIterator<Item = Definition<'db>>,
) -> ReplacementTrace<'db> {
    trace(
        db,
        definitions,
        RootLookup::CrossFile,
        OriginOrder::FirstSeen,
    )
    .0
}

/// [`trace_replacements()`] restricted to the reaching definitions in each
/// root's own file, without sourcing contexts or loader layers. A reaching
/// `source()` import forwards through [`File::resolve_definition()`], which
/// reads the target's exports rather than use lookup. Tracked queries use it
/// so that classifying a file's names doesn't depend on full use lookup,
/// which reads inherited sourcing layers and the workspace's sourcing map. A
/// caller that classifies the origins treats
/// [`LocalReplacementTrace::leaves_file`] as an origin of unknown kind.
///
/// `order` sets the order of [`LocalReplacementTrace::origins`].
pub(crate) fn trace_replacements_locally<'db>(
    db: &'db dyn Db,
    definitions: impl IntoIterator<Item = Definition<'db>>,
    order: OriginOrder,
) -> LocalReplacementTrace<'db> {
    let (trace, leaves_file) = trace(db, definitions, RootLookup::Local, order);
    LocalReplacementTrace {
        origins: trace.origins,
        leaves_file,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootLookup {
    Local,
    CrossFile,
}

/// The order of a trace's origins. Both orders list each origin once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OriginOrder {
    /// Depth first in input order, and in each root's reaching order, each
    /// origin at its first visit.
    FirstSeen,
    /// Depth first from the last input, and from each root's last reaching
    /// definition, each origin at its first visit. A root's reaching
    /// definitions come in definition order with the runtime winner of a
    /// `source()` import last, so an origin that reaches a root through
    /// several paths is listed at its latest possible write. Reversing a
    /// [`OriginOrder::FirstSeen`] trace instead lists it at its earliest.
    LatestFirst,
}

/// Returns the trace and whether a root left its file under
/// [`RootLookup::Local`].
fn trace<'db>(
    db: &'db dyn Db,
    definitions: impl IntoIterator<Item = Definition<'db>>,
    lookup: RootLookup,
    order: OriginOrder,
) -> (ReplacementTrace<'db>, bool) {
    let mut visited = FxHashSet::default();
    let mut trace = ReplacementTrace::default();
    let mut leaves_file = false;
    // Popping from the end visits definitions depth first, in input order
    // for `FirstSeen` and from the last input for `LatestFirst`.
    let push = |pending: &mut Vec<Definition<'db>>, definitions: Vec<Definition<'db>>| match order {
        OriginOrder::FirstSeen => pending.extend(definitions.into_iter().rev()),
        OriginOrder::LatestFirst => pending.extend(definitions),
    };
    let mut pending = Vec::new();
    push(&mut pending, definitions.into_iter().collect());

    while let Some(definition) = pending.pop() {
        if !visited.insert(definition) {
            continue;
        }
        let DefinitionKind::Replacement { root_use, .. } = *definition.kind(db) else {
            trace.origins.push(definition);
            continue;
        };
        trace.replacements.push(definition);

        let file = definition.file(db);
        let local = local_root_definitions(db, file, root_use);
        let replaced = match lookup {
            // File-scope bindings join the loader environment at the file's
            // load position, where another file can shadow them, so only a
            // root bound in a function or other inner scope keeps its local
            // answer. A root reading a `source()` import also defers to use
            // lookup, which owns how navigation follows imports.
            RootLookup::CrossFile
                if local.leaves_file || local.reaches_file_scope || local.forwards_import =>
            {
                file.resolve_use(db, root_use.scope, root_use.use_id)
            },
            RootLookup::CrossFile => local.definitions,
            RootLookup::Local => {
                leaves_file |= local.leaves_file;
                local.definitions
            },
        };
        push(&mut pending, replaced);
    }
    (trace, leaves_file)
}

/// The definitions of `file` reaching the use `root`, from its scope
/// outward, with `source()` imports forwarded to their targets' exports.
struct LocalRoot<'db> {
    definitions: Vec<Definition<'db>>,
    /// The use may fall through the file's scopes, or read a `source()`
    /// import that forwards to no definition.
    leaves_file: bool,
    reaches_file_scope: bool,
    /// The use may read a `source()` import, whose forwarded definitions are
    /// in `definitions`.
    forwards_import: bool,
}

fn local_root_definitions<'db>(db: &'db dyn Db, file: File, root: ScopedUseId) -> LocalRoot<'db> {
    let index = file.semantic_index(db);
    let file_scope = ScopeId::from(0);
    let mut local = LocalRoot {
        definitions: Vec::new(),
        leaves_file: false,
        reaches_file_scope: false,
        forwards_import: false,
    };
    let mut may_be_unbound = true;
    for (scope, bindings) in index.reaching_bindings(root.scope, root.use_id) {
        may_be_unbound = bindings.may_be_unbound();
        local.reaches_file_scope |= scope == file_scope;
        for &def_id in bindings.definitions() {
            if matches!(
                index.definitions(scope)[def_id].kind(),
                DefinitionKind::Import { .. }
            ) {
                let forwarded = file.resolve_definition(db, scope, def_id);
                local.forwards_import = true;
                local.leaves_file |= forwarded.is_empty();
                local.definitions.extend(forwarded);
                continue;
            }
            local.definitions.extend(file.definition(db, scope, def_id));
        }
    }
    local.leaves_file |= may_be_unbound;
    local
}

/// A function parameter as written in its definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Formal {
    /// The parameter name without backticks, `...` for dots.
    pub name: String,
    /// Source text of the default expression on one line, `None` without a
    /// default. Comments are dropped and each run of whitespace or newlines
    /// between tokens becomes one space, so a signature label can show the
    /// default inline, and a `#` comment in a multiline default can't turn
    /// the rest of the label into a comment.
    pub default: Option<String>,
}

fn formal(parameter: &RParameter) -> Option<Formal> {
    let name = match parameter.name().ok()? {
        AnyRParameterName::RIdentifier(identifier) => identifier.name_text(),
        AnyRParameterName::RDots(dots) => dots.syntax().text_trimmed().to_string(),
        AnyRParameterName::RDotDotI(dot_dot_i) => dot_dot_i.syntax().text_trimmed().to_string(),
        AnyRParameterName::RBogusParameterName(_) => return None,
    };

    // While the user is typing `function(x = )`, keep the parameter even
    // though its default is missing and R would reject the definition.
    let default = parameter
        .default()
        .and_then(|default| default.value().ok())
        .map(|value| one_line_text(value.syntax()));

    Some(Formal { name, default })
}

/// The tokens of `node` separated by one space wherever the source has trivia
/// between them. Trivia holds whitespace, newlines and comments, so this
/// drops comments.
fn one_line_text(node: &RSyntaxNode) -> String {
    let mut text = String::new();
    let mut separated = false;
    for token in node.descendants_tokens(Direction::Next) {
        if !text.is_empty() && (separated || !token.leading_trivia().is_empty()) {
            text.push(' ');
        }
        text.push_str(token.text_trimmed());
        separated = !token.trailing_trivia().is_empty();
    }
    text
}

/// The syntax node of the bound name for `kind`.
fn name_node(kind: &DefinitionKind, root: &RSyntaxNode) -> Option<RSyntaxNode> {
    let node = match kind {
        DefinitionKind::Assignment(ptr) | DefinitionKind::SuperAssignment(ptr) => {
            assignment_target(&ptr.to_node(root))?.into_syntax()
        },
        DefinitionKind::Replacement { node, .. } => {
            let target = assignment_target(&node.to_node(root))?;
            assignment_target_root(&target)?.into_syntax()
        },
        DefinitionKind::Parameter(ptr) => {
            let node = ptr.to_node(root);
            node.name().ok()?.into_syntax()
        },
        DefinitionKind::ForVariable(ptr) => {
            let node = ptr.to_node(root);
            node.variable().ok()?.into_syntax()
        },
        DefinitionKind::Assign { name, .. } => name.to_node(root).into_syntax(),
        // No name token at the binding site
        DefinitionKind::Import { .. } => return None,
    };
    Some(node)
}

fn assignment_target(node: &RBinaryExpression) -> Option<AnyRExpression> {
    if node.is_right_assignment() {
        node.right().ok()
    } else {
        node.left().ok()
    }
}

/// The assigned value, accounting for assignment direction and `assign()`.
/// Returns `None` for parameters, loop variables, imports or a missing value.
/// Replacement writes also return `None`, since their assigned value is the
/// replacement function's result, not the assignment's right-hand side.
pub(crate) fn value_node(kind: &DefinitionKind, root: &RSyntaxNode) -> Option<AnyRExpression> {
    match kind {
        DefinitionKind::Assignment(ptr) | DefinitionKind::SuperAssignment(ptr) => {
            let node = ptr.to_node(root);
            if node.is_right_assignment() {
                node.left().ok()
            } else {
                node.right().ok()
            }
        },
        DefinitionKind::Assign { value, .. } => Some(value.as_ref()?.to_node(root)),
        DefinitionKind::Replacement { .. } |
        DefinitionKind::Parameter(_) |
        DefinitionKind::ForVariable(_) |
        DefinitionKind::Import { .. } => None,
    }
}

#[salsa::tracked]
impl<'db> File {
    /// Look up the `Definition` entity for the binding at `(scope, def_id)` in
    /// this file. The entity has already been minted in [`File::definitions`]
    /// and this is a plain lookup. The salsa id stays stable across edits that
    /// renumber `def_id`.
    pub(crate) fn definition(
        self,
        db: &'db dyn Db,
        scope_id: ScopeId,
        def_id: DefinitionId,
    ) -> Option<Definition<'db>> {
        self.definitions(db)
            .by_site
            .get(&DefinitionSite { scope_id, def_id })
            .copied()
    }

    /// Mint every `Definition` in this file, keyed by its `(scope, def_id)`
    /// site. This is the single `Definition::new` call site: every resolution
    /// path looks entities up here rather than minting its own, so the same
    /// binding has one salsa id no matter how it's reached.
    ///
    /// Identity is `(file, scope, name)` (see [`Definition`]). `def_id` is only
    /// the lookup key, never part of identity, so inserting a binding earlier
    /// in a scope doesn't churn the ids of the others.
    #[salsa::tracked(returns(ref))]
    fn definitions(self, db: &'db dyn Db) -> Definitions<'db> {
        let index = self.semantic_index(db);
        let mut by_site = FxHashMap::default();

        for scope_id in index.scope_ids() {
            let symbols = index.symbols(scope_id);
            for (def_id, def) in index.definitions(scope_id).iter() {
                let name = Name::new(db, symbols.symbol(def.symbol()).name());
                let definition = Definition::new(db, self, scope_id, name, def.kind().clone());
                by_site.insert(DefinitionSite { scope_id, def_id }, definition);
            }
        }

        Definitions { by_site }
    }
}

/// Every `Definition` in a file, keyed by its definition site.
#[derive(Debug, PartialEq, Eq, salsa::SalsaValue)]
struct Definitions<'db> {
    by_site: FxHashMap<DefinitionSite, Definition<'db>>,
}

/// Map key for [`Definitions`]: a binding's `(scope, def_id)` site.
///
/// Mirrors ty's `DefinitionNodeKey`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, salsa::SalsaValue)]
struct DefinitionSite {
    scope_id: ScopeId,
    def_id: DefinitionId,
}
