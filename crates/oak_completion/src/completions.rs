//! Selects item sources from the recognized context and builds the answer.

use std::path::Path;

use aether_lsp_utils::proto::PositionEncoding;
use biome_rowan::TextSize;
use oak_db::Db;
use oak_db::File;
use oak_db::libraries_pending;
use oak_ide::ArgumentPosition;
use oak_ide::CallSite;
use tower_lsp_server::ls_types::CompletionItemKind;

use crate::answer::Candidates;
use crate::answer::CompletionAnswer;
use crate::answer::DocumentedItem;
use crate::context::CompletionContext;
use crate::context::ContextKind;
use crate::context::GeneralContext;
use crate::context::StringContext;
use crate::context::StringSite;
use crate::enclosing_call::EnclosingCall;
use crate::item::ItemBuilder;
use crate::recognize::recognize;
use crate::sources::argument_values;
use crate::sources::file_paths;
use crate::sources::keywords;
use crate::sources::names;
use crate::sources::namespace;
use crate::sources::roxygen;

/// What the host supplies besides the request position.
#[derive(Clone, Copy, Debug)]
pub struct CompletionOptions<'a> {
    /// The client's position encoding, for the edits items carry.
    pub position_encoding: PositionEncoding,
    /// The directory relative file paths resolve against in a file without an
    /// anchor directory, such as an untitled document.
    pub fallback_dir: Option<&'a Path>,
}

/// The completions at `offset` in `file`. `trigger` is the character that
/// triggered the request, if any.
pub fn completions(
    db: &dyn Db,
    file: File,
    offset: TextSize,
    trigger: Option<char>,
    options: &CompletionOptions,
) -> CompletionAnswer {
    let Some(context) = recognize(db, file, offset, trigger) else {
        return CompletionAnswer::default();
    };
    let candidates = collect_candidates(db, file, &context, options, ExtractionCall::Skip);
    CompletionAnswer::new(candidates)
}

/// The candidates of every source `context` selects, before deduplication
/// and ranking. A host with an R session merges its own candidates into the
/// result before building the answer with [CompletionAnswer::new()].
///
/// [ContextKind::Extract] and [StringSite::Subset] get no candidates because
/// listing an object's names requires a session.
///
/// While any environment has library resolution queued or running, every
/// recognized context's answer is incomplete, even when no source reads a
/// library. Sources don't decide this individually: whether a run can change
/// an answer depends on lookups a source doesn't see, such as a re-export
/// whose source package isn't listed yet. See [oak_db::libraries_pending()]
/// for why any environment counts.
pub fn candidates(
    db: &dyn Db,
    file: File,
    context: &CompletionContext,
    options: &CompletionOptions,
) -> Candidates {
    collect_candidates(db, file, context, options, ExtractionCall::Resolve)
}

/// The Oak item that a completion request at `offset` in `file` offers with
/// `label` and `kind`, recomputed from the current analysis, so resolving an
/// item needs nothing kept from the request that listed it. `None` if no such
/// item is offered there.
///
/// The item is the static candidate that survives deduplication, as in
/// [CompletionAnswer::new()]. When the call at `offset` accepts supplied
/// formals ([`EnclosingCall::accepts_supplied_formals()`]), a parameter item
/// that isn't static is the one [`Candidates::supply_formals()`] would build
/// for its name, with the same documentation. Host items aren't recomputed.
///
/// Labels can repeat within an answer, as for a function and a variable both
/// named `c`, but not with the same kind: deduplication keeps one candidate
/// per label and kind class, and Oak's sources build one insert text per
/// object name.
///
/// The request is recognized without a trigger character. A triggered
/// request differs only inside strings, where it offers nothing.
pub fn find_item(
    db: &dyn Db,
    file: File,
    offset: TextSize,
    label: &str,
    kind: Option<CompletionItemKind>,
    options: &CompletionOptions,
) -> Option<DocumentedItem> {
    let context = recognize(db, file, offset, None)?;
    let mut candidates = candidates(db, file, &context, options);
    let call = candidates.call.take();

    let (items, _) = CompletionAnswer::new(candidates).into_parts();
    let found = items
        .into_iter()
        .find(|documented| documented.item.label == label && documented.item.kind == kind);
    if found.is_some() {
        return found;
    }

    let builder = ItemBuilder::new(
        &context.cursor,
        file.line_index(db),
        options.position_encoding,
    );
    let candidate = call?.supplied_formal(&builder, label)?;
    if candidate.item.kind != kind {
        return None;
    }
    Some(DocumentedItem {
        item: candidate.item,
        documentation: candidate.documentation,
        source: candidate.source,
    })
}

