//! Whether edits that rename a variable change which binding a read finds.
//!
//! Oak indexes the proposed text once per check. For each value read of the
//! new name, it compares the read's original name with the original name of
//! each write that reaches it. Oak reports a capture only if every path
//! finds a write and every such write had the other name.
//!
//! A rename can still change a read on some paths. In
//! `function(width, p) { if (p) size <- 8; width }`, renaming `width` to
//! `size` changes the read only when `p` is true.

#[cfg(test)]
use std::cell::Cell;
use std::cell::OnceCell;
use std::mem::discriminant;
use std::mem::Discriminant;

use aether_syntax::AnyRExpression;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::identifier::is_dot_dot_n;
use oak_index::replacement::is_modified;
use oak_index::semantic_index::Definition;
use oak_index::semantic_index::DefinitionKind;
use oak_index::semantic_index::Occurrence;
use oak_index::semantic_index::OccurrenceUses;
use oak_index::semantic_index::ScopeKind;
use oak_index::semantic_index::SemanticIndex;
use oak_index::semantic_index::UseKind;
use oak_index::use_def_map::Bindings;
use oak_index::ScopeId;
use oak_index::ScopedUseId;
use oak_index::UseId;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use crate::file::build_proposed_index;
use crate::file_imports::CollationView;
use crate::parse::parse_text;
use crate::parse::OakParse;
use crate::use_lookup::lexical_scopes;
use crate::use_lookup::top_level_bindings;
use crate::Db;
use crate::File;

/// Replaces `range` of a file's current text with `text`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProposedEdit<'a> {
    pub range: TextRange,
    /// The new name as written, with any spaces that keep it apart from its
    /// neighbors.
    pub text: &'a str,
}

/// A read that would find a write of the other name on every path. The ranges
/// are in the current text of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValueCapture<'a> {
    pub read: TextRange,
    /// The name at `read` before the edits, either the old or the new one.
    pub read_name: &'a str,
    /// The first write, in source order, that would supply the read.
    pub write: TextRange,
    /// Whether Oak counts any write besides `write` for this read.
    /// If lookup reaches the function that declares a parameter default,
    /// Oak counts every definition of the new name in that scope, even
    /// one after `return()`.
    pub has_other_writes: bool,
}

/// Why Oak couldn't finish checking the proposed text. The incomplete
/// index may omit definitions that would reveal a capture.
///
/// `call` is in the current text of the file, or `None` if the call has no
/// counterpart there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureCheckError {
    /// See [`SemanticIndex::resource_denial()`].
    Denied { call: Option<TextRange> },
    /// See [`SemanticIndex::deferred_self_reload()`].
    SkippedReload { call: Option<TextRange> },
}

impl File {
    /// The first value read in source order that Oak can show `edits` would
    /// capture. Supply the edits that rename `old` to `new` in this file,
    /// in source order and without overlaps.
    ///
    /// Every path must reach a parameter, a plain assignment or a loop
    /// variable whose original name differs from the read's. Oak uses
    /// file-level writes only when the file is alone in its loader
    /// environments and has no sourcing context.
    ///
    /// If lookup in a parameter default reaches the function that declares
    /// it, every definition of `new` in that function's scope must meet the
    /// same test. Even a write after `return()` counts.
    ///
    /// `Ok(None)` means Oak found no definite capture. This includes
    /// proposals with parse errors.
    ///
    /// Can panic if `edits` overlap or aren't in source order.
    ///
    /// Call this only within a request, outside tracked queries. The proposed
    /// text isn't a database input. Cancellation unwinds as in a query.
    pub fn value_capture_after_edits<'a>(
        self,
        db: &dyn Db,
        old: &'a str,
        new: &'a str,
        edits: &[ProposedEdit],
    ) -> Result<Option<ValueCapture<'a>>, CaptureCheckError> {
        // A capture needs a site that already has the new name. The tables
        // also hold names that are only read or only written.
        let index = self.semantic_index(db);
        let has_new_name = index
            .scope_ids()
            .any(|scope| index.symbols(scope).id(new).is_some());
        if old == new || !has_new_name {
            return Ok(None);
        }
        self.unfiltered_value_capture(db, old, new, edits)
    }

    pub(crate) fn unfiltered_value_capture<'a>(
        self,
        db: &dyn Db,
        old: &'a str,
        new: &'a str,
        edits: &[ProposedEdit],
    ) -> Result<Option<ValueCapture<'a>>, CaptureCheckError> {
        let (text, map) = EditMap::apply(self.source_text(db), edits);

        let parse = parse_text(&text);
        cancellation_checkpoint(db);
        if parse.has_errors() {
            return Ok(None);
        }
        let parsed = OakParse::new(parse);
        let proposed = build_proposed_index(self, db, &parsed);
        cancellation_checkpoint(db);
        if let Some(denial) = proposed.resource_denial() {
            let call = map.original_range(denial.call);
            return Err(CaptureCheckError::Denied { call });
        }
        if let Some(call) = proposed.deferred_self_reload() {
            let call = map.original_range(call);
            return Err(CaptureCheckError::SkippedReload { call });
        }

        let original = self.semantic_index(db);
        let check = CaptureCheck {
            db,
            file: self,
            original,
            proposed: &proposed,
            root: parsed.syntax(),
            new_name: new,
            map,
            sites: OriginalSites::new(original, [old, new]),
            operator_targets: operator_targets(&proposed, new),
            owns_top_level: OnceCell::new(),
        };
        let mut reads = proposed.occurrences_of(new);
        reads.sort_by_key(|read| read.range().start());
        let capture = reads.into_iter().find_map(|read| check.capture(read));
        cancellation_checkpoint(db);
        Ok(capture)
    }
}

