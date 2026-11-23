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
//!
//! The handlers fall back when the source returns an error. A panic in the
//! source fails the request instead, as does an R error escaping Ark's
//! `try_r_task()`, which re-raises it as a panic.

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
/// source supplies none or returns an error.
///
/// Returns an error when the document isn't open, like the other request
/// handlers.
#[tracing::instrument(level = "info", skip_all)]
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

    let topic = match hover_topic(state.db(), file, position, encoding) {
        Ok(Some(topic)) => topic,
        Ok(None) => return Ok(None),
        Err(err) => {
            crate::log_error!("{err:?}");
            return Ok(None);
        },
    };

    let markup = match documentation(HoverRequest { file, topic }) {
        Ok(Some(markup)) => markup,
        Ok(None) => return Ok(None),
        Err(err) => {
            crate::log_error!("{err:?}");
            return Ok(None);
        },
    };

    Ok(Some(Hover {
        contents: HoverContents::Markup(markup),
        range: None,
    }))
}

/// Answers signature help from the callee's static description, which
/// `documentation` may replace. The static help stands when the source
/// declines or returns an error. No result outside a call's parentheses.
///
/// Returns an error when the document isn't open, like the other request
/// handlers.
#[tracing::instrument(level = "info", skip_all)]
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

    let StaticSignatureHelp { help, request } =
        match static_signature_help(state.db(), file, position, encoding) {
            Ok(Some(result)) => result,
            Ok(None) => return Ok(None),
            Err(err) => {
                crate::log_error!("{err:?}");
                return Ok(None);
            },
        };

    match documentation(request) {
        Ok(reply) => Ok(reply.help_or(help)),
        Err(err) => {
            crate::log_error!("{err:?}");
            Ok(help)
        },
    }
}

#[cfg(test)]
mod tests {
    use legacy_ide::hover::HoverTopic;
    use legacy_ide::signature_help::SignatureHelpRequest;
    use tower_lsp_server::ls_types::Hover;
    use tower_lsp_server::ls_types::HoverContents;
    use tower_lsp_server::ls_types::HoverParams;
    use tower_lsp_server::ls_types::MarkupContent;
    use tower_lsp_server::ls_types::MarkupKind;
    use tower_lsp_server::ls_types::Position;
    use tower_lsp_server::ls_types::SignatureHelp;
    use tower_lsp_server::ls_types::SignatureHelpParams;
    use tower_lsp_server::ls_types::SignatureInformation;
    use tower_lsp_server::ls_types::TextDocumentIdentifier;
    use tower_lsp_server::ls_types::TextDocumentPositionParams;
    use tower_lsp_server::ls_types::Uri;

    use crate::help_handlers::handle_hover;
    use crate::help_handlers::handle_signature_help;
    use crate::help_handlers::HoverRequest;
    use crate::help_handlers::SignatureHelpReply;
    use crate::state::WorldState;
    use crate::tests::utils::make_state;
    use crate::tests::utils::test_path;
    use crate::traits::url::UriExt;

    fn open(contents: &str) -> (WorldState, Uri) {
        make_state(test_path("test.R").as_str(), contents)
    }

    fn position_params(uri: &Uri, line: u32, character: u32) -> TextDocumentPositionParams {
        TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: Position::new(line, character),
        }
    }

    fn hover_at(
        contents: &str,
        line: u32,
        character: u32,
        documentation: impl FnOnce(HoverRequest) -> anyhow::Result<Option<MarkupContent>>,
    ) -> Option<Hover> {
        let (state, uri) = open(contents);
        let params = HoverParams {
            text_document_position_params: position_params(&uri, line, character),
            work_done_progress_params: Default::default(),
        };
        handle_hover(params, &state, documentation).unwrap()
    }

    fn signature_help_at(
        contents: &str,
        line: u32,
        character: u32,
        documentation: impl FnOnce(SignatureHelpRequest) -> anyhow::Result<SignatureHelpReply>,
    ) -> Option<SignatureHelp> {
        let (state, uri) = open(contents);
        let params = SignatureHelpParams {
            context: None,
            text_document_position_params: position_params(&uri, line, character),
            work_done_progress_params: Default::default(),
        };
        handle_signature_help(params, &state, documentation).unwrap()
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
        let hover = hover_at("utils::head(x)", 0, 8, |_| Ok(None));
        assert_eq!(hover, None);
    }

    #[test]
    fn test_hover_hands_topic_and_file_to_documentation() {
        let (state, uri) = open("x <- 1\nutils::head(x)");
        let params = HoverParams {
            text_document_position_params: position_params(&uri, 1, 8),
            work_done_progress_params: Default::default(),
        };
        let mut seen = None;
        let hover = handle_hover(params, &state, |request| {
            seen = Some(request);
            Ok(Some(markdown("docs")))
        })
        .unwrap()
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

        let path = uri.to_document_path().unwrap();
        let file = state.open_file(&path).unwrap().file();
        assert_eq!(request.file, file);
    }

    #[test]
    fn test_hover_without_topic_skips_documentation() {
        let hover = hover_at("head", 0, 2, |_| {
            panic!("Expected no documentation request");
        });
        assert_eq!(hover, None);
    }

    #[test]
    fn test_hover_incomplete_namespace_skips_documentation() {
        let hover = hover_at("utils::", 0, 2, |_| {
            panic!("Expected no documentation request");
        });
        assert_eq!(hover, None);
    }

    #[test]
    fn test_hover_documentation_error_is_none() {
        let hover = hover_at("head(x)", 0, 2, |_| Err(anyhow::anyhow!("No session")));
        assert_eq!(hover, None);
    }

    #[test]
    fn test_signature_help_declined_is_static_help() {
        let help = signature_help_at("f <- function(a, b) NULL\nf(1, )", 1, 5, |_| {
            Ok(SignatureHelpReply::Decline)
        })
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
        let help = signature_help_at("f <- function(a, b) NULL\nf()", 1, 2, |_| {
            Err(anyhow::anyhow!("No session"))
        })
        .unwrap();

        assert_eq!(signature_label(&help), "f(a, b)");
    }

    #[test]
    fn test_signature_help_fill_replaces_static_help() {
        let mut seen = None;
        let help = signature_help_at("f <- function(a, b) NULL\nf()", 1, 2, |request| {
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
        })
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
        let help = signature_help_at("g()", 0, 2, |_| Ok(SignatureHelpReply::Decline));
        assert_eq!(help, None);
    }

    #[test]
    fn test_signature_help_outside_call_skips_documentation() {
        let help = signature_help_at("f()", 0, 3, |_| {
            panic!("Expected no documentation request");
        });
        assert_eq!(help, None);
    }
}
