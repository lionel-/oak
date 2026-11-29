//! Literal aliases of an Rd file.

/// The literal `\alias{}` entries at the top level of an Rd file, in file
/// order, with surrounding whitespace removed.
///
/// The scan follows the brace counting of R's Rd parser closely enough to
/// tell which aliases are at the top level:
///
/// - Rd comments (`%` to the end of the line) are skipped, and the escapes
///   `\%`, `\{`, `\}` and `\\` don't count as comments or braces. Inside an
///   alias, the backslash of these escapes is removed.
///
/// - In R-like arguments, such as `\examples{}`, `\usage{}` and `\code{}`,
///   braces inside R strings don't count, and quotes inside R comments don't
///   start strings. Raw strings such as `r"(...)"` or `R'--[...]--'` are
///   skipped whole: as in R, their text has no Rd comments, escapes or
///   macros. In verbatim arguments, such as `\dontrun{}` and
///   `\preformatted{}`, macros aren't recognized.
///
/// - Lines starting with `#ifdef` or `#ifndef` open a conditional that ends
///   at a line starting with `#endif`. Aliases inside it aren't top-level.
///   Unlike R, a directive inside a multi-line R string is text.
///
/// Aliases nested in another macro, such as `\if{}`, and aliases produced by
/// macro expansion or `\Sexpr` are not reported. Aliases that aren't valid
/// UTF-8 are skipped, whatever the encoding of the rest of the file.
pub fn aliases(contents: &[u8]) -> Vec<String> {
    let mut aliases = Vec::new();
    // The root group is never popped.
    let mut groups = vec![Group::new(Mode::Latex)];
    let mut i = 0;

    while i < contents.len() {
        let top_level = groups.len() == 1 && groups[0].braces == 0;
        let Some(group) = groups.last_mut() else {
            break;
        };
        let byte = contents[i];
        let next = contents.get(i + 1).copied();

        if let Some(quote) = group.quote {
            match byte {
                b'%' => i = skip_comment(contents, i),
                b'\\' => match next {
                    Some(b'%') => i += 2,
                    Some(b'\\') => i += escaped_backslash_len(contents, i, quote),
                    Some(next) if next == quote => i += 2,
                    // R's lexer reads `\link` and `\var` as macros inside
                    // strings. The string resumes after their arguments.
                    Some(b'l' | b'v') => i = open_macro(contents, i, &mut groups),
                    _ => i += 1,
                },
                _ => {
                    if byte == quote {
                        group.quote = None;
                    }
                    i += 1;
                },
            }
            continue;
        }

        if group.r_comment {
            match byte {
                b'\n' => group.r_comment = false,
                b'\\' if next.is_some_and(is_escaped) => i += 1,
                b'{' => group.braces += 1,
                b'}' => close_brace(&mut groups),
                _ => {},
            }
            i += 1;
            continue;
        }

        let line_start = i == 0 || contents[i - 1] == b'\n';
        if line_start && byte == b'#' {
            if let Some(directive) = conditional_directive(&contents[i..]) {
                match directive {
                    Directive::Open => {
                        let mode = group.mode;
                        groups.push(Group {
                            conditional: true,
                            ..Group::new(mode)
                        });
                    },
                    Directive::Close => {
                        if groups.last().is_some_and(|group| group.conditional) {
                            groups.pop();
                        }
                    },
                }
                i = skip_line(contents, i);
                continue;
            }
        }

        match byte {
            b'%' => i = skip_comment(contents, i),
            b'\\' => match next {
                Some(next) if is_escaped(next) => i += 2,
                Some(next) if next.is_ascii_alphabetic() && group.mode != Mode::Verbatim => {
                    if top_level && is_alias_macro(&contents[i..]) {
                        let (alias, next) = alias_argument(contents, i + ALIAS.len() + 1);
                        push_alias(&mut aliases, alias);
                        i = next;
                    } else {
                        i = open_macro(contents, i, &mut groups);
                    }
                },
                _ => i += 1,
            },
            b'{' => {
                group.braces += 1;
                i += 1;
            },
            b'}' => {
                close_brace(&mut groups);
                i += 1;
            },
            b'#' if group.mode == Mode::R => {
                group.r_comment = true;
                i += 1;
            },
            b'"' | b'\'' | b'`' if group.mode == Mode::R => match raw_string_end(contents, i) {
                Some(end) => i = end,
                None => {
                    group.quote = Some(byte);
                    i += 1;
                },
            },
            _ => i += 1,
        }
    }

    aliases
}

/// How R's Rd parser reads the text of a macro argument.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Latex,
    R,
    Verbatim,
}