/// Salsa checks for cancellation on each query invocation. Check explicitly
/// after parsing, indexing and searching because each can be the last step
/// before returning.
fn cancellation_checkpoint(db: &dyn Db) {
    #[cfg(test)]
    cancel_at_checkpoint(db);
    db.unwind_if_revision_cancelled();
}

#[cfg(test)]
thread_local! {
    /// How many checkpoints to pass before the one that cancels the request.
    pub(crate) static CANCEL_AT_CHECKPOINT: Cell<Option<usize>> = const { Cell::new(None) };
}

#[cfg(test)]
fn cancel_at_checkpoint(db: &dyn Db) {
    let remaining = CANCEL_AT_CHECKPOINT.get();
    if remaining == Some(0) {
        db.cancellation_token().cancel();
    }
    CANCEL_AT_CHECKPOINT.set(remaining.and_then(|remaining| remaining.checked_sub(1)));
}

struct CaptureCheck<'a, 'db> {
    db: &'db dyn Db,
    file: File,
    original: &'db SemanticIndex,
    proposed: &'db SemanticIndex,
    root: RSyntaxNode,
    new_name: &'a str,
    map: EditMap,
    sites: OriginalSites<'a>,
    operator_targets: FxHashSet<TextRange>,
    owns_top_level: OnceCell<bool>,
}

