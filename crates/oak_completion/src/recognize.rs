//! Recognizes a [CompletionContext] from the syntax around a cursor.
//!
//! All rules about which completions apply at a position live here, so the
//! code that builds items reads the context and never the syntax tree.

use std::cell::Cell;

use aether_syntax::AnyRExpression;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RExtractExpression;
use aether_syntax::RNamespaceExpression;
use aether_syntax::RSubset;
use aether_syntax::RSubset2;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::syntax_ext::delimiters_contain;
use oak_core::syntax_ext::is_name_token;
use oak_core::syntax_ext::last_token_before;
use oak_core::syntax_ext::touches;
use oak_db::Db;
use oak_db::File;
use oak_db::NamespaceVisibility;
use oak_ide::ArgumentPosition;
use oak_ide::CallSite;
use oak_ide::ResolvedCall;
use oak_ide::call_site;
use oak_ide::enclosing_call;

use crate::context::CompletionContext;
use crate::context::ContextKind;
use crate::context::CursorFacts;
use crate::context::ExtractOperator;
use crate::context::GeneralContext;
use crate::context::PipeSite;
use crate::context::StringContext;
use crate::context::StringSite;
use crate::context::StringToken;
use crate::context::SubsetOperator;
use crate::context::SubsetSite;
use crate::context::TypedText;
use crate::enclosing_call::any_pending;
use crate::name_usage::PrefersBareName;
use crate::name_usage::Qualified;
use crate::name_usage::name_usage;
use crate::name_usage::no_name;
use crate::syntax::innermost_container;
use crate::syntax::newline_before;
use crate::syntax::selector_name;

/// Recognizes the completion context at `offset` in `file`. `trigger` is the
/// character that triggered the request, if any.
///
/// Where the completed expression would supply an argument directly,
/// recognition looks up the callee to decide whether to insert a function's
/// name or a call ([`NameUsage::reference`](crate::NameUsage::reference)).
///
/// Returns `None` where nothing should be completed: in a comment that isn't
/// roxygen, after a lone `:` (usually the start of `::`), in the package name
/// of `pkg::name`, after `pkg::` and same-line whitespace, and after `$` or `@`
/// without an object.
pub fn recognize(
    db: &dyn Db,
    file: File,
    offset: TextSize,
    trigger: Option<char>,
) -> Option<CompletionContext> {
    recognize_with_call(db, file, offset, trigger).map(|(context, _)| context)
}

/// Like [`recognize()`], with the call whose callee recognition looked up, if
/// any, so that a caller that goes on to build items doesn't look it up again.
pub(crate) fn recognize_with_call(
    db: &dyn Db,
    file: File,
    offset: TextSize,
    trigger: Option<char>,
) -> Option<(CompletionContext, Option<ResolvedCall<'_>>)> {
    let root = file.syntax_tree(db);
    let resolved = Cell::new(None);
    let pipe_pending = Cell::new(false);
    let mut context = recognize_in(&root, offset, trigger, &|call| {
        let Some(site) = call_site(call, offset) else {
            return false;
        };
        let call_lookup = site.resolve(db, file);
        let insertion = call_lookup.active_argument_insertion(call, offset);
        resolved.set(Some(call_lookup));
        pipe_pending.set(insertion.pipe_pending);
        insertion.prefers_bare_name
    })?;
    let resolved = resolved.into_inner();
    context.callee_unsettled = pipe_pending.get() ||
        resolved
            .as_ref()
            .is_some_and(|call| any_pending(db, call.packages()));
    Some((context, resolved))
}

