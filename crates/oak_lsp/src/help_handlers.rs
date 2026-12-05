//
// help_handlers.rs
//
// Copyright (C) 2022-2026 Posit Software, PBC. All rights reserved.
//
//

//! Hover and signature help with a host-supplied documentation source.
//!
//! `oak_ide` identifies the help topic or call and describes the callee
//! statically. The handlers build the LSP response from the documentation
//! source's reply.
//!
//! The source receives owned request data without database handles or syntax
//! nodes. An R error escaping an embedded R task skips destructors, so a
//! task-owned Salsa handle could leak and block later writes. Salsa IDs such
//! as `File` and `Package` own no database handles and may cross.
//!
//! The handlers fall back to the static description when the source declines
//! or returns an error. A panic in the source fails the request instead, as
//! does an R error escaping Ark's `try_r_task()`, which re-raises it as a
//! panic.
//!
//! Sources that replace static formals supply parameters rather than
//! signature text, so hover and signature help share signature formatting.

use std::collections::HashMap;

use aether_lsp_utils::proto::PositionEncoding;
use anyhow::anyhow;
use biome_line_index::WideEncoding;
use biome_text_size::TextRange;
use biome_text_size::TextSize;
use oak_db::File;
use oak_ide::DocumentationLookup;
use oak_ide::HelpTopic;
use oak_ide::SignatureParameter;
use oak_ide::StaticHover;
use oak_ide::StaticSignatureHelp;
use tower_lsp_server::ls_types::Documentation;
use tower_lsp_server::ls_types::Hover;
use tower_lsp_server::ls_types::HoverContents;
use tower_lsp_server::ls_types::HoverParams;
use tower_lsp_server::ls_types::MarkupContent;
use tower_lsp_server::ls_types::MarkupKind;
use tower_lsp_server::ls_types::ParameterInformation;
use tower_lsp_server::ls_types::ParameterLabel;
use tower_lsp_server::ls_types::Position;
use tower_lsp_server::ls_types::SignatureHelp;
use tower_lsp_server::ls_types::SignatureHelpParams;
use tower_lsp_server::ls_types::SignatureInformation;
use tower_lsp_server::ls_types::Uri;

use crate::backend::LspResult;
use crate::markdown::md_codeblock;
use crate::state::WorldState;
use crate::traits::url::UriExt;

/// Owned input for a hover documentation source that returns a [`HoverReply`].
/// The file and name's range let the source perform further lookup without
/// relying on spelling alone.
#[derive(Debug, Clone)]
pub struct HoverRequest {
    pub file: File,
    /// Source text of the hovered expression, `f`, `pkg::f` or `pkg:::f`, as
    /// in [`SignatureHelpRequest::callee`].
    pub callee: String,
    /// The hovered help topic, including any statically resolved package.
    /// [`HelpTopic::packages()`] is the search order for name-based lookup,
    /// written package first.
    pub topic: HelpTopic,
    /// The name's byte range, such as `f` in `pkg::f`, not the range of the
    /// whole expression that resolution covers.
    pub range: TextRange,
    /// The static documentation lookup, so the source need not repeat name
    /// resolution. Its `target` lists the defining package first for
    /// re-exports, and is what a cache lookup such as Oak's
    /// `oak_help::HelpTarget::snapshot()` takes, with `topic.name` as the
    /// alias. It includes consulted installed packages even when no target is
    /// found.
    pub lookup: DocumentationLookup,
}

/// Owned input for the documentation source of signature help.
#[derive(Debug, Clone)]
pub struct SignatureHelpRequest {
    /// Source text of the callee, `f`, `pkg::f` or `obj$f`, which a session
    /// evaluates to find the function a call would invoke.
    pub callee: String,
    /// The callee's help topic, including any statically resolved package.
    /// [`HelpTopic::packages()`] is the search order for name-based lookup,
    /// written package first. `None` for expressions that name no topic, such
    /// as `obj$f` or an incomplete `utils::`.
    pub topic: Option<HelpTopic>,
    /// The static documentation lookup, as in [`HoverRequest::lookup`].
    pub lookup: DocumentationLookup,
}