impl<'a> CaptureCheck<'a, '_> {
    /// `None` if the read keeps its binding or if Oak can't tell.
    fn capture(&self, read: Occurrence) -> Option<ValueCapture<'a>> {
        let OccurrenceUses::Expression {
            id: use_id,
            kind: UseKind::Value,
        } = read.uses()
        else {
            return None;
        };
        let range = self.map.original_range(read.range())?;
        let sites = self.sites.reads.get(&range)?;
        let original = self.original_site(sites, read.scope(), |_| true)?;
        let read_name = original.name;
        // R reads `..1` from `...`, never from a variable of that name.
        if is_dot_dot_n(read_name) || is_dot_dot_n(self.new_name) {
            return None;
        }

        let site = ScopedUseId {
            scope: read.scope(),
            use_id,
        };
        let (mut writes, stop) = self.capturing_writes(site, read_name)?;
        let default_writes = self.writes_around_defaults(read, stop, read_name)?;
        if self.is_assignment_target(read.range()) || self.may_find_a_sourced_write(original, stop)
        {
            return None;
        }
        // If a block may run in its caller's frame, the index can record
        // the same write in both scopes.
        writes.sort_by_key(|write| write.start());
        writes.dedup();
        Some(ValueCapture {
            read: range,
            read_name,
            write: *writes.first()?,
            has_other_writes: writes.len() > 1 ||
                default_writes.iter().any(|write| !writes.contains(write)),
        })
    }

    /// The original ranges of the writes that reach `site`, if they cover every
    /// path and none originally wrote `read_name`. The returned scope is
    /// the first one, from `site` outwards, that binds the new name on
    /// every path.
    fn capturing_writes(
        &self,
        site: ScopedUseId,
        read_name: &str,
    ) -> Option<(Vec<TextRange>, ScopeId)> {
        let mut writes = Vec::new();
        for environment in lexical_scopes(self.proposed, site, UseKind::Value) {
            let bindings = environment.bindings?;
            self.add_writes(&mut writes, environment.scope, bindings, read_name)?;
            if !bindings.may_be_unbound() {
                return Some((writes, environment.scope));
            }
            if environment.unidentified {
                return None;
            }
        }

        let bindings = top_level_bindings(self.proposed, site)?;
        if bindings.may_be_unbound() {
            return None;
        }
        let top_level = ScopeId::from(0);
        self.add_writes(&mut writes, top_level, bindings, read_name)?;
        self.owns_top_level().then_some((writes, top_level))
    }

    fn add_writes(
        &self,
        writes: &mut Vec<TextRange>,
        owner: ScopeId,
        bindings: &Bindings,
        read_name: &str,
    ) -> Option<()> {
        for &id in bindings.definitions() {
            let write = &self.proposed.definitions(owner)[id];
            writes.push(self.capturing_write(write, owner, read_name)?);
        }
        Some(())
    }

    /// The original range of `write`, if it is an ordinary write whose
    /// original name differs from `read_name`.
    fn capturing_write(
        &self,
        write: &Definition,
        owner: ScopeId,
        read_name: &str,
    ) -> Option<TextRange> {
        if !is_ordinary_write(write.kind()) {
            return None;
        }
        let range = self.map.original_range(write.range())?;
        let sites = self.sites.writes.get(&range)?;
        let kind = discriminant(write.kind());
        let original = self.original_site(sites, owner, |&original| original == kind)?;
        (original.name != read_name).then_some(range)
    }

    /// Scope IDs belong to one index, so match scopes by kind and range
    /// in the original text. For writes, the definition kind must also
    /// match. Return `None` unless exactly one site matches.
    fn original_site<'s, Role>(
        &self,
        sites: &'s [OriginalSite<'a, Role>],
        scope: ScopeId,
        has_role: impl Fn(&Role) -> bool,
    ) -> Option<&'s OriginalSite<'a, Role>> {
        let scope = self.proposed.scope(scope);
        let extent = self.map.original_range(scope.range())?;
        let mut counterparts = sites.iter().filter(|site| {
            let original = self.original.scope(site.scope);
            has_role(&site.role) && original.kind() == scope.kind() && original.range() == extent
        });
        let site = counterparts.next()?;
        counterparts.next().is_none().then_some(site)
    }

    /// Oak checks one edited file at a time. In
    /// `size <- 1; source("b.R"); width`, suppose `b.R` assigns `width <- 5`.
    /// When checking the rename of `width` to `size`, Oak sees the original
    /// text of `b.R`, so the renamed read appears to find `size <- 1`.
    /// With both files edited, `b.R` overwrites `size` with 5.
    ///
    /// Skip an edited read if a sourced definition reaches the original
    /// read in `stop` or a closer scope. This misses the capture in
    /// `source("b.R"); size <- 1; width`, where the assignment runs last.
    fn may_find_a_sourced_write(&self, read: &OriginalSite<UseId>, stop: ScopeId) -> bool {
        if read.name == self.new_name {
            return false;
        }
        let Some(extent) = self.map.original_range(self.proposed.scope(stop).range()) else {
            return true;
        };
        // A file-level import can't hide a parameter, even when the file
        // and function have the same range, as in
        // `function(size) { source("b.R"); width }` without a final newline.
        let ends_at_top_level = self.proposed.scope(stop).kind() == ScopeKind::File;
        self.original
            .reaching_definitions(read.scope, read.role)
            .filter(|&(owner, _)| {
                let owner = self.original.scope(owner);
                (ends_at_top_level || owner.kind() != ScopeKind::File) &&
                    extent.contains_range(owner.range())
            })
            .any(|(owner, id)| {
                matches!(
                    self.original.definitions(owner)[id].kind(),
                    DefinitionKind::Import { .. }
                )
            })
    }

    /// Whether this file is alone in its loader environments and has no
    /// sourcing context. The deferred view includes files that load later,
    /// even when the read runs before they load.
    fn owns_top_level(&self) -> bool {
        *self.owns_top_level.get_or_init(|| {
            self.file
                .cross_file_layers(self.db, CollationView::Deferred)
                .environments
                .lookup_files()
                .all(|member| member == self.file) &&
                self.file.sourcing_context_files(self.db).is_empty()
        })
    }

    /// Whether the read at `range` is of a variable that an assignment
    /// modifies, as in `names(x) <- v`. Oak records a write to `x` in
    /// `x %<>% f()` but not in `x[1] %<>% f()`, so the check treats `x`
    /// in the second expression as an ordinary read.
    ///
    /// For `names(x) <<- v`, R looks up `x` starting in the enclosing frame,
    /// but the index records a read starting in the current frame.
    fn is_assignment_target(&self, range: TextRange) -> bool {
        self.operator_targets.contains(&range) ||
            self.token_at(range)
                .and_then(|token| AnyRExpression::cast(token.parent()?))
                .is_some_and(|read| is_modified(&read))
    }

    /// For each enclosing default whose function lookup reaches, collect
    /// the original ranges of all definitions of the new name in that
    /// function's scope, even unreachable ones. Return `None` if any
    /// definition fails [`Self::capturing_write()`] and an empty list
    /// if `read` is outside defaults.
    ///
    /// R evaluates a default when it first needs the parameter's value.
    /// Oak indexes defaults in parameter order, before the body. In
    /// `function(width, n = size) { size <- 3; n }`, renaming `width` to
    /// `size` makes the index resolve the default to the parameter. R still
    /// reads 3. If the body assigns to `width` instead, both writes have the
    /// same original name, so it doesn't matter when R forces `n`.
    fn writes_around_defaults(
        &self,
        read: Occurrence,
        stop: ScopeId,
        read_name: &str,
    ) -> Option<Vec<TextRange>> {
        // A read can be inside more than one default, as in
        // `function(a = function(b = x) b) a()`.
        let functions: Vec<TextRange> = self
            .token_at(read.range())
            .into_iter()
            .flat_map(|token| token.ancestors())
            .filter(|node| node.kind() == RSyntaxKind::R_PARAMETER_DEFAULT)
            .filter_map(|default| default.ancestors().find_map(RFunctionDefinition::cast))
            .map(|function| function.syntax().text_trimmed_range())
            .collect();
        let mut writes = Vec::new();
        if functions.is_empty() {
            return Some(writes);
        }

        for scope in self.proposed.ancestor_scope_ids(read.scope()) {
            let owner = self.proposed.scope(scope);
            if owner.kind() == ScopeKind::Function && functions.contains(&owner.range()) {
                let symbol = self.proposed.symbols(scope).id(self.new_name);
                for (_, write) in self.proposed.definitions(scope).iter() {
                    if Some(write.symbol()) == symbol {
                        writes.push(self.capturing_write(write, scope, read_name)?);
                    }
                }
            }
            if scope == stop {
                break;
            }
        }
        Some(writes)
    }

    fn token_at(&self, range: TextRange) -> Option<RSyntaxToken> {
        self.root.token_at_offset(range.start()).right_biased()
    }
}