fn recognize_in(
    root: &RSyntaxNode,
    offset: TextSize,
    trigger: Option<char>,
    prefers_bare_name: PrefersBareName,
) -> Option<CompletionContext> {
    if offset > root.text_range_with_trivia().end() {
        return None;
    }

    // Comments come first because Air stores them as trivia, which the token
    // walk below skips. In `f <- 1 # comm|ent`, the last token before the
    // cursor is the `1`.
    if let Some(comment) = comment_at(root, offset) {
        return comment_context(&comment, offset);
    }

    let Some(last) = last_token_before(root, offset) else {
        return Some(general_context(
            None,
            root.first_token().as_ref(),
            None,
            offset,
            prefers_bare_name,
        ));
    };

    // Strings claim the cursor even without static items, so `x["|"]`
    // cannot fall through to file paths or general names.
    if let Some(token) = string_token(&last, offset) {
        return Some(string_context(&last, token, offset, trigger));
    }

    match last.kind() {
        RSyntaxKind::COLON2 | RSyntaxKind::COLON3 => {
            return namespace_after_operator(&last, offset, prefers_bare_name);
        },
        RSyntaxKind::DOLLAR | RSyntaxKind::AT => {
            let extract = last.parent().and_then(RExtractExpression::cast)?;
            return extract_context(&extract, None, &last, offset, prefers_bare_name);
        },
        RSyntaxKind::COLON if offset == last.text_trimmed_range().end() => return None,
        _ => {},
    }

    // Typed text only comes from a name that starts before the cursor. R
    // continues an expression on the next line after `$`, after an operator
    // or inside brackets, so in `foo$|` followed by a line `y <- 1`, Air
    // parses `foo$y <- 1`, and `y` must not become the typed text.
    let name = (is_name_token(&last) && touches(&last, offset)).then(|| last.clone());

    if let Some(name) = &name {
        if let Some(namespace) = namespace_of_name(name) {
            return namespace_context(&namespace, Some(name), offset, prefers_bare_name);
        }
        if let Some(extract) = extract_of_member(name) {
            return extract_context(&extract, Some(name), &last, offset, prefers_bare_name);
        }
    }

    Some(general_context(
        Some(&last),
        last.next_token().as_ref(),
        name.as_ref(),
        offset,
        prefers_bare_name,
    ))
}

struct Comment {
    text: String,
    range: TextRange,
}

/// Finds comment trivia from just after its `#` through its end. A comment
/// on its own line is leading trivia of the next token or EOF. A comment
/// after code is trailing trivia of the previous token.
fn comment_at(root: &RSyntaxNode, offset: TextSize) -> Option<Comment> {
    root.token_at_offset(offset)
        .flat_map(|token| {
            let leading = token.leading_trivia().pieces();
            let trailing = token.trailing_trivia().pieces();
            leading.chain(trailing).collect::<Vec<_>>()
        })
        .find(|piece| {
            let range = piece.text_range();
            piece.is_comments() && range.start() < offset && offset <= range.end()
        })
        .map(|piece| Comment {
            text: piece.text().to_string(),
            range: piece.text_range(),
        })
}

fn comment_context(comment: &Comment, offset: TextSize) -> Option<CompletionContext> {
    if !comment.text.starts_with("#'") {
        return None;
    }

    let before = comment
        .text
        .get(..usize::from(offset - comment.range.start()))
        .unwrap_or_default();
    let before = before.get(2..).unwrap_or_default();

    let word_start = before
        .char_indices()
        .rev()
        .find(|(_, char)| char.is_whitespace())
        .map_or(0, |(index, char)| index + char.len_utf8());
    let word = &before[word_start..];

    let typed = word.strip_prefix('@').map(|tag| TypedText {
        range: TextRange::new(offset - TextSize::of(tag), offset),
        text: tag.to_string(),
        name: tag.to_string(),
    });

    Some(CompletionContext {
        callee_unsettled: false,
        kind: ContextKind::Roxygen {
            typed_tag: typed.as_ref().map(|typed| typed.text.clone()),
        },
        cursor: CursorFacts {
            offset,
            typed,
            name: no_name(offset),
        },
    })
}

/// The string literal the cursor is in, when `last` is one. A closed string
/// contains the cursor strictly within its token range. At `""|` the cursor
/// is after the string. An unclosed string is one `ERROR_TOKEN` running to
/// the end of the file (`consume_string()` in Air's lexer), whose kind
/// doesn't say which delimiter opened it, so its first characters do.
fn string_token(last: &RSyntaxToken, offset: TextSize) -> Option<StringToken> {
    let range = last.text_trimmed_range();
    let text = last.text_trimmed();

    let closed = match last.kind() {
        RSyntaxKind::R_DOUBLE_QUOTED_STRING_LITERAL |
        RSyntaxKind::R_SINGLE_QUOTED_STRING_LITERAL |
        RSyntaxKind::R_RAW_STRING_LITERAL => true,
        RSyntaxKind::ERROR_TOKEN if opens_string(text) => false,
        _ => return None,
    };

    let inside = if closed {
        offset < range.end()
    } else {
        offset <= range.end()
    };
    if !inside {
        return None;
    }

    let prefix = text.get(..usize::from(offset - range.start()))?;

    Some(StringToken {
        range,
        prefix: prefix.to_string(),
        closed,
    })
}