/// A macro argument or `#ifdef` conditional being read.
struct Group {
    mode: Mode,
    /// Bare braces opened inside the group and not yet closed.
    braces: usize,
    /// Opened by `#ifdef` or `#ifndef` rather than by a brace.
    conditional: bool,
    /// The quote character of an open R string.
    quote: Option<u8>,
    /// Inside an R comment, which ends at the end of the line.
    r_comment: bool,
}

impl Group {
    fn new(mode: Mode) -> Self {
        Self {
            mode,
            braces: 0,
            conditional: false,
            quote: None,
            r_comment: false,
        }
    }
}

/// The mode of the first argument of the macro `name`. Later arguments are
/// read in the mode of the enclosing text, which only matters for the second
/// argument of a verbatim macro such as `\href{}{}`.
fn argument_mode(name: &[u8]) -> Mode {
    match name {
        b"code" | b"dontdiff" | b"dontshow" | b"donttest" | b"examples" | b"Sexpr" |
        b"special" | b"testonly" | b"usage" => Mode::R,
        b"alias" | b"deqn" | b"dontrun" | b"env" | b"eqn" | b"figure" | b"href" | b"kbd" |
        b"name" | b"newcommand" | b"option" | b"out" | b"preformatted" | b"Rdversion" |
        b"renewcommand" | b"samp" | b"synopsis" | b"url" | b"verb" => Mode::Verbatim,
        _ => Mode::Latex,
    }
}

/// Read the macro starting with the backslash at `start`. If an opening brace
/// follows its name, after optional `[options]`, push a group for that
/// argument. Returns the index after what was read.
fn open_macro(contents: &[u8], start: usize, groups: &mut Vec<Group>) -> usize {
    let name_start = start + 1;
    let name_end = contents[name_start..]
        .iter()
        .position(|byte| !byte.is_ascii_alphanumeric())
        .map_or(contents.len(), |offset| name_start + offset);
    let name = &contents[name_start..name_end];

    let mut brace = name_end;
    if contents.get(brace) == Some(&b'[') {
        if let Some(offset) = contents[brace..].iter().position(|&byte| byte == b']') {
            brace += offset + 1;
        }
    }
    if contents.get(brace) != Some(&b'{') {
        return name_end;
    }
    groups.push(Group::new(argument_mode(name)));
    brace + 1
}

/// Close a bare brace of the current group, or the group itself. Closing the
/// root group is a syntax error that R reports, and is ignored here.
fn close_brace(groups: &mut Vec<Group>) {
    let len = groups.len();
    let Some(group) = groups.last_mut() else {
        return;
    };
    if group.braces > 0 {
        group.braces -= 1;
    } else if len > 1 {
        groups.pop();
    }
}

/// The length of an Rd-escaped backslash (`\\`) at `start` inside an R string
/// quoted with `quote`, including what it escapes in R. As in R's lexer, it
/// escapes a following quote, or a following escaped backslash. In the
/// latter case the four backslashes leave a following quote unescaped.
fn escaped_backslash_len(contents: &[u8], start: usize, quote: u8) -> usize {
    match (contents.get(start + 2), contents.get(start + 3)) {
        (Some(b'\\'), Some(&next)) if next == quote || next == b'\\' => 4,
        (Some(&next), _) if next == quote => 3,
        _ => 2,
    }
}

/// The index after the R raw string whose opening quote is at `quote`, or
/// `None` when that quote doesn't open one. As in R's Rd parser, a double or
/// single quote opens a raw string when it follows `r` or `R`, even inside a longer name,
/// and precedes optional dashes and an opening bracket. An unterminated raw
/// string extends to the end of the file.
fn raw_string_end(contents: &[u8], quote: usize) -> Option<usize> {
    if contents[quote] == b'`' || !matches!(contents.get(quote.checked_sub(1)?), Some(b'r' | b'R'))
    {
        return None;
    }
    let dashes = contents[quote + 1..]
        .iter()
        .take_while(|&&byte| byte == b'-')
        .count();
    let open = quote + 1 + dashes;
    let close = match contents.get(open)? {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        _ => return None,
    };

    let mut closing = vec![close];
    closing.resize(dashes + 1, b'-');
    closing.push(contents[quote]);
    let body = open + 1;
    let end = contents[body..]
        .windows(closing.len())
        .position(|window| window == closing)
        .map_or(contents.len(), |offset| body + offset + closing.len());
    Some(end)
}

enum Directive {
    Open,
    Close,
}

/// The conditional directive at the start of `line`, if any.
fn conditional_directive(line: &[u8]) -> Option<Directive> {
    let is_keyword = |keyword: &[u8]| {
        line.starts_with(keyword) &&
            !line
                .get(keyword.len())
                .is_some_and(|byte| byte.is_ascii_alphabetic())
    };
    if is_keyword(b"#ifdef") || is_keyword(b"#ifndef") {
        Some(Directive::Open)
    } else if is_keyword(b"#endif") {
        Some(Directive::Close)
    } else {
        None
    }
}

