//! Static signature help and shared label construction for static and
//! host-supplied parameters.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::syntax_ext::last_token_before;
use oak_db::Db;
use oak_db::File;
use oak_db::Formal;

use crate::call_site;
use crate::callee_help;
use crate::enclosing_call;
use crate::pipe_stage::resolve_stage;
use crate::CallSite;
use crate::CalleeHelp;
use crate::CalleeLookup;
use crate::DocumentationLookup;

/// A recognized call, its help topic, and any statically resolved parameters.
/// Does not evaluate R code.
#[derive(Debug, Clone, PartialEq)]
pub struct StaticSignatureHelp {
    /// The call as written, with the callee's help topic
    /// ([`CallSite::topic`]) and the placement of its pipe input
    /// ([`CallSite::pipe`]). For a recognized `%>%` stage, Oak accounts for
    /// the `.` only if lookup identifies magrittr's operator and every
    /// consulted package has settled.
    ///
    /// [`CallSite::active_formal()`] can match the arguments against either
    /// the static parameters or parameters supplied by a host.
    pub call: CallSite,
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
    let mut call = call_site(&call_node, offset)?;
    if let Some(stage) = resolve_stage(db, file, &call_node, None) {
        call.pipe = stage.pipe;
    }

    let CalleeHelp {
        callee,
        documentation,
    } = callee_help(db, file, call.callee_range);

    Some(StaticSignatureHelp {
        call,
        parameters: static_parameters(&callee),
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
        text.push_str(&Formal::truncate_label(label));
        parameters.push(TextRange::new(start, TextSize::of(text.as_str())));
    }

    text.push(')');
    SignatureLabel { text, parameters }
}

// Use source text rather than evaluating defaults. `Formal::default` is a
// one-line display approximation, not R's deparsed representation.
fn static_parameter_label(formal: &Formal) -> String {
    let Some(default) = &formal.default else {
        return formal.name.clone();
    };
    format!("{} = {default}", formal.name)
}