fn opens_string(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some('"' | '\'') => true,
        Some('r' | 'R') => matches!(chars.next(), Some('"' | '\'')),
        _ => false,
    }
}

fn string_context(
    last: &RSyntaxToken,
    token: StringToken,
    offset: TextSize,
    trigger: Option<char>,
) -> CompletionContext {
    let site = match string_subset_object(last) {
        Some(object) => StringSite::Subset { object },
        None => StringSite::Other {
            call: call_site_around(last, offset),
        },
    };

    CompletionContext {
        callee_unsettled: false,
        kind: ContextKind::String(StringContext {
            token,
            site,
            trigger,
        }),
        cursor: CursorFacts {
            offset,
            typed: None,
            name: no_name(offset),
        },
    }
}

/// The object of a string that names an element, as `x` in `x["|"]` or
/// `x[c("a", "|")]`. Strings in other calls, as in `x[match(y, "|")]`, may
/// be anything, so they aren't names. The object must be a plain name, so
/// that a session evaluating it to list its names never runs a call such as
/// `f()` in `f()["|"]`. Evaluating a name can still have side effects, by
/// forcing a promise or calling an active binding.
fn string_subset_object(string: &RSyntaxToken) -> Option<String> {
    let value = string.parent()?;
    let mut arguments = arguments_of_value(&value)?;

    if arguments.kind() == RSyntaxKind::R_CALL_ARGUMENTS {
        let call = RCall::cast(arguments.parent()?)?;
        let callee = call.function().ok()?;
        if callee.syntax().kind() != RSyntaxKind::R_IDENTIFIER ||
            callee.syntax().text_trimmed() != "c"
        {
            return None;
        }
        arguments = arguments_of_value(call.syntax())?;
    }

    let object = subset_object(&arguments)?;
    if object.syntax().kind() != RSyntaxKind::R_IDENTIFIER {
        return None;
    }
    Some(object.syntax().text_trimmed().to_string())
}

/// The arguments node (`R_CALL_ARGUMENTS`, `R_SUBSET_ARGUMENTS` or
/// `R_SUBSET2_ARGUMENTS`) of which `value` is an argument's value.
/// Parentheses pass their value through, as in `x[("a")]`.
fn arguments_of_value(value: &RSyntaxNode) -> Option<RSyntaxNode> {
    let mut value = value.clone();
    while let Some(parent) = value.parent() &&
        parent.kind() == RSyntaxKind::R_PARENTHESIZED_EXPRESSION
    {
        value = parent;
    }

    let argument = value.parent()?;
    if argument.kind() != RSyntaxKind::R_ARGUMENT {
        return None;
    }
    let list = argument.parent()?;
    if list.kind() != RSyntaxKind::R_ARGUMENT_LIST {
        return None;
    }
    list.parent()
}

/// The object `x` of `x[` or `x[[`, given the subset's arguments node.
fn subset_object(arguments: &RSyntaxNode) -> Option<AnyRExpression> {
    let subset = arguments.parent()?;
    match arguments.kind() {
        RSyntaxKind::R_SUBSET_ARGUMENTS => RSubset::cast(subset)?.function().ok(),
        RSyntaxKind::R_SUBSET2_ARGUMENTS => RSubset2::cast(subset)?.function().ok(),
        _ => None,
    }
}

/// After `pkg::` or `pkg:::`, completion requires the cursor to touch the
/// operator. Whitespace on the same line suppresses completion. Air ends
/// `pkg::` at a newline, so the next line starts a new statement.
fn namespace_after_operator(
    operator: &RSyntaxToken,
    offset: TextSize,
    prefers_bare_name: PrefersBareName,
) -> Option<CompletionContext> {
    if offset != operator.text_trimmed_range().end() {
        if newline_before(operator, offset) {
            return Some(general_context(
                Some(operator),
                operator.next_token().as_ref(),
                None,
                offset,
                prefers_bare_name,
            ));
        }
        return None;
    }

    let namespace = operator.parent().and_then(RNamespaceExpression::cast)?;
    namespace_context(&namespace, None, offset, prefers_bare_name)
}

