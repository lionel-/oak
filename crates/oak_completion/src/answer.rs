//! Ranks and deduplicates candidates, then assigns LSP `sort_text` values.

use std::cmp::Reverse;
use std::collections::HashMap;

use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionItemKind;

use crate::context::CursorFacts;
use crate::documentation::PackageDocumentation;

/// Candidates collected for one request, with the reasons the editor should
/// request completions again instead of filtering the answer built from them.
///
/// A host with an R session merges its own candidates here before building
/// the answer with [CompletionAnswer::new()]. It can replace a source's
/// candidates, as when a session reply for the call's formals replaces
/// [Source::Formals], because each candidate keeps its source until then.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Candidates {
    /// In insertion order. Equally relevant collisions keep the first
    /// candidate. Ranking ties preserve the order in which deduplication
    /// keys first appeared.
    pub candidates: Vec<Candidate>,
    pub retry: RetryReasons,
}

impl Candidates {
    /// Add a candidate without a package-help lookup target.
    pub fn push(&mut self, source: Source, relevance: Relevance, item: CompletionItem) {
        self.push_with_documentation(source, relevance, item, None);
    }

    /// Add a candidate with an optional package-help lookup target.
    /// The target can document the name itself or the callee of a formal.
    pub fn push_with_documentation(
        &mut self,
        source: Source,
        relevance: Relevance,
        item: CompletionItem,
        documentation: Option<PackageDocumentation>,
    ) {
        self.candidates.push(Candidate {
            source,
            relevance,
            item,
            documentation,
        });
    }
}

/// An item from one source, before deduplication and ranking.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub source: Source,
    pub relevance: Relevance,
    /// The item without `sort_text`, which the answer writes from the rank.
    pub item: CompletionItem,
    /// The target for package-help lookup during completion resolve, with
    /// the route that finds it again. Kept separate from `item` so hosts
    /// choose how to encode a reference in its `data`.
    pub documentation: Option<PackageDocumentation>,
}

/// Where a candidate comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    ArgumentValues,
    /// The formals of the call at the cursor, from its static description.
    Formals,
    /// Keywords and keyword snippets.
    Keywords,
    /// Names visible at the cursor.
    Names,
    /// Top-level names of workspace files outside the file's reach.
    Workspace,
    /// Names after `pkg::` or `pkg:::`.
    Namespace,
    /// Directory entries for a path typed in a string.
    FilePaths,
    /// Tags in a roxygen comment.
    RoxygenTags,
    /// A source of a host with an R session, named by the host.
    Host(&'static str),
}

/// How relevant a candidate is, greater first. The derived `Ord` compares
/// fields in declaration order, so the field order is the priority order.
///
/// Relevance decides which colliding candidate survives. The label, kind
/// class and object insert text determine collisions, independently of
/// relevance ([CompletionAnswer::new()]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Relevance {
    pub fit: Fit,
    pub exact: Exactness,
    pub reach: Reach,
    pub shape: NameShape,
    pub origin: Origin,
}

/// Whether the candidate is specific to the context.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fit {
    /// Names, keywords and the workspace tier, which apply anywhere a name
    /// can go.
    General,
    /// The formals at `f(|)`, namespace exports, file paths and roxygen tags.
    Specific,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Exactness {
    Partial,
    /// The name is the typed name, or the name already in the document that
    /// the item completes, as `across` in `dplyr::|across`.
    Exact,
}

impl Exactness {
    pub fn of(name: &str, cursor: &CursorFacts) -> Exactness {
        let typed = cursor.typed_name();
        if (!typed.is_empty() && name == typed) || cursor.name.completes_existing_name(name) {
            Exactness::Exact
        } else {
            Exactness::Partial
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    /// A workspace name outside the file's reach.
    Workspace,
    /// Visible at the cursor, or not a name at all.
    Visible,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum NameShape {
    /// Starting with something other than a letter or digit, such as `.`,
    /// `_` or `%`, as do hidden names and operators.
    Symbolic,
    Word,
}

impl NameShape {
    pub fn of(name: &str) -> NameShape {
        match name.chars().next() {
            Some(first) if first.is_alphanumeric() => NameShape::Word,
            _ => NameShape::Symbolic,
        }
    }
}

/// Where a name is defined.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    Workspace,
    Package,
    Keyword,
    /// This file or a file loaded with it, such as one it sources.
    File,
}

/// Why the editor should request completions again as the user types instead
/// of filtering the list it has. Hosts map [RetryReasons::any()] to the LSP
/// answer's `isIncomplete`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetryReasons {
    /// The context allows the workspace tier, which is gated on the typed
    /// text. Set even when the tier contributed nothing, as with empty typed
    /// text, so that the editor asks again as the user types.
    pub narrowed_by_typed_text: bool,
    /// At least one package consulted for this answer has outstanding source
    /// or fact work ([oak_db::Package::is_pending()]). That work can still
    /// add names, change item kinds or supply a callee's formals.
    pub packages_unsettled: bool,
    /// The default environment or any workspace environment has a library
    /// resolution run queued or running ([oak_db::libraries_pending()]).
    /// Imports and re-exports can read packages from another environment's
    /// libraries.
    ///
    /// Set for every recognized context, even when no source reads a library.
    pub libraries_pending: bool,
}

impl RetryReasons {
    pub fn any(&self) -> bool {
        self.narrowed_by_typed_text || self.packages_unsettled || self.libraries_pending
    }
}

/// Ranked and deduplicated completion items with rank-based `sort_text` and
/// optional [documentation targets][Candidate::documentation].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CompletionAnswer {
    items: Vec<DocumentedItem>,
    pub retry: RetryReasons,
}

