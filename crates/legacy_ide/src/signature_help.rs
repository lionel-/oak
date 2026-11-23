//
// signature_help.rs
//
// Copyright (C) 2022-2026 Posit Software, PBC. All rights reserved.
//
//

use aether_lsp_utils::proto::PositionEncoding;
use oak_db::Db;
use oak_db::File;
use oak_db::Formal;
use tower_lsp_server::ls_types::Documentation;
use tower_lsp_server::ls_types::ParameterInformation;
use tower_lsp_server::ls_types::ParameterLabel;
use tower_lsp_server::ls_types::Position;
use tower_lsp_server::ls_types::SignatureHelp;
use tower_lsp_server::ls_types::SignatureInformation;
use tree_sitter::Node;

use crate::call_arguments::active_parameter;
use crate::call_arguments::call_at;
use crate::call_arguments::describe_callee;
use crate::call_arguments::CallArguments;
use crate::call_arguments::CallAt;
use crate::db::LegacyDb;
use crate::document_context::DocumentContext;
use crate::traits::node::NodeExt;
use crate::treesitter::NodeTypeExt;

/// Signature help from the static pass, which runs on the main loop without R.
pub struct StaticSignatureHelp {
    /// Built from the callee's static description, without parameter
    /// documentation. `None` when oak can't describe the callee.
    pub help: Option<SignatureHelp>,
    pub request: SignatureHelpRequest,
}

/// Owned input for the session pass, which evaluates the callee. It contains
/// no database handle that an escaping R error could leak.
#[derive(Debug)]
pub struct SignatureHelpRequest {
    pub arguments: CallArguments,
    /// Help page for the parameter documentation. `None` when the callee
    /// text names no topic.
    pub topic: Option<HelpTopic>,
}

#[derive(Debug, Clone)]
pub struct HelpTopic {
    /// Function name, `f` in `pkg::f`.
    pub name: String,
    /// Package of `pkg::f`, `None` for a bare name.
    pub package: Option<String>,
}

/// Recognizes the call around the cursor, answers from the callee's static
/// description, and builds the request for the session pass. `None` outside a
/// call's parentheses.
///
/// Doesn't call R, so it can run while R is busy.
pub fn static_signature_help(
    db: &dyn LegacyDb,
    file: File,
    position: Position,
    encoding: PositionEncoding,
) -> anyhow::Result<Option<StaticSignatureHelp>> {
    let Some(context) = DocumentContext::from_position(db, file, position, encoding, None)? else {
        return Ok(None);
    };
    static_signature_help_in(&context, db, file)
}

fn static_signature_help_in(
    context: &DocumentContext,
    db: &dyn Db,
    file: File,
) -> anyhow::Result<Option<StaticSignatureHelp>> {
    let Some(CallAt { callee, arguments }) = call_at(context)? else {
        return Ok(None);
    };

    let help = describe_callee(db, file, &callee)?
        .description
        .map(|description| {
            let parameters = description
                .formals
                .iter()
                .map(|formal| SignatureParameter {
                    name: formal.name.clone(),
                    label: static_argument_label(formal),
                    documentation: None,
                })
                .collect();
            signature_help(&arguments, parameters)
        });

    let topic = help_topic(&callee, context.contents);
    let request = SignatureHelpRequest { arguments, topic };

    Ok(Some(StaticSignatureHelp { help, request }))
}

/// `None` when the callee text doesn't name a topic, such as an incomplete
/// `utils::`. The session pass then answers without parameter documentation
/// rather than discarding the static help.
fn help_topic(callee: &Node, contents: &str) -> Option<HelpTopic> {
    if !callee.is_namespace_operator() {
        let name = callee.node_to_string(contents).ok()?;
        return Some(HelpTopic {
            name,
            package: None,
        });
    }

    let package = callee.child_by_field_name("lhs")?;
    let package = package.node_to_string(contents).ok()?;

    let name = callee.child_by_field_name("rhs")?;
    let name = name.node_to_string(contents).ok()?;

    Some(HelpTopic {
        name,
        package: Some(package),
    })
}

// Flatten multiline defaults for display without evaluating or deparsing them.
// This is a source-text approximation, not an R-normalized expression.
fn static_argument_label(formal: &Formal) -> String {
    let Some(default) = &formal.default else {
        return argument_label_truncate(formal.name.clone());
    };

    let default: Vec<&str> = default
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    argument_label_truncate(format!("{} = {}", formal.name, default.join(" ")))
}

pub struct SignatureParameter {
    pub name: String,
    pub label: String,
    pub documentation: Option<Documentation>,
}