/// Whether the capture check accepts this kind of write as evidence. The write
/// must create the binding itself, where the code runs. `names(x) <- v` builds
/// on the earlier value, `assign()` takes the name from an argument, `source()`
/// takes the binding from another file and `<<-` may run at another time.
fn is_ordinary_write(kind: &DefinitionKind) -> bool {
    match kind {
        DefinitionKind::Assignment(_) |
        DefinitionKind::Parameter(_) |
        DefinitionKind::ForVariable(_) => true,
        DefinitionKind::SuperAssignment(_) |
        DefinitionKind::Replacement { .. } |
        DefinitionKind::Import { .. } |
        DefinitionKind::Assign { .. } => false,
    }
}

/// Ranges where a binding operator writes `name`, as in `x %<>% f()`.
/// Both binding operators and calls to `assign()` produce
/// [`DefinitionKind::Assign`]. Only the operator's target is excluded.
/// In `assign(nm, v)`, the read of `nm` computes the name to write.
fn operator_targets(index: &SemanticIndex, name: &str) -> FxHashSet<TextRange> {
    let mut ranges = FxHashSet::default();
    for scope in index.scope_ids() {
        let Some(symbol) = index.symbols(scope).id(name) else {
            continue;
        };
        for (_, write) in index.definitions(scope).iter() {
            let DefinitionKind::Assign { node, .. } = write.kind() else {
                continue;
            };
            if write.symbol() == symbol &&
                node.syntax_node_ptr().kind() == RSyntaxKind::R_BINARY_EXPRESSION
            {
                ranges.insert(write.range());
            }
        }
    }
    ranges
}