/// The namespace expression whose package or name is `name`, or which an
/// unclosed backquoted `name` follows, as in ``utils::`hea``. Air ends
/// `pkg::` at a newline, so a name on the next line doesn't follow it.
fn namespace_of_name(name: &RSyntaxToken) -> Option<RNamespaceExpression> {
    if let Some(namespace) = name
        .parent()
        .and_then(|parent| parent.parent())
        .and_then(RNamespaceExpression::cast)
    {
        return Some(namespace);
    }

    let operator = operator_before_unclosed_name(name)?;
    if newline_before(&operator, name.text_trimmed_range().start()) {
        return None;
    }
    operator.parent().and_then(RNamespaceExpression::cast)
}

/// The operator before `name` when `name` is an unclosed backquoted name
/// after `$`, `@`, `::` or `:::`, as in ``foo$`ba``.
///
/// Air lexes an unclosed backquoted name as an `ERROR_TOKEN` running to the
/// end of the file. That token can't be the right side of the operator, so
/// Air ends the extraction or namespace expression at the operator, with its
/// right side missing, and puts the name in a bogus expression after it.
/// The name then has no ancestor naming the construct it completes.
fn operator_before_unclosed_name(name: &RSyntaxToken) -> Option<RSyntaxToken> {
    if name.kind() != RSyntaxKind::ERROR_TOKEN {
        return None;
    }
    let operator = name.prev_token()?;
    let is_operator = matches!(
        operator.kind(),
        RSyntaxKind::DOLLAR | RSyntaxKind::AT | RSyntaxKind::COLON2 | RSyntaxKind::COLON3
    );
    is_operator.then_some(operator)
}

/// `name` is the typed name in `pkg::name`, if any. A cursor in the package
/// name completes nothing.
fn namespace_context(
    namespace: &RNamespaceExpression,
    name: Option<&RSyntaxToken>,
    offset: TextSize,
    prefers_bare_name: PrefersBareName,
) -> Option<CompletionContext> {
    let package = namespace.left().ok()?;
    let operator = namespace.operator().ok()?;

    if name.is_some_and(|name| {
        name.text_trimmed_range().end() <= operator.text_trimmed_range().start()
    }) {
        return None;
    }

    let visibility = match operator.kind() {
        RSyntaxKind::COLON3 => NamespaceVisibility::Internal,
        _ => NamespaceVisibility::Exported,
    };

    Some(CompletionContext {
        callee_unsettled: false,
        kind: ContextKind::Namespace {
            package: selector_name(&package),
            visibility,
        },
        cursor: CursorFacts {
            offset,
            typed: name.map(|name| typed_text(name, offset)),
            name: name_usage(
                name,
                Some(&Qualified::namespace(namespace)),
                None,
                None,
                offset,
                prefers_bare_name,
            ),
        },
    })
}

/// The extraction whose member is `name`, as `bar` in `foo$bar`, or which an
/// unclosed backquoted `name` follows, as in ``foo$`ba``. R reads on across
/// lines after `$`, so a name on the next line follows it too.
fn extract_of_member(name: &RSyntaxToken) -> Option<RExtractExpression> {
    let member = name.parent()?;
    if let Some(extract) = member.parent().and_then(RExtractExpression::cast) {
        let is_member = extract.right().is_ok_and(|right| right.syntax() == &member);
        return is_member.then_some(extract);
    }

    let operator = operator_before_unclosed_name(name)?;
    operator.parent().and_then(RExtractExpression::cast)
}