/// A ranked item with the target for package-help lookup during resolve and
/// its route.
#[derive(Clone, Debug, PartialEq)]
pub struct DocumentedItem {
    pub item: CompletionItem,
    pub documentation: Option<PackageDocumentation>,
}

impl CompletionAnswer {
    /// Keeps the most relevant candidate per label, kind class and, for
    /// objects, insert text. Ties keep the first candidate. Assigns each
    /// survivor a zero-padded rank as `sort_text` for client-side sorting.
    pub fn new(candidates: Candidates) -> CompletionAnswer {
        let Candidates { candidates, retry } = candidates;

        let mut kept = deduplicate(candidates);

        // Stable sorting preserves signature order among equally relevant formals.
        kept.sort_by_key(|candidate| Reverse(candidate.relevance));

        let width = kept.len().to_string().len();
        let items = kept
            .into_iter()
            .enumerate()
            .map(|(rank, candidate)| {
                let mut item = candidate.item;
                item.sort_text = Some(format!("{rank:0width$}"));
                DocumentedItem {
                    item,
                    documentation: candidate.documentation,
                }
            })
            .collect();

        CompletionAnswer { items, retry }
    }

    pub fn documented_items(&self) -> &[DocumentedItem] {
        &self.items
    }

    /// Consume the answer, returning its ranked items and the reasons the
    /// editor should request completions again.
    pub fn into_parts(self) -> (Vec<DocumentedItem>, RetryReasons) {
        (self.items, self.retry)
    }
}

/// One candidate per [DedupKey], the most relevant one, or the first of
/// equally relevant ones. Survivors stay in the order their keys first
/// appeared.
fn deduplicate(candidates: Vec<Candidate>) -> Vec<Candidate> {
    let mut kept: Vec<Candidate> = Vec::with_capacity(candidates.len());
    let mut positions: HashMap<DedupKey, usize> = HashMap::new();

    for candidate in candidates {
        let key = DedupKey::new(&candidate.item);
        match positions.get(&key) {
            Some(&position) => {
                if candidate.relevance > kept[position].relevance {
                    kept[position] = candidate;
                }
            },
            None => {
                positions.insert(key, kept.len());
                kept.push(candidate);
            },
        }
    }

    kept
}

/// Two items with the same key are the same completion. Kinds are compared
/// by class, so that one R object reached as a local variable, a package
/// export and a workspace name is one item. For objects, the insert text is
/// part of the key, so that a quoted subset column and an unquoted object of
/// the same name are both kept.
#[derive(Debug, PartialEq, Eq, Hash)]
struct DedupKey {
    label: String,
    kind_class: KindClass,
    insert_text: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Hash)]
enum KindClass {
    /// `VARIABLE`, `STRUCT` and `VALUE`, the kinds an R object comes as.
    Object,
    /// The kind's name, since `CompletionItemKind` doesn't implement `Hash`.
    Other(String),
}

impl DedupKey {
    fn new(item: &CompletionItem) -> Self {
        let kind_class = match item.kind {
            Some(CompletionItemKind::VARIABLE) |
            Some(CompletionItemKind::STRUCT) |
            Some(CompletionItemKind::VALUE) => KindClass::Object,
            kind => KindClass::Other(format!("{kind:?}")),
        };

        let insert_text = match kind_class {
            KindClass::Object => Some(item.insert_text.as_ref().unwrap_or(&item.label).clone()),
            KindClass::Other(_) => None,
        };

        Self {
            label: item.label.clone(),
            kind_class,
            insert_text,
        }
    }
}
