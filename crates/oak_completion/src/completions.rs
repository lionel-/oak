//! Selects item sources from the recognized context and builds the answer.

use std::path::Path;

use aether_lsp_utils::proto::PositionEncoding;
use biome_rowan::TextSize;
use oak_db::Db;
use oak_db::File;
use oak_db::libraries_pending;
use oak_ide::ArgumentPosition;

use crate::answer::Candidates;
use crate::answer::CompletionAnswer;
use crate::context::CompletionContext;
use crate::context::ContextKind;
use crate::context::GeneralContext;
use crate::context::StringSite;
use crate::item::ItemBuilder;
use crate::recognize::recognize;
use crate::sources::file_paths;
use crate::sources::formals;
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
    CompletionAnswer::new(candidates(db, file, &context, options))
}

/// The candidates of every source `context` selects, before deduplication
/// and ranking. A host with an R session merges its own candidates into the
/// result before building the answer with [CompletionAnswer::new()].
///
/// [ContextKind::Extract] and [StringSite::Subset] get no candidates because
/// listing an object's names requires a session.
///
/// Every context's answer is incomplete while any environment, the default
/// or a workspace one, has a library resolution run queued or running
/// ([oak_db::libraries_pending()]), even when its sources read no library.
pub fn candidates(
    db: &dyn Db,
    file: File,
    context: &CompletionContext,
    options: &CompletionOptions,
) -> Candidates {
    let mut out = Candidates::default();

    // Set for every context rather than per source. Deciding per source which
    // answers a run can change misses cases such as a local definition that a
    // package not listed yet would mask, or a re-export whose source isn't
    // listed yet. The cost is that answers reading no library, such as
    // keywords and file paths, also retry while a run is queued or running.
    // `libraries_pending()` documents why any environment counts.
    out.incompleteness.libraries_resolving = libraries_pending(db);

    let items = ItemBuilder::new(
        &context.cursor,
        file.line_index(db),
        options.position_encoding,
    );

    match &context.kind {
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
        ContextKind::Extract { .. } => {},
        ContextKind::General(general) => add_general(db, file, general, &items, &mut out),
    }

    out
}

/// Formals where an argument name can go, and names, keywords and the
/// workspace tier where any name can go. At an empty argument, as in `f(|)`,
/// only the formals apply.
fn add_general(
    db: &dyn Db,
    file: File,
    general: &GeneralContext,
    items: &ItemBuilder,
    out: &mut Candidates,
) {
    let formals_call = general
        .call
        .as_ref()
        .filter(|call| call.position == ArgumentPosition::Name);

    if formals_call.is_none() && !general.names {
        return;
    }

    if let Some(call) = formals_call {
        formals::add_formals(db, file, call, items, out);
    }

    if general.names {
        let visible = file.visible_names_at(db, items.cursor.offset);
        keywords::add_keywords(items, out);
        names::add_visible(db, file, &visible, items, out);
        names::add_workspace(db, file, &visible, items, out);
    }
}
