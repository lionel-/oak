//! Ranks and deduplicates candidates, then assigns LSP `sort_text` values.

use std::cmp::Reverse;
use std::collections::HashMap;

use biome_rowan::TextSize;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionItemKind;

use crate::context::CursorFacts;
use crate::documentation::PackageDocumentation;
use crate::enclosing_call::EnclosingCall;
use crate::item::ItemBuilder;

/// Candidates collected for one request, with the reasons the editor should
/// request completions again instead of filtering the answer built from them.
///
/// A host with an R session merges its own candidates here before building
/// the answer with [CompletionAnswer::new()]: its own items with
/// [`Self::push_host()`], and a callee's formals with
/// [`Self::supply_formals()`]. Each candidate keeps its source until then.
/// Only Oak's sources add candidates of other sources, so a
/// [`Source::Host`] candidate is always the host's own.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Candidates {
    /// In insertion order. Equally relevant collisions keep the first
    /// candidate. Ranking ties preserve the order in which deduplication
    /// keys first appeared.
    pub(crate) candidates: Vec<Candidate>,
    pub retry: RetryReasons,
    pub(crate) call: Option<EnclosingCall>,
    pub(crate) argument_values: bool,
    /// The request offset the candidates were collected at.
    pub(crate) offset: TextSize,
}

impl Candidates {
    /// The candidates in insertion order.
    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    /// The call enclosing the cursor and the static analysis of its callee.
    /// `None` unless the cursor is in a general context, as in `f(|)` or
    /// `f(x = |)`, or an extraction, as in `f(df$|)`, inside a call. So it is
    /// `None` outside a call, inside a string, after `pkg::`, in a roxygen
    /// comment, and where completions suggest argument values instead, as in
    /// `library(|)`.
    pub fn call(&self) -> Option<&EnclosingCall> {
        self.call.as_ref()
    }

    /// Whether a recognized argument domain answered the request, as the
    /// installed packages do at `library(|)` or `library("|")`. Set even when
    /// the domain has no values. The domain's values are then the only
    /// candidates, and [`Self::call()`] is `None`.
    pub fn argument_values(&self) -> bool {
        self.argument_values
    }

    /// Add parameter names from another source, such as an R session, in
    /// signature order. These [`Source::Formals`] candidates use
    /// [`ItemBuilder::parameter()`] and the same ranking as static formals.
    ///
    /// `items` must be the builder for the completion request these
    /// candidates were collected for. Its cursor decides the items' ranking
    /// and edits, so a builder from another request produces edits at that
    /// request's position, possibly on a line the document doesn't have.
    ///
    /// Adds nothing if there is no enclosing call or the call doesn't accept
    /// supplied formals ([`EnclosingCall::accepts_supplied_formals()`]):
    /// static formals are known, user code owns the callee, or the cursor
    /// doesn't accept argument names.
    ///
    /// When the call's owner is [`oak_ide::BindingOwner::Packages`], Oak
    /// documents the names as parameters of those packages' function. The
    /// host must establish that the function supplying `formals` belongs to
    /// one of the listed namespaces, or supply nothing. A console function of
    /// the same name would otherwise have its names documented as the
    /// package function's.
    ///
    /// The items' data ([`crate::CompletionData::Parameter`]) holds the
    /// callee's source text and parsed help topic. For `base::toupper`, the
    /// topic is `toupper` with written package `base`. For `obj$f`, there is
    /// no topic. Package-owned callees use their help page
    /// ([`ItemDocumentation::Documented`]). If the source text cannot be read
    /// to build a route back to that page, the items are
    /// [`ItemDocumentation::Undocumented`]. Callees with unknown owners
    /// produce [`ItemDocumentation::Unknown`] items.
    ///
    /// A formal whose item can't be built is logged and skipped, as for
    /// static formals.
    pub fn supply_formals(&mut self, items: &ItemBuilder, formals: &[String]) {
        let Some(call) = &self.call else {
            return;
        };
        let candidates = call.supplied_formal_candidates(items, formals);
        self.candidates.extend(candidates);
    }

    /// Add a host's own candidate from its source `name`, as
    /// [`Source::Host`]. The host builds and documents the item, so its
    /// documentation is [`ItemDocumentation::Unknown`] to Oak.
    ///
    /// `data` is the host's payload for resolving the item, or `None` when
    /// it has nothing to resolve. It replaces any `data` the item already
    /// carries, because Oak owns the `data` of every item it lists:
    /// `oak_help_host::HelpHost::completion_list()` wraps the payload in its
    /// own envelope, and `oak_help_host::HostFallback::resolve_host()`
    /// receives it back unchanged.
    pub fn push_host(
        &mut self,
        name: &'static str,
        relevance: Relevance,
        mut item: CompletionItem,
        data: Option<serde_json::Value>,
    ) {
        item.data = data;
        self.push(Source::Host(name), relevance, item);
    }

