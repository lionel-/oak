//
// help_handlers.rs
//
// Copyright (C) 2022-2026 Posit Software, PBC. All rights reserved.
//
//

//! Hover and signature help with a host-supplied documentation source.
//!
//! The source receives owned request data without database handles or syntax
//! nodes. An R error escaping an embedded R task skips destructors, so a
//! task-owned Salsa handle could leak and block later writes.

use aether_lsp_utils::proto::PositionEncoding;
use legacy_ide::db::LegacyDb;
use legacy_ide::hover::hover_topic;
use legacy_ide::hover::HoverTopic;
use legacy_ide::signature_help::static_signature_help;
use legacy_ide::signature_help::SignatureHelpRequest;
use legacy_ide::signature_help::StaticSignatureHelp;
use oak_db::File;
use tower_lsp_server::ls_types::Hover;
use tower_lsp_server::ls_types::HoverContents;
use tower_lsp_server::ls_types::HoverParams;
use tower_lsp_server::ls_types::MarkupContent;
use tower_lsp_server::ls_types::Position;
use tower_lsp_server::ls_types::SignatureHelp;
use tower_lsp_server::ls_types::SignatureHelpParams;

use crate::backend::LspResult;
use crate::state::WorldState;
use crate::traits::url::UriExt;

/// A recognized hover topic with its file, so the source can resolve the
/// topic's package through static analysis of the name at `topic.range`
/// rather than from the topic text alone.
#[derive(Debug, Clone)]
pub struct HoverRequest {
    pub file: File,
    pub topic: HoverTopic,
}

/// The documentation source's answer to a [`SignatureHelpRequest`].
#[derive(Debug)]
pub enum SignatureHelpReply {
    /// The source has nothing to add, so the static help stands.
    Decline,
    /// Replaces the static help, e.g. with evaluated formals and parameter
    /// documentation.
    Fill(SignatureHelp),
}

impl SignatureHelpReply {
    /// Returns `fallback` for [`SignatureHelpReply::Decline`], otherwise the
    /// reply's help.
    pub fn help_or(self, fallback: Option<SignatureHelp>) -> Option<SignatureHelp> {
        match self {
            SignatureHelpReply::Decline => fallback,
            SignatureHelpReply::Fill(help) => Some(help),
        }
    }
}

/// Answers hover with the documentation that `documentation` supplies for the
/// topic under the cursor. No result when no topic is recognized, or when the
/// source supplies none or fails.
///
/// Returns an error when the document isn't open, like the other request
/// handlers.
pub fn handle_hover(
    params: HoverParams,
    state: &WorldState,
    documentation: impl FnOnce(HoverRequest) -> anyhow::Result<Option<MarkupContent>>,
) -> LspResult<Option<Hover>> {
    let path = params
        .text_document_position_params
        .text_document
        .uri
        .to_document_path()?;
    let file = state.open_file(&path)?.file();
    let position = params.text_document_position_params.position;
    let encoding = state.config().position_encoding;

    Ok(hover_at(
        state.db(),
        file,
        position,
        encoding,
        documentation,
    ))
}

/// [`handle_hover()`] for a resolved file.
fn hover_at(
    db: &dyn LegacyDb,
    file: File,
    position: Position,
    encoding: PositionEncoding,
    documentation: impl FnOnce(HoverRequest) -> anyhow::Result<Option<MarkupContent>>,
) -> Option<Hover> {
    let topic = match hover_topic(db, file, position, encoding) {
        Ok(topic) => topic?,
        Err(err) => {
            crate::log_error!("{err:?}");
            return None;
        },
    };

    let markup = match documentation(HoverRequest { file, topic }) {
        Ok(markup) => markup?,
        Err(err) => {
            crate::log_error!("{err:?}");
            return None;
        },
    };

    Some(Hover {
        contents: HoverContents::Markup(markup),
        range: None,
    })
}

