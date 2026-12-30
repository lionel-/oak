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

use std::cell::OnceCell;
use std::mem::discriminant;
use std::mem::Discriminant;

use aether_syntax::RBinaryExpression;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::syntax_ext::assignment_target_root;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_index::semantic_index::DefinitionKind;
use oak_index::semantic_index::Occurrence;
use oak_index::semantic_index::OccurrenceUses;
use oak_index::semantic_index::SemanticIndex;
use oak_index::semantic_index::UseKind;
use oak_index::use_def_map::Bindings;
use oak_index::ScopeId;
use oak_index::ScopedUseId;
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
    /// Whether other writes would supply it too.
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
    /// `Ok(None)` means Oak found no definite capture. This includes
    /// proposals with parse errors.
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

        // Parsing and searching the proposed index can run without a Salsa
        // query to notice cancellation.
        db.unwind_if_revision_cancelled();
        let parse = parse_text(&text);
        if parse.has_errors() {
            return Ok(None);
        }
        let parsed = OakParse::new(parse);
        let proposed = build_proposed_index(self, db, &parsed);
        if let Some(denial) = proposed.resource_denial() {
            let call = map.original_range(denial.call);
            return Err(CaptureCheckError::Denied { call });
        }
        if let Some(call) = proposed.deferred_self_reload() {
            let call = map.original_range(call);
            return Err(CaptureCheckError::SkippedReload { call });
        }
        db.unwind_if_revision_cancelled();

        let original = self.semantic_index(db);
        let check = CaptureCheck {
            db,
            file: self,
            original,
            proposed: &proposed,
            root: parsed.syntax(),
            map,
            sites: OriginalSites::new(original, [old, new]),
            rewritten: rewritten_ranges(&proposed, new),
            owns_top_level: OnceCell::new(),
        };
        let mut reads = proposed.occurrences_of(new);
        reads.sort_by_key(|read| read.range().start());
        Ok(reads.into_iter().find_map(|read| check.capture(read)))
    }
}

struct CaptureCheck<'a, 'db> {
    db: &'db dyn Db,
    file: File,
    original: &'db SemanticIndex,
    proposed: &'db SemanticIndex,
    root: RSyntaxNode,
    map: EditMap,
    sites: OriginalSites<'a>,
    rewritten: FxHashSet<TextRange>,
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
        let read_name = self.original_name(self.sites.reads.get(&range)?, read.scope(), None)?;

        let site = ScopedUseId {
            scope: read.scope(),
            use_id,
        };
        let mut writes = self.capturing_writes(site, read_name)?;
        if self.is_replacement_root(read.range()) {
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
            has_other_writes: writes.len() > 1,
        })
    }

    /// The original ranges of the writes that reach `site`, if they cover every
    /// path and none was a write of `read_name`.
    fn capturing_writes(&self, site: ScopedUseId, read_name: &str) -> Option<Vec<TextRange>> {
        let mut writes = Vec::new();
        for environment in lexical_scopes(self.proposed, site, UseKind::Value) {
            let bindings = environment.bindings?;
            self.add_writes(&mut writes, environment.scope, bindings, read_name)?;
            if !bindings.may_be_unbound() {
                return Some(writes);
            }
            if environment.unidentified {
                return None;
            }
        }

        let bindings = top_level_bindings(self.proposed, site)?;
        if bindings.may_be_unbound() {
            return None;
        }
        self.add_writes(&mut writes, ScopeId::from(0), bindings, read_name)?;
        self.owns_top_level().then_some(writes)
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
            if !is_ordinary_write(write.kind()) {
                return None;
            }
            let range = self.map.original_range(write.range())?;
            let sites = self.sites.writes.get(&range)?;
            let kind = Some(discriminant(write.kind()));
            if self.original_name(sites, owner, kind)? == read_name {
                return None;
            }
            writes.push(range);
        }
        Some(())
    }

    /// The original name, if exactly one site matches the kind and scope.
    /// Scope IDs belong to one index, so match scopes by kind and by their
    /// ranges in the original text.
    fn original_name(
        &self,
        sites: &[OriginalSite<'a>],
        scope: ScopeId,
        kind: WriteKind,
    ) -> Option<&'a str> {
        let scope = self.proposed.scope(scope);
        let extent = self.map.original_range(scope.range())?;
        let mut counterparts = sites.iter().filter(|site| {
            let original = self.original.scope(site.scope);
            site.kind == kind && original.kind() == scope.kind() && original.range() == extent
        });
        let site = counterparts.next()?;
        counterparts.next().is_none().then_some(site.name)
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
    /// modifies, such as `x` in `names(x) <- v`.
    ///
    /// For `names(x) <<- v`, R looks up `x` starting in the enclosing frame.
    /// The index records a read starting in the current frame and no
    /// replacement definition, so the check needs the syntax to exclude it.
    fn is_replacement_root(&self, range: TextRange) -> bool {
        if self.rewritten.contains(&range) {
            return true;
        }
        let Some(token) = self.root.token_at_offset(range.start()).right_biased() else {
            return false;
        };
        token
            .ancestors()
            .filter_map(RBinaryExpression::cast)
            .filter(is_super_assignment)
            .filter_map(|assignment| assignment_target_root(&assignment.assignment_target()?))
            .any(|root| root.syntax().text_trimmed_range() == range)
    }
}

fn is_super_assignment(assignment: &RBinaryExpression) -> bool {
    assignment.operator().is_ok_and(|operator| {
        matches!(
            operator.kind(),
            RSyntaxKind::SUPER_ASSIGN | RSyntaxKind::SUPER_ASSIGN_RIGHT
        )
    })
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

/// Ranges of nonordinary writes to `name`. A read at one of these ranges
/// can be part of the write, as in `names(x) <- v` or `x %<>% f()`.
fn rewritten_ranges(index: &SemanticIndex, name: &str) -> FxHashSet<TextRange> {
    let mut ranges = FxHashSet::default();
    for scope in index.scope_ids() {
        let Some(symbol) = index.symbols(scope).id(name) else {
            continue;
        };
        ranges.extend(
            index
                .definitions(scope)
                .iter()
                .filter(|(_, write)| write.symbol() == symbol && !is_ordinary_write(write.kind()))
                .map(|(_, write)| write.range()),
        );
    }
    ranges
}

/// `None` for a read.
type WriteKind = Option<Discriminant<DefinitionKind>>;

struct OriginalSite<'a> {
    name: &'a str,
    scope: ScopeId,
    kind: WriteKind,
}

/// The value reads and the writes of the two names in the current text, by the
/// range of the name.
struct OriginalSites<'a> {
    reads: FxHashMap<TextRange, Vec<OriginalSite<'a>>>,
    writes: FxHashMap<TextRange, Vec<OriginalSite<'a>>>,
}

impl<'a> OriginalSites<'a> {
    fn new(index: &SemanticIndex, names: [&'a str; 2]) -> Self {
        let mut reads: FxHashMap<_, Vec<_>> = FxHashMap::default();
        let mut writes: FxHashMap<_, Vec<_>> = FxHashMap::default();
        for name in names {
            for read in index.occurrences_of(name) {
                let OccurrenceUses::Expression {
                    kind: UseKind::Value,
                    ..
                } = read.uses()
                else {
                    continue;
                };
                reads.entry(read.range()).or_default().push(OriginalSite {
                    name,
                    scope: read.scope(),
                    kind: None,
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
                        kind: Some(discriminant(write.kind())),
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