/// Whether to resolve the enclosing call of an extraction context, as in
/// `f(df$|)`. No Oak source answers there, so the call's owner and the
/// pending state of its packages only serve a host that may answer for the
/// call, such as with a custom completer. [`completions()`] has no host and
/// skips the lookup, which would otherwise also mark the answer incomplete
/// for packages that can't change it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtractionCall {
    Resolve,
    Skip,
}

fn collect_candidates(
    db: &dyn Db,
    file: File,
    context: &CompletionContext,
    options: &CompletionOptions,
    extraction_call: ExtractionCall,
) -> Candidates {
    let mut out = Candidates {
        offset: context.cursor.offset,
        ..Candidates::default()
    };

    out.retry.libraries_pending = libraries_pending(db);

    let items = ItemBuilder::new(
        &context.cursor,
        file.line_index(db),
        options.position_encoding,
    );

    match &context.kind {
        ContextKind::General(GeneralContext { call: Some(_), .. }) |
        ContextKind::String(StringContext {
            site: StringSite::Other { call: Some(_) },
            trigger: None,
            ..
        }) if argument_values::add(db, file, &items, &mut out) => out.argument_values = true,
        ContextKind::Roxygen { typed_tag } => {
            if typed_tag.is_some() {
                roxygen::add_tags(db, file, &items, &mut out);
            }
        },
        ContextKind::String(string) => match &string.site {
            StringSite::Subset { .. } => {},
            // Suppress automatic suggestions for trigger characters that are
            // ordinary string text (posit-dev/positron#1884).
            StringSite::Other { .. } if string.trigger.is_some() => {},
            StringSite::Other { .. } => {
                file_paths::add_entries(
                    db,
                    file,
                    &string.token,
                    options.fallback_dir,
                    &items,
                    &mut out,
                );
            },
        },
        ContextKind::Namespace {
            package,
            visibility,
        } => namespace::add_names(db, file, package, *visibility, &items, &mut out),
        ContextKind::Extract { .. } if extraction_call == ExtractionCall::Skip => {},
        ContextKind::Extract { call, .. } => {
            out.call = call
                .as_ref()
                .map(|call| EnclosingCall::new(db, file, call, false, &mut out.retry));
        },
        ContextKind::General(general) => add_general(db, file, general, &items, &mut out),
    }

    out
}

fn add_general(
    db: &dyn Db,
    file: File,
    general: &GeneralContext,
    items: &ItemBuilder,
    out: &mut Candidates,
) {
    if let Some(call) = &general.call {
        add_call(db, file, call, items, out);
    }

    if general.names {
        let visible = file.visible_names_at(db, items.cursor.offset);
        keywords::add_keywords(items, out);
        names::add_visible(db, file, &visible, items, out);
        names::add_workspace(db, file, &visible, items, out);
    }
}

/// The enclosing call adds its static formals, so
/// [`Candidates::supply_formals()`] can tell whether static formals exist.
/// Static and supplied formals share the call's topic and documentation.
fn add_call(db: &dyn Db, file: File, call: &CallSite, items: &ItemBuilder, out: &mut Candidates) {
    let at_name = call.position == ArgumentPosition::Name;
    let call = EnclosingCall::new(db, file, call, at_name, &mut out.retry);
    call.add_formals(items, out);
    out.call = Some(call);
}