/// `name` is the typed member in `foo$name`, if any. A call around the
/// extraction is recorded for a custom completion callback, which a session
/// may apply instead of listing the members.
fn extract_context(
    extract: &RExtractExpression,
    name: Option<&RSyntaxToken>,
    last: &RSyntaxToken,
    offset: TextSize,
    prefers_bare_name: PrefersBareName,
) -> Option<CompletionContext> {
    let object = extract.left().ok()?;
    let operator_token = extract.operator().ok()?;
    let operator = match operator_token.kind() {
        RSyntaxKind::AT => ExtractOperator::At,
        _ => ExtractOperator::Dollar,
    };

    // The usage is that of the whole extraction when the member is typed,
    // starts at the cursor (`foo$|bar()`), or is missing, since the
    // extraction is then what is called or passed (`foo$|()`,
    // `debug(foo$|)`). A member further on isn't the name being completed:
    // in `foo$| bar()`, or in `foo$|` followed by a line `y()`, which Air
    // parses as `foo$y()` because R reads on across lines after `$`. The
    // usage is then that of the empty position after the operator, whose
    // edit range contains the cursor.
    let member_follows = name.is_some() ||
        match extract.right() {
            Ok(right) => right.syntax().text_trimmed_range().start() == offset,
            Err(_) => true,
        };
    let qualified = member_follows.then(|| Qualified::extract(extract));

    Some(CompletionContext {
        callee_unsettled: false,
        kind: ContextKind::Extract {
            object: object.syntax().text_trimmed().to_string(),
            operator,
            call: call_site_around(last, offset),
        },
        cursor: CursorFacts {
            offset,
            typed: name.map(|name| typed_text(name, offset)),
            name: name_usage(
                name,
                qualified.as_ref(),
                Some(last),
                None,
                offset,
                prefers_bare_name,
            ),
        },
    })
}

/// `last` is the last token before the cursor, `None` at the start of the
/// file, `next` the token after it, and `name` the name being typed, if any.
fn general_context(
    last: Option<&RSyntaxToken>,
    next: Option<&RSyntaxToken>,
    name: Option<&RSyntaxToken>,
    offset: TextSize,
    prefers_bare_name: PrefersBareName,
) -> CompletionContext {
    let cursor = CursorFacts {
        offset,
        typed: name.map(|name| typed_text(name, offset)),
        name: name_usage(name, None, last, next, offset, prefers_bare_name),
    };

    let Some(last) = last else {
        return CompletionContext {
            callee_unsettled: false,
            kind: ContextKind::General(GeneralContext {
                call: None,
                subset: None,
                pipe: None,
                names: true,
            }),
            cursor,
        };
    };

    let call = enclosing_call(last, offset);
    let pipe = call.as_ref().and_then(pipe_site);
    let call = call.and_then(|call| call_site(&call, offset));
    let subset = enclosing_subset(last, offset);
    let names = names_apply(last, name, call.as_ref(), offset);

    CompletionContext {
        callee_unsettled: false,
        kind: ContextKind::General(GeneralContext {
            call,
            subset,
            pipe,
            names,
        }),
        cursor,
    }
}

fn call_site_around(last: &RSyntaxToken, offset: TextSize) -> Option<CallSite> {
    enclosing_call(last, offset).and_then(|call| call_site(&call, offset))
}

fn typed_text(name: &RSyntaxToken, offset: TextSize) -> TypedText {
    let range = TextRange::new(name.text_trimmed_range().start(), offset);
    let text = name
        .text_trimmed()
        .get(..usize::from(range.len()))
        .unwrap_or_default();

    // The closing backquote is typed only when the cursor follows it, as in
    // `` `my fun`| ``.
    let name = match text.strip_prefix('`') {
        Some(quoted) => quoted.strip_suffix('`').unwrap_or(quoted),
        None => text,
    };

    TypedText {
        range,
        text: text.to_string(),
        name: name.to_string(),
    }
}

/// Whether a name can go at the cursor. `last` is the last token before the
/// cursor and `name` the name being typed, if any.
fn names_apply(
    last: &RSyntaxToken,
    name: Option<&RSyntaxToken>,
    call: Option<&CallSite>,
    offset: TextSize,
) -> bool {
    let container = innermost_container(last, offset).map(|node| node.kind());

    // A parameter name, as in `function(x|` or `function(x, |`, which no
    // name in scope can complete. A default value after `=` can be anything.
    if container == Some(RSyntaxKind::R_PARAMETERS) {
        let before = match name {
            Some(name) => name.prev_token(),
            None => Some(last.clone()),
        };
        if before.is_some_and(|token| starts_parameter(&token)) {
            return false;
        }
    }

    if name.is_some() {
        return true;
    }

    // At an empty argument only the call's formals apply, as in `f(|)` or
    // `f(x, |)`.
    if container == Some(RSyntaxKind::R_CALL_ARGUMENTS) &&
        call.is_some_and(|call| call.position == ArgumentPosition::Name)
    {
        return false;
    }

    if expects_operand(last) {
        return true;
    }

    // A newline after a complete expression ends the statement, so a new one
    // can start, except inside parentheses or brackets, where R reads on
    // across lines.
    newline_before(last, offset) &&
        matches!(
            container,
            None | Some(RSyntaxKind::R_ROOT | RSyntaxKind::R_BRACED_STATEMENTS)
        )
}

