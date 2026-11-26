//! Static signature help and shared label construction for static and
//! host-supplied parameters.

use std::borrow::Cow;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::syntax_ext::last_token_before;
use oak_db::Db;
use oak_db::File;
use oak_db::Formal;

use crate::call_site;
use crate::enclosing_call;
use crate::help_topic::static_callee;
use crate::help_topic::StaticCallee;
use crate::CallSite;
use crate::CalleeLookup;
use crate::DocumentationLookup;
use crate::HelpTopic;

/// A recognized call, its help topic, and any statically resolved parameters.
/// Does not evaluate R code.
#[derive(Debug, Clone, PartialEq)]
pub struct StaticSignatureHelp {
    /// The call as written. [`CallSite::active_formal()`] can match its
    /// arguments against either the static parameters or parameters
    /// supplied by a host.
    pub call: CallSite,
    /// The callee's help topic, with the package
    /// [`documentation_target()`](crate::documentation_target()) finds for
    /// it. `None` when the callee names no topic, such as `obj$f` or an
    /// incomplete `utils::`.
    pub topic: Option<HelpTopic>,
    /// The callee's formals from
    /// [`callee_description()`](crate::callee_description()), in order.
    /// `None` when static analysis can't describe the callee.
    pub parameters: Option<Vec<SignatureParameter>>,
    /// Documentation candidates and consulted installed packages. See
    /// [`documentation_target()`](crate::documentation_target()) for lookup rules.
    pub documentation: DocumentationLookup,
}

/// A parameter as signature help displays it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureParameter {
    /// The formal's name, used by [`CallSite::active_formal()`] for argument
    /// matching and as the key for parameter documentation.
    pub name: String,
    /// The parameter's text in the signature, `name` or `name = default`.
    /// [`signature_label()`] truncates it.
    pub label: String,
}

/// A signature's display text with the position of each parameter in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureLabel {
    /// `callee(param1, param2)`.
    pub text: String,
    /// Byte range of each parameter's label within `text`, in parameter
    /// order. A host converts them to its position encoding.
    pub parameters: Vec<TextRange>,
}

/// Recognizes the call whose parentheses contain `offset` and describes its
/// callee statically. `None` outside a call's parentheses, and for an offset
/// past the end of the file. Returns a call even when its parameters cannot
/// be resolved, so a host can supply them.
pub fn static_signature_help(
    db: &dyn Db,
    file: File,
    offset: TextSize,
) -> Option<StaticSignatureHelp> {
    let root = file.syntax_tree(db);
    if offset > root.text_range_with_trivia().end() {
        return None;
    }

    let last = last_token_before(&root, offset)?;
    let call_node = enclosing_call(&last, offset)?;
    let call = call_site(&call_node, offset)?;
    let function = call_node.function().ok()?;

    let StaticCallee {
        topic,
        parameters,
        documentation,
    } = static_callee(db, file, &function);

    Some(StaticSignatureHelp {
        call,
        topic: topic.map(|(topic, _range)| topic),
        parameters,
        documentation,
    })
}

pub(crate) fn static_parameters(callee: &CalleeLookup) -> Option<Vec<SignatureParameter>> {
    let description = callee.description.as_ref()?;
    let parameters = description
        .formals
        .iter()
        .map(|formal| SignatureParameter {
            name: formal.name.clone(),
            label: static_parameter_label(formal),
        })
        .collect();
    Some(parameters)
}

/// Builds `callee(label1, label2)` with a byte range for each parameter.
/// Truncates each label after 200 characters and appends `...` so a long
/// default does not overwhelm the popup.
pub fn signature_label<'a>(
    callee: &str,
    labels: impl IntoIterator<Item = &'a str>,
) -> SignatureLabel {
    let mut text = String::from(callee);
    text.push('(');

    let mut parameters = Vec::new();
    for (index, label) in labels.into_iter().enumerate() {
        if index > 0 {
            text.push_str(", ");
        }
        let start = TextSize::of(text.as_str());
        text.push_str(truncate_label(label).as_ref());
        parameters.push(TextRange::new(start, TextSize::of(text.as_str())));
    }

    text.push(')');
    SignatureLabel { text, parameters }
}

// Use source text rather than evaluating defaults. Joining trimmed lines
// is a display approximation, not R's deparsed representation.
fn static_parameter_label(formal: &Formal) -> String {
    let Some(default) = &formal.default else {
        return formal.name.clone();
    };

    let default: Vec<&str> = default
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    format!("{} = {}", formal.name, default.join(" "))
}

fn truncate_label(label: &str) -> Cow<'_, str> {
    const MAX_CHARS: usize = 200;

    match label.char_indices().nth(MAX_CHARS) {
        None => label.into(),
        Some((index, _)) => format!("{}...", &label[..index]).into(),
    }
}
