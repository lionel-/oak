//! What a file's calls and qualified names ask of packages and other files:
//! attaches, `source()` calls, callee lookups and namespace accesses.

use std::sync::Arc;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_index_vec::define_index;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use url::Url;

use super::scope::ScopeId;
use super::symbol::ScopedUseId;
use super::symbol::UseKind;
use crate::effects::FrameReads;
use crate::source_operation::SourceOperationLink;

// Zero-based walk-order position of a load-time `source()` call. Import layers
// store ranks rather than offsets so edits that only move a call's text leave
// the layers equal and let Salsa backdate them.
define_index!(SourceRank);

/// A cross-file call site recorded at parse time (`library()`,
/// `source()`, ...). Different kinds carry different downstream
/// semantics, see [`SemanticCallKind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticCall {
    pub(crate) kind: SemanticCallKind,
    pub(crate) range: TextRange,
    pub(crate) scope: ScopeId,
    pub(crate) operation: Option<SourceOperationLink>,
}

/// Coverage established by flow. Lack of evidence for full coverage does not
/// establish partial coverage; consumers represent unknown coverage separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathCoverage {
    Partial,
    Full,
}

/// A literal attach, or one forwarded from `source()` at this range.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(crate) struct AttachSite {
    pub(crate) package: String,
    pub(crate) range: TextRange,
    pub(crate) occurrence: AttachOccurrence,
}

/// Identifies one attach evaluation in the scan. A package and range alone
/// cannot distinguish two files that forward the same package through one
/// `sourceDir()` call. The walk maps each emitted occurrence to its own
/// `Attach` slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) struct AttachOccurrence(pub(crate) u32);

/// Consecutive uses share a single reaching set until attach flow changes.
pub(crate) type AttachCandidates = FxHashMap<TextSize, Arc<FxHashSet<AttachSite>>>;

/// Each set in [`AttachCandidates`] maps to one slice of `Attach` slots
/// in ascending order. All uses of that set share the slice.
pub(crate) type CandidateSlots = FxHashMap<TextSize, Arc<[usize]>>;

/// Where an attach is known to hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachRegion {
    /// A possible attach with no offset where it is known to hold.
    Unknown,
    /// From the call to its scope's end when every path to a later offset has the
    /// package attached. This includes calls that run on every path and the `else`
    /// call when both `if` arms attach the package.
    Unconditional,
    /// From the call to `end` only, the close of the arm or loop body that
    /// made it. Nothing outside is known, in either direction.
    ///
    /// The start isn't a field: it's always the call's own offset, so
    /// [`contains`](Self::contains) takes the `call` rather than storing a
    /// redundant start that could disagree with it.
    Conditional { end: TextSize },
}

impl AttachRegion {
    pub(super) fn coverage(&self) -> Option<PathCoverage> {
        match self {
            Self::Unknown => None,
            Self::Conditional { .. } => Some(PathCoverage::Partial),
            Self::Unconditional => Some(PathCoverage::Full),
        }
    }

    /// Whether the attach from `call` holds at `offset`.
    ///
    /// The package attaches after the call returns, so the region starts at
    /// `call.range().end()` and excludes every offset in `library(foo)`.
    pub fn contains(&self, call: &SemanticCall, offset: TextSize) -> bool {
        call.range().end() <= offset &&
            match self {
                AttachRegion::Unknown => false,
                AttachRegion::Unconditional => true,
                AttachRegion::Conditional { end } => offset <= *end,
            }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticCallKind {
    /// `library(pkg)` or `require(pkg)`: attaches a package to the
    /// search path. Contributes a fallback layer for unbound symbols.
    Attach {
        package: String,
        region: AttachRegion,
    },
    /// `source("path")`: injects the sourced file's top-level
    /// bindings into the scope that owns them, [`SemanticCall::scope()`].
    /// That is the calling scope, or the file scope for a global
    /// `source()` in an eager block of a standalone script. Local-scope
    /// semantics, not search-path semantics.
    ///
    /// `resolved` is the canonical URL the resolver mapped `path` to,
    /// or `None` if no resolver was provided, the resolver couldn't
    /// resolve the path, or the call is a deferred reload of the file
    /// being indexed, which the scan doesn't follow.
    Source { path: String, resolved: Option<Url> },
}

impl SemanticCall {
    pub fn kind(&self) -> &SemanticCallKind {
        &self.kind
    }

    /// The whole call's trimmed range, for diagnostics that want to point at it.
    pub fn range(&self) -> TextRange {
        self.range
    }

    /// Where the call starts, which is what flow ordering compares.
    pub fn offset(&self) -> TextSize {
        self.range.start()
    }

    pub fn scope(&self) -> ScopeId {
        self.scope
    }

    /// The rank for [`SemanticIndex::source_selection()`] and this target's
    /// position in load order. Returns `None` for an attach or a `source()`
    /// call in a lazy scope.
    ///
    /// [`SemanticIndex::source_selection()`]: super::SemanticIndex::source_selection
    pub fn source_operation(&self) -> Option<SourceOperationLink> {
        self.operation
    }
}

/// An imported bare callee whose resolution informed an indexing decision.
/// Sourcing files can supply different imports, so inherited-shadow checks
/// resolve `name` in each sourcing context and compare the handlers used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalleeDependency {
    pub(crate) name: String,
    pub(crate) range: TextRange,
    /// For [`CalleeUsage::Lookups`], the environment arguments the scan
    /// read at the call `range` to decide where its lookups read. Empty for
    /// the other usages.
    pub(crate) frame_reads: FrameReads,
    pub(crate) usage: CalleeUsage,
    pub(crate) site: CalleeSite,
    pub(crate) continuation: CalleeContinuation,
    /// See [`CalleeDependency::evaluated_at()`].
    pub(crate) evaluated_at: Option<TextRange>,
}

/// The exact lookup occurrence. A scan-only head selects the enclosing
/// scope and attach snapshot in the finished index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalleeSite {
    Indexed(ScopedUseId),
    ScanOnly { head: TextRange, kind: UseKind },
}