/// The documentation source's answer to a [`SignatureHelpRequest`]. The
/// handler builds the label and matches arguments against the resulting
/// parameter list, so sources need not compute label offsets or the active
/// parameter.
#[derive(Debug)]
pub enum SignatureHelpReply {
    /// The source has nothing to add, so the static help stands.
    Decline,
    /// Supplies the parameter list, replacing any statically resolved
    /// formals. Also permits signature help for functions known only to the
    /// session, such as console definitions.
    Parameters(Vec<DocumentedParameter>),
    /// Adds documentation to static parameters by name. Extra names are
    /// ignored. Produces no signature help if static analysis cannot
    /// describe the callee.
    Describe(HashMap<String, MarkupContent>),
}

/// The documentation source's answer to a [`HoverRequest`]. Sources supply
/// formals rather than signature Markdown so hover and signature help share
/// signature formatting.
#[derive(Debug)]
pub enum HoverReply {
    /// Uses the static signature, or produces no hover if static analysis
    /// cannot describe the callee.
    Decline,
    /// Displays the supplied markup without adding a static signature.
    Page(MarkupContent),
    /// Replaces static formals, even when static analysis cannot describe
    /// the callee. The handler renders the parameter labels as a signature
    /// with the callee as written. Parameter documentation is ignored.
    Parameters(Vec<DocumentedParameter>),
}

/// A parameter supplied by a documentation source.
#[derive(Debug, Clone)]
pub struct DocumentedParameter {
    /// The formal's name, matched against the call's argument names.
    pub name: String,
    /// The parameter's text in the signature, `name` or `name = default`.
    /// Truncated by [`oak_ide::signature_label()`].
    pub label: String,
    pub documentation: Option<MarkupContent>,
}

/// Answers hover with a page from `documentation` or a signature rendered
/// from its parameters as an R code block. If the source declines or returns
/// an error, uses the static signature instead. Returns `None` if no topic
/// is recognized, or if neither the source nor static analysis can supply
/// hover content.
///
/// Returns an error when the document isn't open, like the other request
/// handlers.
#[tracing::instrument(level = "info", skip_all)]
pub fn handle_hover(
    params: HoverParams,
    state: &WorldState,
    documentation: impl FnOnce(HoverRequest) -> anyhow::Result<HoverReply>,
) -> LspResult<Option<Hover>> {
    let Some((file, offset)) = request_offset(
        &params.text_document_position_params.text_document.uri,
        params.text_document_position_params.position,
        state,
    )?
    else {
        return Ok(None);
    };

    let Some(StaticHover {
        topic,
        range,
        callee,
        parameters,
        documentation: lookup,
    }) = oak_ide::static_hover(state.db(), file, offset)
    else {
        return Ok(None);
    };

    let request = HoverRequest {
        file,
        callee: callee.clone(),
        topic,
        range,
        lookup,
    };
    let reply = documentation(request).unwrap_or_else(|err| {
        crate::log_error!("{err:?}");
        HoverReply::Decline
    });

    let markup = match reply {
        HoverReply::Page(markup) => markup,
        HoverReply::Parameters(parameters) => signature_markup(
            &callee,
            parameters.iter().map(|parameter| parameter.label.as_str()),
        ),
        HoverReply::Decline => {
            let Some(parameters) = parameters else {
                return Ok(None);
            };
            signature_markup(
                &callee,
                parameters.iter().map(|parameter| parameter.label.as_str()),
            )
        },
    };

    Ok(Some(Hover {
        contents: HoverContents::Markup(markup),
        range: None,
    }))
}