// Both passes use the same label offsets and argument-matching rules.
pub fn signature_help(
    arguments: &CallArguments,
    parameters: Vec<SignatureParameter>,
) -> SignatureHelp {
    // The signature label. We generate this as we walk through the
    // parameters, so we can more easily record offsets.
    let mut label = String::new();
    label.push_str(arguments.callee.as_str());
    label.push('(');

    let mut names = Vec::with_capacity(parameters.len());
    let mut information = Vec::with_capacity(parameters.len());

    for (index, parameter) in parameters.into_iter().enumerate() {
        if index > 0 {
            label.push_str(", ");
        }

        // Compute signature offsets.
        let start = label.len() as u32;
        let end = start + parameter.label.len() as u32;

        // Add the argument label to the overall label.
        label.push_str(parameter.label.as_str());

        names.push(parameter.name);
        information.push(ParameterInformation {
            label: ParameterLabel::LabelOffsets([start, end]),
            documentation: parameter.documentation,
        });
    }

    // Add a closing parenthesis.
    label.push(')');

    // NOTE: It seems like the frontend still tries to highlight the first
    // parameter when the offset is set to none, so here we just force it to
    // match no available argument.
    let offset = active_parameter(arguments, &names).unwrap_or(names.len() + 1);
    let offset = Some(u32::try_from(offset).unwrap_or_default());

    let signature = SignatureInformation {
        label,
        documentation: None,
        parameters: Some(information),
        active_parameter: offset,
    };

    SignatureHelp {
        signatures: vec![signature],
        active_signature: None,
        active_parameter: offset,
    }
}

pub fn argument_label_truncate(x: String) -> String {
    // Max of 200 Unicode Scalar Values seems reasonable to prevent any argument from
    // overwhelming the pop up
    const MAX_CHARS: usize = 200;

    // Safer than `x.truncate()` which would panic if we are between `char` boundaries
    match x.char_indices().nth(MAX_CHARS) {
        None => x,
        Some((idx, _)) => {
            let mut x = x[..idx].to_string();
            x.push_str("...");
            x
        },
    }
}

#[cfg(test)]
mod tests {
    use aether_lsp_utils::proto::PositionEncoding;
    use tower_lsp_server::ls_types::Position;
    use tower_lsp_server::ls_types::SignatureHelp;

    use crate::document_context::DocumentFixture;
    use crate::fixtures::point_from_cursor;
    use crate::signature_help::static_signature_help;
    use crate::signature_help::StaticSignatureHelp;

    fn static_signature_help_at_cursor(code: &str) -> Option<StaticSignatureHelp> {
        let (text, point) = point_from_cursor(code);
        let doc = DocumentFixture::new(&text);
        let position = Position::new(point.row as u32, point.column as u32);
        static_signature_help(doc.db(), doc.file(), position, PositionEncoding::Utf8).unwrap()
    }

    fn label(help: &SignatureHelp) -> &str {
        help.signatures[0].label.as_str()
    }

    #[test]
    fn test_no_signature_help_outside_parentheses() {
        assert!(static_signature_help_at_cursor("library@()").is_none());
        assert!(static_signature_help_at_cursor("library()@").is_none());
    }

    #[test]
    fn test_no_signature_help_past_end_of_document() {
        // A stale position from before the buffer shrank to one line
        let doc = DocumentFixture::new("f()");
        let help = static_signature_help(
            doc.db(),
            doc.file(),
            Position::new(1, 0),
            PositionEncoding::Utf8,
        );
        assert!(help.unwrap().is_none());
    }

    #[test]
    fn test_static_signature_help_argument_defaults() {
        let code = r#"
fn <- function(
  x,
  ...,
  by = NULL,
  value = 2.5,
  string = "foo",
  keep = c("yes", "no", "maybe"),
  length = c(2L, 3L),
  call = identity(x),
  lst = list(1, 2)
) { }
fn(@)
"#;
        let help = static_signature_help_at_cursor(code).unwrap().help.unwrap();
        assert_eq!(
            label(&help),
            r#"fn(x, ..., by = NULL, value = 2.5, string = "foo", keep = c("yes", "no", "maybe"), length = c(2L, 3L), call = identity(x), lst = list(1, 2))"#
        );
    }

    #[test]
    fn test_static_signature_help_defaults_are_source_text() {
        // Session labels normalize quotes and numbers. Static labels retain
        // their source spelling.
        let code = "fn <- function(chr = 'a', num = 1e3, f = function(x) {\n  x\n}) NULL\nfn(@)";
        let help = static_signature_help_at_cursor(code).unwrap().help.unwrap();
        assert_eq!(
            label(&help),
            "fn(chr = 'a', num = 1e3, f = function(x) { x })"
        );

        let parameters = help.signatures[0].parameters.as_ref().unwrap();
        assert!(parameters
            .iter()
            .all(|parameter| parameter.documentation.is_none()));
    }

    #[test]
    fn test_static_signature_help_active_parameter() {
        for (code, expected) in ACTIVE_PARAMETER_CASES {
            let code = format!("ark_sig <- function(a, b, c, d) NULL\n{code}");
            let help = static_signature_help_at_cursor(&code)
                .unwrap()
                .help
                .unwrap();

            assert_eq!(label(&help), "ark_sig(a, b, c, d)");
            assert_eq!(
                (code.as_str(), help.active_parameter),
                (code.as_str(), Some(expected))
            );
            assert_eq!(
                (code.as_str(), help.signatures[0].active_parameter),
                (code.as_str(), Some(expected))
            );
        }
    }

    // With four formals, 5 is the out-of-range index used to prevent the
    // frontend from highlighting a parameter when none matches.
    const ACTIVE_PARAMETER_CASES: [(&str, u32); 6] = [
        ("ark_sig(@)", 0),
        ("ark_sig(1, @)", 1),
        ("ark_sig(c = 1, @)", 0),
        ("ark_sig(b = 1, 2, @)", 2),
        ("ark_sig(1, c = @)", 2),
        ("ark_sig(1, 2, 3, 4, @)", 5),
    ];
}