/// Answers signature help from the callee's static description, which
/// `documentation` may replace. The static help stands when the source
/// declines or fails. No result outside a call's parentheses.
///
/// Returns an error when the document isn't open, like the other request
/// handlers.
pub fn handle_signature_help(
    params: SignatureHelpParams,
    state: &WorldState,
    documentation: impl FnOnce(SignatureHelpRequest) -> anyhow::Result<SignatureHelpReply>,
) -> LspResult<Option<SignatureHelp>> {
    let path = params
        .text_document_position_params
        .text_document
        .uri
        .to_document_path()?;
    let file = state.open_file(&path)?.file();
    let position = params.text_document_position_params.position;
    let encoding = state.config().position_encoding;

    Ok(signature_help_at(
        state.db(),
        file,
        position,
        encoding,
        documentation,
    ))
}

/// [`handle_signature_help()`] for a resolved file.
fn signature_help_at(
    db: &dyn LegacyDb,
    file: File,
    position: Position,
    encoding: PositionEncoding,
    documentation: impl FnOnce(SignatureHelpRequest) -> anyhow::Result<SignatureHelpReply>,
) -> Option<SignatureHelp> {
    let StaticSignatureHelp { help, request } =
        match static_signature_help(db, file, position, encoding) {
            Ok(result) => result?,
            Err(err) => {
                crate::log_error!("{err:?}");
                return None;
            },
        };

    match documentation(request) {
        Ok(reply) => reply.help_or(help),
        Err(err) => {
            crate::log_error!("{err:?}");
            help
        },
    }
}

#[cfg(test)]
mod tests {
    use aether_lsp_utils::proto::PositionEncoding;
    use aether_path::FilePath;
    use legacy_ide::hover::HoverTopic;
    use oak_db::File;
    use oak_db::OakDatabase;
    use oak_scan::DbScan;
    use tower_lsp_server::ls_types::HoverContents;
    use tower_lsp_server::ls_types::MarkupContent;
    use tower_lsp_server::ls_types::MarkupKind;
    use tower_lsp_server::ls_types::Position;
    use tower_lsp_server::ls_types::SignatureHelp;
    use tower_lsp_server::ls_types::SignatureInformation;
    use url::Url;

    use crate::help_handlers::hover_at;
    use crate::help_handlers::signature_help_at;
    use crate::help_handlers::SignatureHelpReply;

    fn open(contents: &str) -> (OakDatabase, File) {
        let mut db = OakDatabase::new();
        let path = FilePath::from_url(&Url::parse("file:///test.R").unwrap());
        let file = db.upsert_editor(path, contents.to_string());
        (db, file)
    }

    fn markdown(value: &str) -> MarkupContent {
        MarkupContent {
            kind: MarkupKind::Markdown,
            value: value.to_string(),
        }
    }

    fn signature_label(help: &SignatureHelp) -> &str {
        help.signatures[0].label.as_str()
    }

    #[test]
    fn test_hover_without_documentation_is_none() {
        let (db, file) = open("utils::head(x)");
        let hover = hover_at(
            &db,
            file,
            Position::new(0, 8),
            PositionEncoding::Utf8,
            |_| Ok(None),
        );
        assert_eq!(hover, None);
    }

    #[test]
    fn test_hover_hands_topic_and_file_to_documentation() {
        let (db, file) = open("x <- 1\nutils::head(x)");
        let mut seen = None;
        let hover = hover_at(
            &db,
            file,
            Position::new(1, 8),
            PositionEncoding::Utf8,
            |request| {
                seen = Some(request);
                Ok(Some(markdown("docs")))
            },
        )
        .unwrap();

        let HoverContents::Markup(markup) = hover.contents else {
            panic!("Expected markup contents");
        };
        assert_eq!(markup, markdown("docs"));

        let request = seen.unwrap();
        let HoverTopic {
            topic,
            package,
            range,
        } = request.topic;
        assert_eq!(topic, "head");
        assert_eq!(package.as_deref(), Some("utils"));
        assert_eq!(u32::from(range.start()), 14);
        assert_eq!(u32::from(range.end()), 18);
        assert_eq!(request.file, file);
    }