/// Answers signature help from the callee's static description, which
/// `documentation` may replace or supplement with parameter documentation.
/// The static help stands when the source declines or returns an error.
/// Returns `None` outside a call's parentheses, or when neither static
/// analysis nor the source supplies parameters.
///
/// Returns an error when the document isn't open, like the other request
/// handlers.
#[tracing::instrument(level = "info", skip_all)]
pub fn handle_signature_help(
    params: SignatureHelpParams,
    state: &WorldState,
    documentation: impl FnOnce(SignatureHelpRequest) -> anyhow::Result<SignatureHelpReply>,
) -> LspResult<Option<SignatureHelp>> {
    let Some((file, offset)) = request_offset(
        &params.text_document_position_params.text_document.uri,
        params.text_document_position_params.position,
        state,
    )?
    else {
        return Ok(None);
    };

    let Some(StaticSignatureHelp {
        call,
        topic,
        parameters,
        documentation: lookup,
    }) = oak_ide::static_signature_help(state.db(), file, offset)
    else {
        return Ok(None);
    };

    let request = SignatureHelpRequest {
        callee: call.callee.clone(),
        topic,
        lookup,
    };
    let reply = documentation(request).unwrap_or_else(|err| {
        crate::log_error!("{err:?}");
        SignatureHelpReply::Decline
    });

    let parameters = match reply {
        SignatureHelpReply::Parameters(parameters) => parameters,
        SignatureHelpReply::Decline => {
            let Some(parameters) = parameters else {
                return Ok(None);
            };
            undocumented(parameters)
        },
        SignatureHelpReply::Describe(mut descriptions) => {
            let Some(parameters) = parameters else {
                return Ok(None);
            };
            let mut parameters = undocumented(parameters);
            for parameter in &mut parameters {
                parameter.documentation = descriptions.remove(&parameter.name);
            }
            parameters
        },
    };

    let names: Vec<&str> = parameters
        .iter()
        .map(|parameter| parameter.name.as_str())
        .collect();

    // The frontend still highlights the first parameter when the active
    // parameter is `None`, so an index past the last parameter stands for "no
    // parameter matches".
    let active = call.active_formal(&names).unwrap_or(names.len() + 1);
    let active = u32::try_from(active).ok();

    let label = oak_ide::signature_label(
        &call.callee,
        parameters.iter().map(|parameter| parameter.label.as_str()),
    );
    let encoding = state.config().position_encoding;

    let mut information = Vec::with_capacity(parameters.len());
    for (parameter, range) in parameters.into_iter().zip(label.parameters) {
        let start = label_offset(&label.text, usize::from(range.start()), encoding)?;
        let end = label_offset(&label.text, usize::from(range.end()), encoding)?;
        information.push(ParameterInformation {
            label: ParameterLabel::LabelOffsets([start, end]),
            documentation: parameter.documentation.map(Documentation::MarkupContent),
        });
    }

    let signature = SignatureInformation {
        label: label.text,
        documentation: None,
        parameters: Some(information),
        active_parameter: active,
    };

    Ok(Some(SignatureHelp {
        signatures: vec![signature],
        active_signature: None,
        active_parameter: active,
    }))
}

/// Resolves `uri` to an open file and converts `position` to a byte offset
/// using the session's position encoding.
///
/// Returns `Ok(None)` for a position that doesn't fit the file's text
/// (`WorldState::request_offset()`), which can occur when a request races an
/// edit. Returns an error if the document is not open or the URI cannot be
/// converted to a document path.
pub fn request_offset(
    uri: &Uri,
    position: Position,
    state: &WorldState,
) -> LspResult<Option<(File, TextSize)>> {
    let path = uri.to_document_path()?;
    let file = state.open_file(&path)?.file();

    Ok(state
        .request_offset(file, position)
        .map(|offset| (file, offset)))
}

fn signature_markup<'a>(callee: &str, labels: impl IntoIterator<Item = &'a str>) -> MarkupContent {
    let label = oak_ide::signature_label(callee, labels);
    MarkupContent {
        kind: MarkupKind::Markdown,
        value: md_codeblock("r", &label.text),
    }
}

fn undocumented(parameters: Vec<SignatureParameter>) -> Vec<DocumentedParameter> {
    parameters
        .into_iter()
        .map(|parameter| DocumentedParameter {
            name: parameter.name,
            label: parameter.label,
            documentation: None,
        })
        .collect()
}

/// Converts a byte offset in a signature label to code units of `encoding`.
fn label_offset(label: &str, offset: usize, encoding: PositionEncoding) -> anyhow::Result<u32> {
    let prefix = label
        .get(..offset)
        .ok_or_else(|| anyhow!("Offset {offset} isn't a character boundary of `{label}`"))?;

    Ok(u32::try_from(encoded_len(prefix, encoding))?)
}