struct OriginalSite<'a, Role> {
    name: &'a str,
    scope: ScopeId,
    /// The ID of a read or the kind of a write.
    role: Role,
}

type SitesByRange<'a, Role> = FxHashMap<TextRange, Vec<OriginalSite<'a, Role>>>;

/// The value reads and the writes of the two names in the current text, by the
/// range of the name.
struct OriginalSites<'a> {
    reads: SitesByRange<'a, UseId>,
    writes: SitesByRange<'a, Discriminant<DefinitionKind>>,
}

impl<'a> OriginalSites<'a> {
    fn new(index: &SemanticIndex, names: [&'a str; 2]) -> Self {
        let mut reads = SitesByRange::default();
        let mut writes = SitesByRange::default();
        for name in names {
            for read in index.occurrences_of(name) {
                let OccurrenceUses::Expression {
                    id,
                    kind: UseKind::Value,
                } = read.uses()
                else {
                    continue;
                };
                reads.entry(read.range()).or_default().push(OriginalSite {
                    name,
                    scope: read.scope(),
                    role: id,
                });
            }
            for scope in index.scope_ids() {
                let Some(symbol) = index.symbols(scope).id(name) else {
                    continue;
                };
                for (_, write) in index.definitions(scope).iter() {
                    if write.symbol() != symbol {
                        continue;
                    }
                    writes.entry(write.range()).or_default().push(OriginalSite {
                        name,
                        scope,
                        role: discriminant(write.kind()),
                    });
                }
            }
        }
        Self { reads, writes }
    }
}

/// Maps ranges of the proposed text back to the current text.
struct EditMap(Vec<EditedSpan>);

struct EditedSpan {
    original: TextRange,
    /// The whole replacement text.
    proposed: TextRange,
    /// The new name within `proposed`, without the spaces around it.
    name: TextRange,
}

impl EditMap {
    fn apply(source: &str, edits: &[ProposedEdit]) -> (String, Self) {
        let mut text = String::with_capacity(source.len());
        let mut spans = Vec::with_capacity(edits.len());
        let mut copied = TextSize::from(0);
        for edit in edits {
            text.push_str(&source[TextRange::new(copied, edit.range.start())]);
            copied = edit.range.end();

            let start = TextSize::of(text.as_str());
            text.push_str(edit.text);
            let name = edit.text.trim_matches(' ');
            let leading = TextSize::of(edit.text) - TextSize::of(edit.text.trim_start_matches(' '));
            spans.push(EditedSpan {
                original: edit.range,
                proposed: TextRange::at(start, TextSize::of(edit.text)),
                name: TextRange::at(start + leading, TextSize::of(name)),
            });
        }
        text.push_str(&source[usize::from(copied)..]);
        (text, Self(spans))
    }

    /// `None` if either end falls inside a replaced name.
    fn original_range(&self, proposed: TextRange) -> Option<TextRange> {
        Some(TextRange::new(
            self.original_offset(proposed.start())?,
            self.original_offset(proposed.end())?,
        ))
    }

    /// A scope or call can end at the name, before a space added by the
    /// edit. Both the name's end and the replacement's end map to the
    /// original name's end.
    fn original_offset(&self, offset: TextSize) -> Option<TextSize> {
        let after = self
            .0
            .partition_point(|span| span.proposed.start() <= offset);
        let Some(span) = after.checked_sub(1).map(|index| &self.0[index]) else {
            return Some(offset);
        };
        if offset >= span.proposed.end() {
            return Some(span.original.end() + (offset - span.proposed.end()));
        }
        if offset == span.proposed.start() || offset == span.name.start() {
            return Some(span.original.start());
        }
        (offset == span.name.end()).then_some(span.original.end())
    }
}