    #[test]
    fn test_hover_without_topic_skips_documentation() {
        let (db, file) = open("head");
        let hover = hover_at(
            &db,
            file,
            Position::new(0, 2),
            PositionEncoding::Utf8,
            |_| {
                panic!("Expected no documentation request");
            },
        );
        assert_eq!(hover, None);
    }

    #[test]
    fn test_hover_incomplete_namespace_skips_documentation() {
        let (db, file) = open("utils::");
        let hover = hover_at(
            &db,
            file,
            Position::new(0, 2),
            PositionEncoding::Utf8,
            |_| {
                panic!("Expected no documentation request");
            },
        );
        assert_eq!(hover, None);
    }

    #[test]
    fn test_hover_documentation_error_is_none() {
        let (db, file) = open("head(x)");
        let hover = hover_at(
            &db,
            file,
            Position::new(0, 2),
            PositionEncoding::Utf8,
            |_| Err(anyhow::anyhow!("No session")),
        );
        assert_eq!(hover, None);
    }

    #[test]
    fn test_signature_help_declined_is_static_help() {
        let (db, file) = open("f <- function(a, b) NULL\nf(1, )");
        let help = signature_help_at(
            &db,
            file,
            Position::new(1, 5),
            PositionEncoding::Utf8,
            |_| Ok(SignatureHelpReply::Decline),
        )
        .unwrap();

        assert_eq!(signature_label(&help), "f(a, b)");
        assert_eq!(help.active_parameter, Some(1));
        let parameters = help.signatures[0].parameters.as_ref().unwrap();
        assert!(parameters
            .iter()
            .all(|parameter| parameter.documentation.is_none()));
    }

    #[test]
    fn test_signature_help_documentation_error_is_static_help() {
        let (db, file) = open("f <- function(a, b) NULL\nf()");
        let help = signature_help_at(
            &db,
            file,
            Position::new(1, 2),
            PositionEncoding::Utf8,
            |_| Err(anyhow::anyhow!("No session")),
        )
        .unwrap();

        assert_eq!(signature_label(&help), "f(a, b)");
    }

    #[test]
    fn test_signature_help_fill_replaces_static_help() {
        let (db, file) = open("f <- function(a, b) NULL\nf()");
        let mut seen = None;
        let help = signature_help_at(
            &db,
            file,
            Position::new(1, 2),
            PositionEncoding::Utf8,
            |request| {
                seen = Some(request);
                Ok(SignatureHelpReply::Fill(SignatureHelp {
                    signatures: vec![SignatureInformation {
                        label: String::from("f(x)"),
                        documentation: None,
                        parameters: None,
                        active_parameter: None,
                    }],
                    active_signature: None,
                    active_parameter: None,
                }))
            },
        )
        .unwrap();

        assert_eq!(signature_label(&help), "f(x)");

        let request = seen.unwrap();
        assert_eq!(request.arguments.callee, "f");
        let topic = request.topic.unwrap();
        assert_eq!(topic.name, "f");
        assert_eq!(topic.package, None);
    }

    #[test]
    fn test_signature_help_undescribed_callee_declined_is_none() {
        // `g` has no static definition, so there is no fallback signature.
        let (db, file) = open("g()");
        let help = signature_help_at(
            &db,
            file,
            Position::new(0, 2),
            PositionEncoding::Utf8,
            |_| Ok(SignatureHelpReply::Decline),
        );
        assert_eq!(help, None);
    }

    #[test]
    fn test_signature_help_outside_call_skips_documentation() {
        let (db, file) = open("f()");
        let help = signature_help_at(
            &db,
            file,
            Position::new(0, 3),
            PositionEncoding::Utf8,
            |_| {
                panic!("Expected no documentation request");
            },
        );
        assert_eq!(help, None);
    }
}