/// The length of `text` in code units of `encoding`.
fn encoded_len(text: &str, encoding: PositionEncoding) -> usize {
    match encoding {
        PositionEncoding::Utf8 => text.len(),
        PositionEncoding::Wide(WideEncoding::Utf16) => text.encode_utf16().count(),
        PositionEncoding::Wide(WideEncoding::Utf32) => text.chars().count(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use aether_path::FilePath;
    use oak_db::DbInputs;
    use oak_db::EnvironmentStatus;
    use oak_db::FileRevision;
    use oak_db::OakDatabase;
    use oak_db::Package;
    use oak_db::PackageFiles;
    use oak_db::Root;
    use oak_db::RootKind;
    use oak_ide::DocumentationLookup;
    use oak_ide::HelpTopic;
    use oak_package_metadata::namespace::Namespace;
    use salsa::Setter;
    use stdext::SortedVec;
    use tower_lsp_server::ls_types::Documentation;
    use tower_lsp_server::ls_types::Hover;
    use tower_lsp_server::ls_types::HoverContents;
    use tower_lsp_server::ls_types::HoverParams;
    use tower_lsp_server::ls_types::MarkupContent;
    use tower_lsp_server::ls_types::MarkupKind;
    use tower_lsp_server::ls_types::ParameterLabel;
    use tower_lsp_server::ls_types::Position;
    use tower_lsp_server::ls_types::SignatureHelp;
    use tower_lsp_server::ls_types::SignatureHelpParams;
    use tower_lsp_server::ls_types::TextDocumentIdentifier;
    use tower_lsp_server::ls_types::TextDocumentPositionParams;
    use tower_lsp_server::ls_types::Uri;
    use url::Url;

    use crate::help_handlers::handle_hover;
    use crate::help_handlers::handle_signature_help;
    use crate::help_handlers::request_offset;
    use crate::help_handlers::DocumentedParameter;
    use crate::help_handlers::HoverReply;
    use crate::help_handlers::HoverRequest;
    use crate::help_handlers::SignatureHelpReply;
    use crate::help_handlers::SignatureHelpRequest;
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

    fn hover_params(uri: &Uri, line: u32, character: u32) -> HoverParams {
        HoverParams {
            text_document_position_params: position_params(uri, line, character),
            work_done_progress_params: Default::default(),
        }
    }

    fn signature_help_params(uri: &Uri, line: u32, character: u32) -> SignatureHelpParams {
        SignatureHelpParams {
            context: None,
            text_document_position_params: position_params(uri, line, character),
            work_done_progress_params: Default::default(),
        }
    }

    fn hover_at(
        contents: &str,
        line: u32,
        character: u32,
        documentation: impl FnOnce(HoverRequest) -> anyhow::Result<HoverReply>,
    ) -> Option<Hover> {
        let (state, uri) = open(contents);
        handle_hover(hover_params(&uri, line, character), &state, documentation).unwrap()
    }

    fn signature_help_at(
        contents: &str,
        line: u32,
        character: u32,
        documentation: impl FnOnce(SignatureHelpRequest) -> anyhow::Result<SignatureHelpReply>,
    ) -> Option<SignatureHelp> {
        let (state, uri) = open(contents);
        let params = signature_help_params(&uri, line, character);
        handle_signature_help(params, &state, documentation).unwrap()
    }

    fn markdown(value: &str) -> MarkupContent {
        MarkupContent {
            kind: MarkupKind::Markdown,
            value: value.to_string(),
        }
    }

    fn r_code(signature: &str) -> MarkupContent {
        markdown(&format!("``` r\n{signature}\n```\n"))
    }

    fn hover_markup(hover: Option<Hover>) -> Option<MarkupContent> {
        match hover?.contents {
            HoverContents::Markup(markup) => Some(markup),
            _ => panic!("Expected markup contents"),
        }
    }

    fn target_packages(state: &WorldState, lookup: &DocumentationLookup) -> Option<Vec<String>> {
        let target = lookup.target.as_ref()?;
        let names = target
            .packages()
            .iter()
            .map(|package| package.package().name(state.db()).clone())
            .collect();
        Some(names)
    }

    fn consulted_packages(state: &WorldState, lookup: &DocumentationLookup) -> Vec<String> {
        lookup
            .packages
            .iter()
            .map(|package| package.name(state.db()).clone())
            .collect()
    }

    fn signature_label(help: &SignatureHelp) -> &str {
        help.signatures[0].label.as_str()
    }

    fn label_offsets(help: &SignatureHelp) -> Vec<[u32; 2]> {
        let parameters = help.signatures[0].parameters.as_ref().unwrap();
        parameters
            .iter()
            .map(|parameter| match parameter.label {
                ParameterLabel::LabelOffsets(offsets) => offsets,
                ParameterLabel::Simple(_) => panic!("Expected label offsets"),
            })
            .collect()
    }

    fn documentation(help: &SignatureHelp) -> Vec<Option<MarkupContent>> {
        let parameters = help.signatures[0].parameters.as_ref().unwrap();
        parameters
            .iter()
            .map(|parameter| match &parameter.documentation {
                None => None,
                Some(Documentation::MarkupContent(markup)) => Some(markup.clone()),
                Some(Documentation::String(_)) => panic!("Expected markup documentation"),
            })
            .collect()
    }

    fn install_pkg_with_foo(state: &mut WorldState) {
        let db: &mut OakDatabase = state.db_mut();
        let namespace = Namespace {
            exports: SortedVec::from_vec(vec![String::from("foo")]),
            ..Default::default()
        };
        let library = |path: &str| {
            FilePath::from_url(&Url::parse(&format!("file:///library/{path}")).unwrap())
        };
        let pkg = Package::new(
            db,
            library("pkg/DESCRIPTION"),
            String::from("pkg"),
            FileRevision::zero(),
            FileRevision::zero(),
            None,
            Some(namespace),
            PackageFiles::default(),
            Vec::new(),
        );
        let file = oak_db::File::new(
            db,
            library("pkg/R/foo.R"),
            FileRevision::zero(),
            Some(String::from("foo <- function(x, y = 1) NULL\n")),
            Some(pkg),
        );
        pkg.set_source_files(db, vec![file]);
        let root = Root::new(
            db,
            library("pkg"),
            RootKind::Library,
            Vec::new(),
            vec![pkg],
            Vec::new(),
        );
        db.default_environment()
            .set_status(db)
            .to(EnvironmentStatus::Resolved(vec![root]));
        db.library_roots().set_roots(db).to(vec![root]);
    }

    #[test]
    fn test_hover_undescribed_callee_without_documentation_is_none() {
        let hover = hover_at("utils::head(x)", 0, 8, |_| Ok(HoverReply::Decline));
        assert_eq!(hover, None);
    }

    #[test]
    fn test_hover_hands_topic_and_file_to_documentation() {
        let (state, uri) = open("x <- 1\nutils::head(x)");
        let mut seen = None;
        let hover = handle_hover(hover_params(&uri, 1, 8), &state, |request| {
            seen = Some(request);
            Ok(HoverReply::Page(markdown("docs")))
        })
        .unwrap()
        .unwrap();

        let HoverContents::Markup(markup) = hover.contents else {
            panic!("Expected markup contents");
        };
        assert_eq!(markup, markdown("docs"));

        let request = seen.unwrap();
        assert_eq!(request.callee, "utils::head");
        assert_eq!(request.topic, HelpTopic {
            name: String::from("head"),
            written_package: Some(String::from("utils")),
            resolved_packages: Vec::new(),
        });
        assert_eq!(u32::from(request.range.start()), 14);
        assert_eq!(u32::from(request.range.end()), 18);

        let path = uri.to_document_path().unwrap();
        let file = state.open_file(&path).unwrap().file();
        assert_eq!(request.file, file);
    }

    #[test]
    fn test_hover_request_carries_callee_as_written() {
        let cases = [
            ("stats:::AIC.default()", 9, "stats:::AIC.default"),
            ("`my f`(1)", 1, "`my f`"),
            ("pkg::`f`", 6, "pkg::`f`"),
        ];
        for (contents, character, expected) in cases {
            let (state, uri) = open(contents);
            let mut seen = None;
            handle_hover(hover_params(&uri, 0, character), &state, |request| {
                seen = Some(request);
                Ok(HoverReply::Decline)
            })
            .unwrap();
            assert_eq!(seen.unwrap().callee, expected);
        }
    }

    #[test]
    fn test_hover_bare_call_after_library_carries_resolved_package() {
        let (mut state, uri) = open("library(pkg)\nfoo(1)\n");
        install_pkg_with_foo(&mut state);

        let mut seen = None;
        handle_hover(hover_params(&uri, 1, 1), &state, |request| {
            seen = Some(request);
            Ok(HoverReply::Decline)
        })
        .unwrap();

        let request = seen.unwrap();
        assert_eq!(request.topic.name, "foo");
        assert_eq!(request.topic.packages().collect::<Vec<_>>(), vec!["pkg"]);
        assert_eq!(
            target_packages(&state, &request.lookup),
            Some(vec![String::from("pkg")])
        );
        assert_eq!(consulted_packages(&state, &request.lookup), vec!["pkg"]);
    }

    #[test]
    fn test_hover_script_function_has_no_documentation_target() {
        let (state, uri) = open("f <- function(a) NULL\nf(1)\n");

        let mut seen = None;
        handle_hover(hover_params(&uri, 1, 0), &state, |request| {
            seen = Some(request);
            Ok(HoverReply::Decline)
        })
        .unwrap();

        assert_eq!(target_packages(&state, &seen.unwrap().lookup), None);
    }

    #[test]
    fn test_hover_without_documentation_is_static_signature() {
        let contents = "f <- function(a, b = 1) NULL\nf(1)\n";
        let hover = hover_at(contents, 1, 0, |_| Ok(HoverReply::Decline));
        assert_eq!(hover_markup(hover), Some(r_code("f(a, b = 1)")));

        let hover = hover_at(contents, 1, 0, |_| Err(anyhow::anyhow!("No session")));
        assert_eq!(hover_markup(hover), Some(r_code("f(a, b = 1)")));
    }

    #[test]
    fn test_hover_function_definition_hands_topic_to_documentation() {
        let (state, uri) = open("f <- function(a, b = 1) NULL\n");

        let mut seen = None;
        let hover = handle_hover(hover_params(&uri, 0, 0), &state, |request| {
            seen = Some(request);
            Ok(HoverReply::Decline)
        })
        .unwrap();
        assert_eq!(hover_markup(hover), Some(r_code("f(a, b = 1)")));

        let request = seen.unwrap();
        assert_eq!(request.callee, "f");
        assert_eq!(request.topic.name, "f");
        assert_eq!(target_packages(&state, &request.lookup), None);
    }

    #[test]
    fn test_hover_static_signature_drops_comments_in_defaults() {
        let contents = "f <- function(x = list(a = 1, # note\n  b = 2), y = 3) NULL\nf(1)\n";
        let hover = hover_at(contents, 2, 0, |_| Ok(HoverReply::Decline));
        assert_eq!(
            hover_markup(hover),
            Some(r_code("f(x = list(a = 1, b = 2), y = 3)"))
        );
    }

    #[test]
    fn test_hover_package_function_without_documentation_is_static_signature() {
        let (mut state, uri) = open("library(pkg)\nfoo(1)\npkg::foo\n");
        install_pkg_with_foo(&mut state);

        let hover = handle_hover(hover_params(&uri, 1, 1), &state, |_| {
            Ok(HoverReply::Decline)
        })
        .unwrap();
        assert_eq!(hover_markup(hover), Some(r_code("foo(x, y = 1)")));

        let hover = handle_hover(hover_params(&uri, 1, 1), &state, |_| {
            Err(anyhow::anyhow!("No session"))
        })
        .unwrap();
        assert_eq!(hover_markup(hover), Some(r_code("foo(x, y = 1)")));

        let hover = handle_hover(hover_params(&uri, 2, 6), &state, |_| {
            Ok(HoverReply::Decline)
        })
        .unwrap();
        assert_eq!(hover_markup(hover), Some(r_code("pkg::foo(x, y = 1)")));
    }

    #[test]
    fn test_hover_page_replaces_static_signature() {
        let hover = hover_at("f <- function(a) NULL\nf(1)\n", 1, 0, |_| {
            Ok(HoverReply::Page(markdown("docs")))
        });
        assert_eq!(hover_markup(hover), Some(markdown("docs")));
    }

    #[test]
    fn test_hover_parameters_replace_static_signature() {
        let hover = hover_at("f <- function(a) NULL\nf(1)\n", 1, 0, |_| {
            Ok(HoverReply::Parameters(vec![
                DocumentedParameter {
                    name: String::from("x"),
                    label: String::from("x"),
                    documentation: Some(markdown("The x")),
                },
                DocumentedParameter {
                    name: String::from("y"),
                    label: String::from("y = 2"),
                    documentation: None,
                },
            ]))
        });
        assert_eq!(hover_markup(hover), Some(r_code("f(x, y = 2)")));
    }

    #[test]
    fn test_hover_parameters_for_undescribed_callee() {
        let hover = hover_at("pkg::g", 0, 6, |_| {
            Ok(HoverReply::Parameters(vec![DocumentedParameter {
                name: String::from("x"),
                label: String::from("x"),
                documentation: None,
            }]))
        });
        assert_eq!(hover_markup(hover), Some(r_code("pkg::g(x)")));
    }

    #[test]
    fn test_hover_empty_parameters_is_zero_argument_signature() {
        let hover = hover_at("f <- function(a) NULL\nf(1)\n", 1, 0, |_| {
            Ok(HoverReply::Parameters(Vec::new()))
        });
        assert_eq!(hover_markup(hover), Some(r_code("f()")));
    }

    #[test]
    fn test_hover_non_function_definition_without_documentation_is_none() {
        let hover = hover_at("g <- function(x) NULL\nf <- g\nf(1)\n", 2, 0, |_| {
            Ok(HoverReply::Decline)
        });
        assert_eq!(hover, None);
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
    fn test_hover_past_end_of_document_skips_documentation() {
        let hover = hover_at("f()", 3, 0, |_| {
            panic!("Expected no documentation request");
        });
        assert_eq!(hover, None);
    }

    #[test]
    fn test_hover_past_end_of_line_skips_documentation() {
        // Column 3 is past the end of line 0. Unchecked, it would land after
        // `f` in line 1.
        let hover = hover_at("x\nf()", 0, 3, |_| {
            panic!("Expected no documentation request");
        });
        assert_eq!(hover, None);
    }

    #[test]
    fn test_hover_huge_column_skips_documentation() {
        // Unchecked, `u32::MAX` overflows while adding the column to the
        // start of an ASCII line past the first, and while converting the
        // column to an offset on a line with a wide character.
        for (contents, line) in [("\nf()", 1), ("f # \u{1F600}\n(1)", 0)] {
            let hover = hover_at(contents, line, u32::MAX, |_| {
                panic!("Expected no documentation request");
            });
            assert_eq!(hover, None);
        }
    }

    #[test]
    fn test_request_offset_excludes_crlf_terminator() {
        // Column 7 lies between `\r` and `\n`, past the end of the line.
        let (state, uri) = open("mean()\r\n42");
        let offset = |character| {
            request_offset(&uri, Position::new(0, character), &state)
                .unwrap()
                .map(|(_, offset)| u32::from(offset))
        };
        assert_eq!(offset(6), Some(6));
        assert_eq!(offset(7), None);
    }

    #[test]
    fn test_hover_inside_a_character_skips_documentation() {
        // UTF-16 column 5 is between the two code units of the emoji.
        let hover = hover_at("f # \u{1F600}\n(1)", 0, 5, |_| {
            panic!("Expected no documentation request");
        });
        assert_eq!(hover, None);
    }

    #[test]
    fn test_hover_undescribed_callee_documentation_error_is_none() {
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
        assert_eq!(label_offsets(&help), vec![[2, 3], [5, 6]]);
        assert_eq!(help.active_parameter, Some(1));
        assert_eq!(help.signatures[0].active_parameter, Some(1));
        assert_eq!(documentation(&help), vec![None, None]);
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
    fn test_signature_help_parameters_replace_static_help() {
        let mut seen = None;
        // `y` names no static formal, so only matching against the supplied
        // parameters makes `y` active.
        let help = signature_help_at("f <- function(a, b) NULL\nf(1, y = )", 1, 9, |request| {
            seen = Some(request);
            Ok(SignatureHelpReply::Parameters(vec![
                DocumentedParameter {
                    name: String::from("x"),
                    label: String::from("x"),
                    documentation: Some(markdown("The x")),
                },
                DocumentedParameter {
                    name: String::from("y"),
                    label: String::from("y = 2"),
                    documentation: None,
                },
            ]))
        })
        .unwrap();

        assert_eq!(signature_label(&help), "f(x, y = 2)");
        assert_eq!(label_offsets(&help), vec![[2, 3], [5, 10]]);
        assert_eq!(documentation(&help), vec![Some(markdown("The x")), None]);
        assert_eq!(help.active_parameter, Some(1));

        let request = seen.unwrap();
        assert_eq!(request.callee, "f");
        assert_eq!(
            request.topic,
            Some(HelpTopic {
                name: String::from("f"),
                written_package: None,
                resolved_packages: Vec::new(),
            })
        );
    }

    #[test]
    fn test_signature_help_parameters_for_undescribed_callee() {
        let help = signature_help_at("g()", 0, 2, |_| {
            Ok(SignatureHelpReply::Parameters(vec![DocumentedParameter {
                name: String::from("x"),
                label: String::from("x"),
                documentation: None,
            }]))
        })
        .unwrap();

        assert_eq!(signature_label(&help), "g(x)");
    }

    #[test]
    fn test_signature_help_describe_documents_static_parameters() {
        let mut seen = None;
        let help = signature_help_at("f <- function(a, b) NULL\nf(b = )", 1, 6, |request| {
            seen = Some(request);
            Ok(SignatureHelpReply::Describe(HashMap::from([
                (String::from("b"), markdown("The b")),
                (String::from("z"), markdown("The z")),
            ])))
        })
        .unwrap();

        assert_eq!(signature_label(&help), "f(a, b)");
        assert_eq!(label_offsets(&help), vec![[2, 3], [5, 6]]);
        assert_eq!(documentation(&help), vec![None, Some(markdown("The b"))]);
        assert_eq!(help.active_parameter, Some(1));
        assert_eq!(seen.unwrap().callee, "f");
    }

    #[test]
    fn test_signature_help_describe_undescribed_callee_is_none() {
        let help = signature_help_at("g()", 0, 2, |_| {
            Ok(SignatureHelpReply::Describe(HashMap::from([(
                String::from("x"),
                markdown("The x"),
            )])))
        });
        assert_eq!(help, None);
    }

    #[test]
    fn test_signature_help_undescribed_callee_declined_is_none() {
        // `g` has no static definition, so there is no fallback signature.
        let help = signature_help_at("g()", 0, 2, |_| Ok(SignatureHelpReply::Decline));
        assert_eq!(help, None);
    }

    #[test]
    fn test_signature_help_past_last_parameter() {
        let help = signature_help_at("f <- function(a, b) NULL\nf(1, 2, )", 1, 8, |_| {
            Ok(SignatureHelpReply::Decline)
        })
        .unwrap();
        assert_eq!(help.active_parameter, Some(3));
        assert_eq!(help.signatures[0].active_parameter, Some(3));
    }

    #[test]
    fn test_signature_help_outside_call_skips_documentation() {
        let help = signature_help_at("f()", 0, 3, |_| {
            panic!("Expected no documentation request");
        });
        assert_eq!(help, None);
    }

    #[test]
    fn test_signature_help_past_end_of_document_skips_documentation() {
        let help = signature_help_at("f()", 3, 0, |_| {
            panic!("Expected no documentation request");
        });
        assert_eq!(help, None);
    }

    #[test]
    fn test_signature_help_past_end_of_line_skips_documentation() {
        // Column 4 is past the end of line 0. Unchecked, it would land inside
        // the parentheses of `f()` in line 1.
        let help = signature_help_at("x\nf()", 0, 4, |_| {
            panic!("Expected no documentation request");
        });
        assert_eq!(help, None);
    }

    #[test]
    fn test_signature_help_label_offsets_are_utf16() {
        // UTF-16 counts U+1F600 as two code units and U+00E9 as one, rather
        // than four and two bytes. The cursor after `, ` is at UTF-16 column 9.
        let help = signature_help_at(
            "`f😀` <- function(é, b) NULL\n`f😀`(1, )",
            1,
            9,
            |_| Ok(SignatureHelpReply::Decline),
        )
        .unwrap();

        assert_eq!(signature_label(&help), "`f😀`(é, b)");
        assert_eq!(label_offsets(&help), vec![[6, 7], [9, 10]]);
        assert_eq!(help.active_parameter, Some(1));
    }

    #[test]
    fn test_signature_help_bare_call_after_library_carries_resolved_package() {
        let (mut state, uri) = open("library(pkg)\nfoo()\n");
        install_pkg_with_foo(&mut state);

        let mut seen = None;
        let help = handle_signature_help(signature_help_params(&uri, 1, 4), &state, |request| {
            seen = Some(request);
            Ok(SignatureHelpReply::Decline)
        })
        .unwrap()
        .unwrap();

        assert_eq!(signature_label(&help), "foo(x, y = 1)");
        let request = seen.unwrap();
        let topic = request.topic.unwrap();
        assert_eq!(topic.name, "foo");
        assert_eq!(topic.packages().collect::<Vec<_>>(), vec!["pkg"]);
        assert_eq!(
            target_packages(&state, &request.lookup),
            Some(vec![String::from("pkg")])
        );
        assert_eq!(consulted_packages(&state, &request.lookup), vec!["pkg"]);
    }

    #[test]
    fn test_signature_help_script_function_has_no_documentation_target() {
        let (state, uri) = open("f <- function(a) NULL\nf()\n");

        let mut seen = None;
        handle_signature_help(signature_help_params(&uri, 1, 2), &state, |request| {
            seen = Some(request);
            Ok(SignatureHelpReply::Decline)
        })
        .unwrap();

        assert_eq!(target_packages(&state, &seen.unwrap().lookup), None);
    }
}