fn push_alias(aliases: &mut Vec<String>, alias: Vec<u8>) {
    let Ok(alias) = String::from_utf8(alias) else {
        return;
    };
    let alias = alias.trim();
    if !alias.is_empty() {
        aliases.push(alias.to_string());
    }
}

const ALIAS: &[u8] = b"\\alias";

fn is_escaped(byte: u8) -> bool {
    matches!(byte, b'%' | b'{' | b'}' | b'\\')
}

/// `\alias` immediately followed by its opening brace.
fn is_alias_macro(contents: &[u8]) -> bool {
    contents.starts_with(ALIAS) && contents.get(ALIAS.len()) == Some(&b'{')
}

/// Index after the comment starting at `start`, keeping the newline.
fn skip_comment(contents: &[u8], start: usize) -> usize {
    match contents[start..].iter().position(|&byte| byte == b'\n') {
        Some(offset) => start + offset,
        None => contents.len(),
    }
}

/// Index after the newline ending the line that contains `start`.
fn skip_line(contents: &[u8], start: usize) -> usize {
    match contents[start..].iter().position(|&byte| byte == b'\n') {
        Some(offset) => start + offset + 1,
        None => contents.len(),
    }
}

/// Read a verbatim argument starting after its opening brace. Returns the
/// unescaped text and the index after the closing brace. Balanced inner braces
/// are kept.
fn alias_argument(contents: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut text = Vec::new();
    let mut depth: usize = 1;
    let mut i = start;

    while i < contents.len() {
        let byte = contents[i];
        match byte {
            b'%' => {
                i = skip_comment(contents, i);
                continue;
            },
            b'\\' => {
                if let Some(&next) = contents.get(i + 1).filter(|&&next| is_escaped(next)) {
                    text.push(next);
                    i += 2;
                    continue;
                }
            },
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return (text, i + 1);
                }
            },
            _ => {},
        }
        text.push(byte);
        i += 1;
    }

    (text, i)
}

#[cfg(test)]
mod tests {
    use super::aliases;

    #[test]
    fn test_top_level_aliases_in_order() {
        let rd = b"\\name{foo}\n\\alias{foo}\n\\alias{ bar }\n\\title{Foo}\n";
        assert_eq!(aliases(rd), vec!["foo", "bar"]);
    }

    #[test]
    fn test_escapes_are_unescaped() {
        let rd = br"\alias{\%in\%}\alias{\{}\alias{\}}\alias{a\\b}\alias{[[<-.x}";
        assert_eq!(aliases(rd), vec!["%in%", "{", "}", r"a\b", "[[<-.x"]);
    }

    #[test]
    fn test_comments_are_skipped() {
        let rd =
            b"% \\alias{commented}\n\\alias{kept} % trailing \\alias{no}\n\\alias{a%comment\nb}\n";
        assert_eq!(aliases(rd), vec!["kept", "a\nb"]);
    }

    #[test]
    fn test_escaped_percent_does_not_start_comment() {
        let rd = b"\\title{50\\% off} \\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);
    }

    #[test]
    fn test_nested_aliases_are_skipped() {
        let rd = b"\\if{html}{\\alias{nested}}\n\\section{S}{\\alias{inner}}\n\\alias{top}\n";
        assert_eq!(aliases(rd), vec!["top"]);
    }

    #[test]
    fn test_escaped_braces_do_not_change_depth() {
        let rd = b"\\description{a \\{ b}\n\\alias{top}\n";
        assert_eq!(aliases(rd), vec!["top"]);
    }

    #[test]
    fn test_balanced_inner_braces_are_kept() {
        let rd = b"\\alias{a{b}c}\\alias{next}";
        assert_eq!(aliases(rd), vec!["a{b}c", "next"]);
    }

    #[test]
    fn test_escaped_backslash_before_alias_is_text() {
        let rd = b"\\description{x} \\\\alias{text}\n";
        assert_eq!(aliases(rd), Vec::<String>::new());
    }

    #[test]
    fn test_similar_macro_names_and_empty_aliases_are_skipped() {
        let rd = b"\\aliases{no}\\alias {no}\\alias{  }\\alias{yes}";
        assert_eq!(aliases(rd), vec!["yes"]);
    }

    #[test]
    fn test_unterminated_alias_keeps_text() {
        assert_eq!(aliases(b"\\alias{open"), vec!["open"]);
    }

    #[test]
    fn test_invalid_utf8_aliases_are_skipped() {
        let rd = b"\\description{Caf\xe9 au lait}\n\\alias{caf\xe9}\n\\alias{cafe}\n\\alias{\xc3\xa9t\xc3\xa9}\n";
        assert_eq!(aliases(rd), vec!["cafe", "\u{e9}t\u{e9}"]);
    }

    // The fixtures below match the aliases R 4.5.2's `tools::parse_Rd()`
    // reports for the same text.