/// Whether `token` is the `(` or a `,` of a parameter list, after which a
/// parameter name follows.
fn starts_parameter(token: &RSyntaxToken) -> bool {
    let Some(parent) = token.parent() else {
        return false;
    };
    match token.kind() {
        RSyntaxKind::L_PAREN => parent.kind() == RSyntaxKind::R_PARAMETERS,
        RSyntaxKind::COMMA => parent.kind() == RSyntaxKind::R_PARAMETER_LIST,
        _ => false,
    }
}

/// Whether an expression can start right after `token`, including after an
/// operator, an opening delimiter, a comma or semicolon, a keyword that takes an
/// expression, or the `)` that ends a function's parameters or the condition
/// of `if`, `for` or `while`, which a body follows.
fn expects_operand(token: &RSyntaxToken) -> bool {
    match token.kind() {
        RSyntaxKind::R_PAREN => token.parent().is_some_and(|parent| {
            matches!(
                parent.kind(),
                RSyntaxKind::R_PARAMETERS |
                    RSyntaxKind::R_IF_STATEMENT |
                    RSyntaxKind::R_FOR_STATEMENT |
                    RSyntaxKind::R_WHILE_STATEMENT
            )
        }),
        // `\` takes parameters, not an expression.
        RSyntaxKind::R_BRACK |
        RSyntaxKind::R_BRACK2 |
        RSyntaxKind::R_CURLY |
        RSyntaxKind::DOTS |
        RSyntaxKind::BACKSLASH => false,
        RSyntaxKind::IN_KW |
        RSyntaxKind::ELSE_KW |
        RSyntaxKind::REPEAT_KW |
        RSyntaxKind::SPECIAL => true,
        kind => kind.is_punct(),
    }
}

/// The `x[` or `x[[` whose brackets contain the cursor, within the innermost
/// braces around it.
fn enclosing_subset(last: &RSyntaxToken, offset: TextSize) -> Option<SubsetSite> {
    for node in last.parent()?.ancestors() {
        let operator = match node.kind() {
            RSyntaxKind::R_BRACED_STATEMENTS if delimiters_contain(&node, offset) => return None,
            RSyntaxKind::R_SUBSET_ARGUMENTS => SubsetOperator::Single,
            RSyntaxKind::R_SUBSET2_ARGUMENTS => SubsetOperator::Double,
            _ => continue,
        };
        if !delimiters_contain(&node, offset) {
            continue;
        }
        let object = subset_object(&node)?;
        return Some(SubsetSite {
            object: object.syntax().text_trimmed().to_string(),
            operator,
        });
    }
    None
}

/// The innermost pipe chain whose right side holds `call`, as in
/// `x |> foo() %>% bar(|)` or `x |> foo(bar(|))`. Pipes are
/// left-associative, so the chain's root is the leftmost operand below the
/// pipe whose right operand holds `call`.
fn pipe_site(call: &RCall) -> Option<PipeSite> {
    let mut operand = call.syntax().clone();
    let pipe = loop {
        let parent = operand.parent()?;
        if let Some(pipe) = as_pipe(&parent) &&
            pipe.right().is_ok_and(|right| right.syntax() == &operand)
        {
            break pipe;
        }
        operand = parent;
    };
    let call_receives_root = &operand == call.syntax();

    let mut root = pipe.left().ok()?;
    while let Some(pipe) = as_pipe(root.syntax()) {
        root = pipe.left().ok()?;
    }

    Some(PipeSite {
        root: root.syntax().text_trimmed().to_string(),
        call_receives_root,
    })
}

/// `node` as a native `|>` or magrittr `%>%` pipe. Other `%op%` operators
/// aren't pipes.
fn as_pipe(node: &RSyntaxNode) -> Option<RBinaryExpression> {
    let binary = RBinaryExpression::cast(node.clone())?;
    let operator = binary.operator().ok()?;
    let is_pipe = match operator.kind() {
        RSyntaxKind::PIPE => true,
        RSyntaxKind::SPECIAL => operator.text_trimmed() == "%>%",
        _ => false,
    };
    is_pipe.then_some(binary)
}
