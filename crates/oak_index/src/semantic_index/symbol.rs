//! The names in a scope, and the sites that define and use them.

use std::iter;

use aether_syntax::AnyRExpression;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RForStatement;
use aether_syntax::RParameter;
use biome_rowan::AstPtr;
use biome_rowan::TextRange;
use oak_core::range::Ranged;
use oak_index_vec::define_index;
use oak_index_vec::IndexVec;
use rustc_hash::FxHashMap;
use url::Url;

use super::scope::ScopeId;

// Scope-local symbol identifier
define_index!(SymbolId);

// Scope-local definition site identifier
define_index!(DefinitionId);

// Scope-local use site identifier
define_index!(UseId);

/// A use site identified across the file: [`UseId`]s are scope-local, so
/// a use stored apart from its scope needs both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScopedUseId {
    pub scope: ScopeId,
    pub use_id: UseId,
}

// --- Symbol table (per scope) ---

// Read-only after construction. The builder uses `SymbolTableBuilder`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SymbolTable {
    symbols: IndexVec<SymbolId, Symbol>,

    // Note that ty uses `hashbrown::HashTable` to provide lookup by name
    // without storing the name twice
    by_name: FxHashMap<String, SymbolId>,
}

impl SymbolTable {
    pub fn get(&self, name: &str) -> Option<&Symbol> {
        self.by_name.get(name).map(|&id| &self.symbols[id])
    }

    pub fn id(&self, name: &str) -> Option<SymbolId> {
        self.by_name.get(name).copied()
    }

    pub fn symbol(&self, id: SymbolId) -> &Symbol {
        &self.symbols[id]
    }

    pub fn iter(&self) -> impl Iterator<Item = (SymbolId, &Symbol)> {
        self.symbols.iter()
    }

    pub fn len(&self) -> usize {
        self.symbols.len()
    }

    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }
}

#[derive(Debug, Default)]
pub(crate) struct SymbolTableBuilder {
    table: SymbolTable,
}

impl SymbolTableBuilder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn intern(&mut self, name: &str, flags: SymbolFlags) -> SymbolId {
        if let Some(&id) = self.table.by_name.get(name) {
            self.table.symbols[id].flags.insert(flags);
            return id;
        }
        let id = self.table.symbols.push(Symbol {
            name: name.to_owned(),
            flags,
        });
        self.table.by_name.insert(name.to_owned(), id);
        id
    }

    pub(crate) fn build(self) -> SymbolTable {
        self.table
    }
}

impl std::ops::Deref for SymbolTableBuilder {
    type Target = SymbolTable;

    fn deref(&self) -> &SymbolTable {
        &self.table
    }
}

// --- Symbol ---

// The unique identity of a name within a scope. A symbol is created the first
// time a name is encountered (as a binding or a use), and subsequent
// occurrences of the same name in that scope merge their flags into the
// existing symbol.
//
// Definitions and uses reference symbols via `SymbolId`. The symbol itself
// doesn't track where it's defined or used, that's the job of the `Definition`
// and `Use` lists. The symbol just records the name and summary flags (bound?
// used? parameter?).
//
// In ty, symbols live in a `PlaceTable` (which generalizes to include member
// access like `x.y`). `resolve_symbol()` walks the scope chain looking for a
// symbol with `IS_BOUND`. Future type inference will look up the symbol's
// definitions and infer a type from them.
#[derive(Debug, PartialEq, Eq)]
pub struct Symbol {
    pub(crate) name: String,
    pub(crate) flags: SymbolFlags,
}

impl Symbol {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn flags(&self) -> SymbolFlags {
        self.flags
    }
}

// Summary bits accumulated during the tree walk, so queries like "is this
// symbol bound in this scope?" are O(1) without scanning binding/use lists.
// Bitflags rather than a struct of bools for compact storage and composability.
//
// These flags are scope-level summaries, not fine-grained enough to
// implement LSP features directly. For example, `IS_BOUND` says "x is
// bound somewhere in this scope" but can't answer "which definition of x
// reaches this point?" or "is x defined before this use?". Use-def maps
// provide that precision. The flags remain useful for scope-level queries
// like `resolve_symbol` (which walks the scope chain checking
// `IS_BOUND`). They can also be useful as filters for
// short-circuiting unneeded expensive operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SymbolFlags(u8);

