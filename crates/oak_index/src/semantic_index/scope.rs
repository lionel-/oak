//! The scopes of a file, when and where their code runs, and the arguments they
//! capture as code.

use std::ops::Range;

use aether_syntax::AnyRExpression;
use biome_rowan::AstNode;
use biome_rowan::AstPtr;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::range::Ranged;
use oak_index_vec::define_index;
use smallvec::SmallVec;

// File-local scope identifier
define_index!(ScopeId);

// --- Scope ---

// A lexical scope within a file. Each scope has its own symbol table,
// definitions, and uses. The scope chain (via `parent`) is always bounded
// by the file: walking `parent` from any scope eventually reaches the
// `File` scope which itself has `parent: None`.
//
// `function()` creates `Function` scopes. NSE constructs like `local()`,
// `with()`, `test_that()` create scopes according to the argument effects
// the scan resolved at each call.
#[derive(Debug, PartialEq, Eq)]
pub struct Scope {
    pub(crate) parent: Option<ScopeId>,
    pub(crate) kind: ScopeKind,
    pub(crate) captures: CapturedRegions,
    pub(crate) range: TextRange,
    // Scopes are allocated in preorder, so a scope's descendants always
    // occupy a contiguous range of IDs. This lets `child_scopes` and
    // `scope_at` work by range arithmetic instead of pointer chasing.
    pub(crate) descendants: Range<ScopeId>,
}

/// Arguments skipped by the walk, in source order. Holes run in the
/// capturing scope.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CapturedRegions(Box<[CapturedRegion]>);

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CapturedRegion {
    argument: AstPtr<AnyRExpression>,
    range: TextRange,
    holes: Box<[CaptureHole]>,
}

#[derive(Debug, PartialEq, Eq)]
struct CaptureHole {
    expression: AstPtr<AnyRExpression>,
    range: TextRange,
}

impl CapturedRegion {
    pub(crate) fn new<'a>(
        argument: &AnyRExpression,
        holes: impl Iterator<Item = &'a AnyRExpression>,
    ) -> Self {
        Self {
            argument: AstPtr::new(argument),
            range: argument.syntax().text_trimmed_range(),
            holes: holes
                .map(|expression| CaptureHole {
                    expression: AstPtr::new(expression),
                    range: expression.syntax().text_trimmed_range(),
                })
                .collect(),
        }
    }
}

impl CapturedRegions {
    pub(crate) fn new(mut regions: Vec<CapturedRegion>) -> Self {
        // Assignment walks the right side before the left.
        regions.sort_unstable_by_key(|region| region.range.start());
        Self(regions.into())
    }

    /// `None` means visit the argument itself. A captured argument can be
    /// its own hole, as in `function(x) substitute(x)`. Resolve all holes
    /// against the argument from the indexed revision or visit none.
    pub fn captured_holes(
        &self,
        argument: &AnyRExpression,
    ) -> Option<impl Iterator<Item = AnyRExpression>> {
        if self.0.is_empty() {
            return None;
        }
        let start = argument.syntax().text_trimmed_range().start();
        let first = self
            .0
            .partition_point(|region| region.range.start() < start);
        let pointer = AstPtr::new(argument);
        let capture = self.0[first..]
            .iter()
            .take_while(|region| region.range.start() == start)
            .find(|region| region.argument == pointer)?;
        let holes = capture
            .holes
            .iter()
            .map(|hole| {
                let node = hole
                    .expression
                    .syntax_node_ptr()
                    .as_node_near(argument.syntax())?;
                AnyRExpression::cast(node)
                    .filter(|expression| expression.syntax().text_trimmed_range() == hole.range)
            })
            .collect::<Option<SmallVec<[_; 2]>>>();
        let holes = holes.unwrap_or_else(|| {
            log::error!(
                "Capture at {:?} does not match the indexed syntax tree",
                capture.range
            );
            SmallVec::new()
        });
        Some(holes.into_iter())
    }

    /// Every enclosing capture must admit the token through a hole. The
    /// intersection of those holes and the scope limits ancestor lookup.
    pub fn analysis_range_at(&self, mut range: TextRange, offset: TextSize) -> Option<TextRange> {
        for capture in self.0.iter() {
            if capture.range.start() > offset {
                break;
            }
            if capture.range.contains(offset) {
                let hole = capture
                    .holes
                    .iter()
                    .find(|hole| hole.range.contains(offset))?;
                range = range.intersect(hole.range)?;
            }
        }
        Some(range)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeKind {
    // The file's top-level scope. Every file has exactly one, always at
    // `ScopeId(0)`. Unresolved names fall through to this scope, where
    // cross-file resolution (package namespace, session, etc.) takes over.
    File,
    Function,
    Nse(EvalEnv, EvalTiming),
    /// A nested NSE scope whose existing bindings Oak cannot identify.
    /// Its writes may also reach the caller.
    UnidentifiedNested(EvalTiming),
}

/// Where definitions in an NSE scope land.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EvalEnv {
    /// Definitions go to the current (parent) environment.
    /// e.g. `rlang::on_load()`
    Current,
    /// Definitions go to a nested environment.
    /// e.g. `local()`, `test_that()`, `with()`
    Nested,
}

/// Whether an NSE scope evaluates eagerly (at the call site) or lazily
/// (at an unknown later time).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EvalTiming {
    /// Expression that runs at the call site. Free variables resolve against
    /// the bindings visible at that point. E.g. `local()`, `evalq()`, `test_that()`.
    Eager,
    /// Expression that runs at an unknown later time, so free variables resolve
    /// against the accumulated union of enclosing definitions. E.g.
    /// `shiny::reactive()`, `rlang::on_load()`.
    Lazy,
}

impl ScopeKind {
    pub fn is_nse(self) -> bool {
        matches!(self, Self::Nse(..) | Self::UnidentifiedNested(_))
    }

    pub fn unidentified_environment(self) -> bool {
        matches!(self, Self::UnidentifiedNested(_))
    }

    /// Whether free variables in this scope resolve against the union of all
    /// enclosing definitions (lazy) or against a point-in-time snapshot at the
    /// call site (eager). `Function` bodies run at an unknown later time, so
    /// they're always lazy.
    pub fn is_lazy(self) -> bool {
        match self {
            ScopeKind::File => false,
            ScopeKind::Function => true,
            ScopeKind::Nse(_, timing) | ScopeKind::UnidentifiedNested(timing) => {
                timing == EvalTiming::Lazy
            },
        }
    }

    /// Whether this scope is its own evaluation environment, holding its own
    /// bindings. `Current` NSE scopes (`evalq()`, `rlang::on_load()`) share
    /// their bindings with a parent scope. All other scopes are owners.
    ///
    /// Orthogonal to [`is_lazy`](Self::is_lazy), which is about timing:
    /// `shiny::reactive()` owns its bindings and is lazy, `base::local()` owns
    /// its bindings and is eager.
    pub fn owns_bindings(self) -> bool {
        !matches!(self, ScopeKind::Nse(EvalEnv::Current, _))
    }
}

impl Scope {
    pub fn captured_regions(&self) -> &CapturedRegions {
        &self.captures
    }

    pub fn parent(&self) -> Option<ScopeId> {
        self.parent
    }

    pub fn kind(&self) -> ScopeKind {
        self.kind
    }

    pub fn range(&self) -> TextRange {
        self.range
    }
}

impl Ranged for Scope {
    fn range(&self) -> TextRange {
        self.range()
    }
}