    /// Add a candidate whose documentation static analysis doesn't know
    /// ([`ItemDocumentation::Unknown`]).
    pub(crate) fn push(&mut self, source: Source, relevance: Relevance, item: CompletionItem) {
        self.push_with_documentation(source, relevance, item, ItemDocumentation::Unknown);
    }

    /// Add a candidate with its documentation source for completion resolve.
    /// A package-help target can document the completed name or, for a
    /// parameter item, the callee.
    pub(crate) fn push_with_documentation(
        &mut self,
        source: Source,
        relevance: Relevance,
        item: CompletionItem,
        documentation: ItemDocumentation,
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
    /// The documentation source for completion resolve. Kept separate from
    /// `item`, whose `data` the host's completion list replaces.
    pub documentation: ItemDocumentation,
}

/// A candidate's documentation source for completion resolve, as far as
/// static analysis can tell.
#[derive(Clone, Debug, PartialEq)]
pub enum ItemDocumentation {
    /// Package help documents the item: the target for package-help lookup,
    /// with the route that finds it again.
    Documented(PackageDocumentation),
    /// No documentation source is safe to consult, so only what the item
    /// already holds should be shown. Another page may exist, but Oak can't
    /// establish that it describes this item.
    ///
    /// - For a qualified or bare name, a package's conditional definition
    ///   competes with an import it re-exports under the same name.
    /// - A binding owned by user code ([`oak_ide::BindingOwner::UserCode`])
    ///   binds the item's name or its callee, as with the formals of a
    ///   script's `mean <- function(x) x`. A function of the same name
    ///   elsewhere, such as `base::mean()`, is unrelated.
    /// - The item is a workspace-tier definition outside the file's reach,
    ///   whose "Defined in" text names the definition that produced it.
    /// - A package documents the callee, but its source text cannot be read
    ///   to build a [`DocumentationRoute::Callee`](crate::DocumentationRoute::Callee)
    ///   back to the page, and another function's page would be wrong.
    /// - The item is a static formal of a callee whose owner is
    ///   [`oak_ide::BindingOwner::Unknown`], as when its possible suppliers
    ///   agree on the formals but not on a package. A session function of
    ///   the same name may be a different function, whose page would
    ///   describe other parameters.
    Undocumented,
    /// Static analysis doesn't know what documents the item.
    ///
    /// `oak_help_host::HelpHost::completion_resolve()` hands such an Oak item
    /// to the host's fallback only if its data has a resolve request
    /// ([`crate::CompletionData::resolve_request()`]): a function, parameter,
    /// namespace object or package. Unknown items of other kinds, such as
    /// keywords or files, aren't resolved.
    Unknown,
}

impl ItemDocumentation {
    /// The package-help target, for [`Self::Documented`].
    pub fn package(&self) -> Option<&PackageDocumentation> {
        match self {
            Self::Documented(documentation) => Some(documentation),
            Self::Undocumented | Self::Unknown => None,
        }
    }
}

/// Where a candidate comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    ArgumentValues,
    /// The formals of the call at the cursor, from its static description
    /// or, when it has none, supplied by the host through
    /// [`Candidates::supply_formals()`].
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
    /// A source of a host with an R session, named by the host. Only
    /// [`Candidates::push_host()`] adds these.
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
/// [how each may be documented][Candidate::documentation].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CompletionAnswer {
    items: Vec<DocumentedItem>,
    pub retry: RetryReasons,
    offset: TextSize,
}

/// A ranked item with how it may be documented during resolve.
#[derive(Clone, Debug, PartialEq)]
pub struct DocumentedItem {
    pub item: CompletionItem,
    pub documentation: ItemDocumentation,
    /// Where the item comes from. [`Source::Host`] items are a host's own,
    /// built and documented by the host. Their `data` is the payload the host
    /// passed to [`Candidates::push_host()`].
    pub source: Source,
}

impl CompletionAnswer {
    /// Keeps the most relevant candidate per label, kind class and, for
    /// objects, insert text. Ties keep the first candidate. Assigns each
    /// survivor a zero-padded rank as `sort_text` for client-side sorting.
    pub fn new(candidates: Candidates) -> CompletionAnswer {
        let Candidates {
            candidates,
            retry,
            offset,
            ..
        } = candidates;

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
                    source: candidate.source,
                }
            })
            .collect();

        CompletionAnswer {
            items,
            retry,
            offset,
        }
    }

    pub fn documented_items(&self) -> &[DocumentedItem] {
        &self.items
    }

    /// The offset of the completion request in its file.
    pub fn offset(&self) -> TextSize {
        self.offset
    }

    /// Consume the answer, returning its ranked items and the reasons the
    /// editor should request completions again.
    ///
    /// Oak's items still carry their raw [`crate::CompletionData`], which
    /// isn't meant for clients. Hosts build their completion lists with
    /// `oak_help_host::HelpHost::completion_list()`, which replaces every
    /// item's `data`.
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