impl SymbolFlags {
    // Referenced by name in this scope.
    pub const IS_USED: Self = Self(1 << 0);
    // Given a value: assignment (`<-`, `=`, `->`) or parameter definition.
    pub const IS_BOUND: Self = Self(1 << 1);
    // Appears in a function's formal parameter list.
    pub const IS_PARAMETER: Self = Self(1 << 2);
    // Target of a super-assignment (`<<-`, `->>`). Recorded in the scope
    // where the expression lexically appears, not in the target ancestor
    // scope. Not visible to `resolve_symbol` (which checks `IS_BOUND`).
    pub const IS_SUPER_BOUND: Self = Self(1 << 3);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Returns `true` if `self` and `other` share at least one flag.
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

// --- Definition and Use sites ---

// A site where a symbol is bound (given a value) or declared (given a type
// constraint). Bridges the scope/symbol layer (which symbol, which scope)
// and the syntax layer (what construct created it, via `DefinitionKind`).
//
// A symbol can have multiple definitions in the same scope (e.g. `x <- 1`
// then `x <- 2`). In ty, `DefinitionKind` classifies the construct
// (assignment, parameter, for-variable) and carries a reference to the
// syntax node. This split matters for salsa: the kind is marked `#[no_eq]`
// so that editing the RHS of an assignment re-runs type inference for that
// definition without invalidating the definition's identity (file + scope +
// place) or the UseDefMap.
//
// Type inference will eventually take a definition as input and inspect
// the syntax node (via the kind) to determine the type.
//
// ty also classifies definitions into categories: `Binding` (gives a value),
// `Declaration` (constrains a type), or `DeclarationAndBinding` (both).
// For R, most definitions are bindings today, but function definitions are
// implicitly declarations (they declare a name as a function with a specific
// signature). Future `declare()` annotations will also produce pure
// declarations.
#[derive(Debug, PartialEq, Eq)]
pub struct Definition {
    pub(crate) kind: DefinitionKind,
    // TODO(salsa): Should become a PlaceId (like ty's `ScopedPlaceId`).
    pub(crate) symbol: SymbolId,
    pub(crate) range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefinitionKind {
    Assignment(AstPtr<RBinaryExpression>),
    SuperAssignment(AstPtr<RBinaryExpression>),
    /// A replacement write such as `x$a <- v`, `x[i] <- v` or `names(x)[2] <- v`.
    /// R rebinds the root name using its previous value. For example,
    /// `x$a <- v` becomes `` x <- `$<-`(x, "a", v) ``. `node` covers the whole
    /// assignment. A `<<-` form records no replacement definition. Its
    /// root stays a plain use unless captured, as in `names(quote(x)) <<- v`,
    /// where Oak records no use.
    ///
    /// The definition's range is the root identifier. `root_use` is the
    /// read before the write. Consumers follow it to find the bindings
    /// that supply the previous value. The use carries its own scope,
    /// which differs from the definition's scope when the write is routed
    /// to an owner scope, as in `on.exit(x$a <- v)`.
    Replacement {
        node: AstPtr<RBinaryExpression>,
        root_use: ScopedUseId,
    },
    Parameter(AstPtr<RParameter>),
    ForVariable(AstPtr<RForStatement>),
    /// A forwarding binding that resolves to a definition in another file.
    /// Consumers must chase the `file`/`name` chain to reach the actual origin.
    Import {
        call: AstPtr<RCall>,
        file: Url,
        name: String,
    },
    /// A binding created by a call (e.g. `assign("x", value)`) or a binding
    /// operator (`x %<>% f()`) rather than a syntactic `<-`. `node` is the whole
    /// binding expression (for its range and provenance), `name` the name
    /// argument or left operand (goto, rename), and `value` the expression
    /// whose value is bound (`None` when absent or implicit as in `%<>%`).
    Assign {
        node: AstPtr<AnyRExpression>,
        name: AstPtr<AnyRExpression>,
        value: Option<AstPtr<AnyRExpression>>,
    },
}

impl Definition {
    pub fn symbol(&self) -> SymbolId {
        self.symbol
    }

    pub fn kind(&self) -> &DefinitionKind {
        &self.kind
    }

    pub fn range(&self) -> TextRange {
        self.range
    }
}

impl Ranged for Definition {
    fn range(&self) -> TextRange {
        self.range()
    }
}

/// How R looks up the name. Only a direct name or string call head skips
/// non-functions. The name in `(f)()` is a value use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UseKind {
    Value,
    Function,
}

/// What a binding can supply when present. An unknown value remains a
/// candidate, but only evidence of a non-function permits a skip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CalleeKind {
    #[default]
    Unknown,
    NonFunction,
    Mixed,
}