/// A definite step hides older writes in this frame. For a callee, a
/// non-function in any reaching step leaves the enclosing frame reachable.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameCoverage {
    covered: bool,
    skipped: bool,
}

impl FrameCoverage {
    #[must_use]
    pub fn advance(self, definite: bool, skipped: bool) -> Self {
        stdext::soft_assert!(!self.covered);
        Self {
            covered: self.covered || definite,
            skipped: self.skipped || skipped,
        }
    }

    /// Append the separately recorded own step after later loader members.
    #[must_use]
    pub fn combine(self, own: Self) -> Self {
        self.advance(own.covered, own.skipped)
    }

    pub fn covered(self) -> bool {
        self.covered
    }

    pub fn ends_path(self) -> bool {
        self.covered && !self.skipped
    }
}

/// What remains after the file's own step, before any loader siblings.
/// Even an open shared frame can already have an outward path. This is
/// coverage, not a list of own competitors: a path won by a local binding
/// agrees in both contexts. The lint compares the remaining paths only;
/// it cannot describe every standalone alternative from this summary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CalleeContinuation(pub(crate) FrameCoverage);

impl CalleeContinuation {
    pub fn shared(self) -> FrameCoverage {
        self.0
    }
}

/// Which part of the callee's handlers the indexing decision used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CalleeUsage {
    /// The call's own effects, for an attach or source call, or for a
    /// `return()` that transfers control out of a function or evaluated
    /// body.
    Effects,
    /// The callee's value handler, consulted to statically evaluate an
    /// argument of an effect call (`c()` in `source(c("a.R"))`).
    Value,
    /// The callee's declaration, whose lookups the index records at the
    /// arguments (`"f"` in `lapply(xs, "f")`).
    Lookups,
}

impl CalleeDependency {
    pub fn site(&self) -> CalleeSite {
        self.site
    }

    pub fn frame_reads(&self) -> &FrameReads {
        &self.frame_reads
    }
    pub fn continuation(&self) -> CalleeContinuation {
        self.continuation
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The whole call's trimmed range.
    pub fn range(&self) -> TextRange {
        self.range
    }

    pub fn usage(&self) -> CalleeUsage {
        self.usage
    }

    /// The helper call that consumed a lookup in its body. For example,
    /// in `f <- function() source(p); f()`, the lookup site is inside
    /// `source(p)` but the evaluation point is `f()`.
    ///
    /// Compare sourcing contexts, file bindings and attaches at the helper
    /// call. Oak records a body lookup here only if the call's attaches
    /// still apply. The continuation describes which paths remain open
    /// after searching the helper's frame and the bindings at the call.
    ///
    /// `None` for a lookup consumed where it is written, including the
    /// separate lookup made by the body's own scan.
    pub fn evaluated_at(&self) -> Option<TextRange> {
        self.evaluated_at
    }
}

/// An indexed `package::symbol` or `package:::symbol` access. Bare `package::`
/// and `package:::` accesses also identify a package dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceAccess {
    pub(crate) package: String,
    pub(crate) symbol: Option<String>,
    pub(crate) kind: NamespaceAccessKind,
    pub(crate) offset: TextSize,
}

impl NamespaceAccess {
    pub(crate) fn new(
        package: String,
        symbol: Option<String>,
        kind: NamespaceAccessKind,
        offset: TextSize,
    ) -> Self {
        Self {
            package,
            symbol,
            kind,
            offset,
        }
    }

    pub fn package(&self) -> &str {
        &self.package
    }

    pub fn symbol(&self) -> Option<&str> {
        self.symbol.as_deref()
    }

    pub fn kind(&self) -> NamespaceAccessKind {
        self.kind
    }

    pub fn offset(&self) -> TextSize {
        self.offset
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceAccessKind {
    /// `::`
    Export,
    /// `:::`
    Internal,
}