    #[test]
    fn test_braces_in_r_strings_are_not_counted() {
        let rd = b"\\examples{\nx <- \"{\"\ny <- '}'\n`{` <- 1\n}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);

        let rd = b"\\usage{f(x = \"{\")}\n\\description{\\code{\"{\"} \\Sexpr[results=rd]{\"{\"}}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);

        let rd =
            b"\\examples{\n\\donttest{x <- \"{\"}\n\\dontshow{x <- \"{\"}\n}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);
    }

    #[test]
    fn test_quotes_outside_r_arguments_are_text() {
        let rd = b"\\description{\"{\"}}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);

        // R reports a syntax error here, and the alias stays nested.
        let rd = b"\\description{don't {}\n\\alias{after}\n";
        assert_eq!(aliases(rd), Vec::<String>::new());
    }

    #[test]
    fn test_escaped_quotes_in_r_strings() {
        // `\"` and `\\"` escape the quote, `\\\\"` leaves it unescaped.
        let rd = b"\\examples{\nx <- \"a\\\"{\"\ny <- \"a\\\\\" {\"\nz <- \"a\\\\\\\\\"\nw <- \"{\"\n}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);
    }

    #[test]
    fn test_rd_comments_apply_inside_r_strings() {
        let rd = b"\\examples{\nx <- \"%{\"\n\"\n}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);
    }

    #[test]
    fn test_r_comments_ignore_quotes_and_count_braces() {
        let rd = b"\\examples{\n# don't\nx <- 1\n}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);

        // `%` is text in an R comment.
        let rd = b"\\examples{\n# 50% {\n}\n}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);
    }

    #[test]
    fn test_link_inside_r_string_keeps_the_string_open() {
        let rd = b"\\examples{\nx <- \"\\link[pkg]{foo}{\"\n}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);
    }

    #[test]
    fn test_verbatim_arguments_count_quoted_braces() {
        let rd = b"\\examples{\n\\dontrun{\nx <- \"{\"\n}\n}\n}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);

        // `\code` isn't a macro inside `\preformatted`.
        let rd = b"\\description{\\preformatted{\\code{\"{\"}}}}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);
    }

    #[test]
    fn test_raw_strings_are_skipped_whole() {
        let after = |code: &str| {
            let rd = format!("\\examples{{\nx <- {code}\n}}\n\\alias{{after}}\n");
            aliases(rd.as_bytes())
        };
        assert_eq!(after(r#"r"(")""#), vec!["after"]);
        assert_eq!(after(r#"r"(})""#), vec!["after"]);
        assert_eq!(after(r#"r"-(")" {)-""#), vec!["after"]);
        assert_eq!(after(r#"R"{"}""#), vec!["after"]);
        assert_eq!(after(r#"r'[']'"#), vec!["after"]);
        assert_eq!(after(r#"xr"(")""#), vec!["after"]);
        // No Rd comments or macros inside.
        assert_eq!(after(r#"r"(%)""#), vec!["after"]);
        assert_eq!(after(r#"r"(\var{)""#), vec!["after"]);
        // Without an opening bracket, the quote starts an ordinary string.
        assert_eq!(after(r#"r"x{""#), vec!["after"]);
        assert_eq!(after("r`(`"), vec!["after"]);

        // An alias inside a raw string isn't top-level.
        let rd = b"\\examples{\nx <- r\"(\"\n}\n\\alias{hidden}\n)\"\n}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);
        assert_eq!(aliases(b"\\usage{f(r\"[{]\")}\n\\alias{after}\n"), vec![
            "after"
        ]);
    }

    #[test]
    fn test_conditional_aliases_are_skipped() {
        let rd = b"\\alias{a}\n#ifdef windows\n\\alias{win}\n#endif\n#ifndef unix\n#ifdef windows\n\\alias{nested}\n#endif\n\\alias{notunix}\n#endif\n\\alias{b}\n";
        assert_eq!(aliases(rd), vec!["a", "b"]);
    }

    #[test]
    fn test_conditionals_start_at_the_beginning_of_a_line() {
        let rd = b"\\name{x}\n #ifdef windows\n\\alias{win}\n #endif\n#ifdefx\n\\alias{b}\n";
        assert_eq!(aliases(rd), vec!["win", "b"]);

        let rd = b"\\name{x}\r\n#ifdef windows\r\n\\alias{w}\r\n#endif \\alias{same_line}\r\n\\alias{b}\r\n";
        assert_eq!(aliases(rd), vec!["b"]);
    }

    #[test]
    fn test_conditionals_inside_r_arguments() {
        let rd = b"\\examples{\n#ifdef windows\nx <- \"{\"\n#endif\n}\n\\alias{after}\n";
        assert_eq!(aliases(rd), vec!["after"]);
    }
}