impl CalleeKind {
    pub fn skips(self, kind: UseKind) -> bool {
        kind == UseKind::Function && matches!(self, Self::NonFunction | Self::Mixed)
    }

    pub fn competes(self, kind: UseKind) -> bool {
        kind == UseKind::Value || self != Self::NonFunction
    }

    pub fn join(self, other: Self) -> Self {
        if self == other {
            self
        } else if self.skips(UseKind::Function) || other.skips(UseKind::Function) {
            Self::Mixed
        } else {
            Self::Unknown
        }
    }
}

// A site where a symbol is referenced by name. In ty, use sites are tracked
// via `ScopedUseId` indices in a per-scope `AstIds` structure (mapping AST
// node positions to use IDs). Our flat list serves the same purpose: the
// `UseDefMap` will reference `UseId` indices into this list to connect each
// use to its reaching definitions.
//
// One written name can carry two uses: the expression use, which types the
// expression, and a lookup its callee adds by declaration. `occurrence_at()`
// and `occurrences_of()` pair them.
#[derive(Debug, PartialEq, Eq)]
pub struct Use {
    pub(crate) kind: UseKind,
    pub(crate) role: UseRole,
    pub(crate) symbol: SymbolId,
    pub(crate) range: TextRange,
}

/// Whether a use types its expression or is a lookup the callee adds. It
/// fits in the padding of `Use`, which stays 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UseRole {
    Expression,
    /// `possible` when only some candidates for the callee declare it.
    Lookup {
        possible: bool,
    },
}

impl Use {
    pub fn kind(&self) -> UseKind {
        self.kind
    }

    /// Whether this use types the expression at its range: a value read or
    /// a call head. A lookup that a callee adds at an argument is not.
    pub fn is_expression(&self) -> bool {
        self.role == UseRole::Expression
    }

    pub fn symbol(&self) -> SymbolId {
        self.symbol
    }

    pub fn range(&self) -> TextRange {
        self.range
    }
}

impl Ranged for Use {
    fn range(&self) -> TextRange {
        self.range()
    }
}

/// A written name with the uses recorded at it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Occurrence {
    pub(super) scope: ScopeId,
    pub(super) range: TextRange,
    pub(super) uses: OccurrenceUses,
}

/// The uses at one written name. Only these three shapes occur: a lookup a
/// callee adds is recorded only at a bare argument, after its value read,
/// or at a string, which has no expression use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OccurrenceUses {
    /// A value read, or a call head with kind [`UseKind::Function`].
    Expression { id: UseId, kind: UseKind },
    /// A bare argument of a `MatchFun` parameter: the value read, and the
    /// function lookup that applies only when the value is not a function.
    Fallback { read: UseId, lookup: ArgumentLookup },
    /// A string on a `MatchFun` or `GetFunction` parameter, which only the
    /// function lookup reads.
    Lookup(ArgumentLookup),
}

/// A function lookup a callee adds at an argument, as declared by
/// `MatchFun` or `GetFunction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgumentLookup {
    pub(super) id: UseId,
    pub(super) possible: bool,
}

impl Occurrence {
    pub fn scope(&self) -> ScopeId {
        self.scope
    }

    pub fn range(&self) -> TextRange {
        self.range
    }

    pub fn uses(&self) -> OccurrenceUses {
        self.uses
    }

    /// The use that types the expression, if any. A string argument has
    /// none.
    pub fn expression(&self) -> Option<UseId> {
        match self.uses {
            OccurrenceUses::Expression { id, .. } => Some(id),
            OccurrenceUses::Fallback { read, .. } => Some(read),
            OccurrenceUses::Lookup(_) => None,
        }
    }

    /// Every use recorded here, the expression use first.
    pub fn use_ids(&self) -> impl Iterator<Item = UseId> {
        let (first, second) = match self.uses {
            OccurrenceUses::Expression { id, .. } => (id, None),
            OccurrenceUses::Fallback { read, lookup } => (read, Some(lookup.id)),
            OccurrenceUses::Lookup(lookup) => (lookup.id, None),
        };
        iter::once(first).chain(second)
    }
}

impl ArgumentLookup {
    pub fn id(&self) -> UseId {
        self.id
    }

    /// Only some candidates for the callee declare this lookup.
    pub fn is_possible(&self) -> bool {
        self.possible
    }
}
