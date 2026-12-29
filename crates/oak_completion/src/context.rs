use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::NamespaceVisibility;
use oak_ide::CallSite;
use oak_ide::PipePlacement;

use crate::name_usage::NameUsage;

/// The completion kind and cursor facts used to build an answer.
///
/// Holds owned text, ranges and flags rather than syntax nodes, so retaining
/// it does not keep the parse tree alive. A host with an R session can also
/// use these fields to build session requests, including the object of
/// `foo$` and the callee and dispatch argument of `f(|)`.
///
/// Text comes in two forms. Names compared with other names, the package of
/// `pkg::`, argument names, [NameUsage::text] and [TypedText::name], have
/// their backquotes or quotes removed, so `` `utils`::| `` names the package
/// `utils`. Text a session evaluates, such as objects, callees and the pipe
/// root, and [TypedText::text], keep their source text.
#[derive(Clone, Debug, PartialEq)]
pub struct CompletionContext {
    pub kind: ContextKind,
    pub cursor: CursorFacts,
    /// Whether a package consulted to determine [NameUsage::reference] has
    /// outstanding work ([oak_db::Package::is_pending()]). Recognition can
    /// consult packages for both the enclosing callee and its `%>%` operator.
    /// Either lookup can change whether completion inserts a name or a call,
    /// so the answer sets [RetryReasons::packages_unsettled].
    ///
    /// [RetryReasons::packages_unsettled]: crate::RetryReasons::packages_unsettled
    pub callee_unsettled: bool,
}

/// The completion kind selected by recognition. Each kind selects its own
/// item sources, so session-only positions suppress unrelated static items.
#[derive(Clone, Debug, PartialEq)]
pub enum ContextKind {
    /// In a roxygen comment. `typed_tag` is the tag typed after `@`, as `par`
    /// in `#' @par|`, and `None` when the word at the cursor isn't a tag, as
    /// in `#' @param x|`.
    Roxygen { typed_tag: Option<String> },

    /// Inside a string literal, closed or not.
    String(StringContext),

    /// After `pkg::` or `pkg:::`, or in the name that follows.
    Namespace {
        /// The package name without backquotes or quotes, as `utils` in
        /// `` `utils`::| ``.
        package: String,
        visibility: NamespaceVisibility,
    },

    /// After `$` or `@`, or in the member name that follows. Only a session
    /// can list the members of `object`, but the kind still claims the cursor
    /// so that keywords and names in scope don't appear there.
    Extract {
        object: String,
        operator: ExtractOperator,
        /// The call whose argument holds the extraction, as in
        /// `Sys.getenv(foo$|)`, for a custom completion callback.
        call: Option<CallSite>,
    },

    /// Names and keywords, with any enclosing call, subset or pipe.
    General(GeneralContext),
}

#[derive(Clone, Debug, PartialEq)]
pub struct StringContext {
    pub token: StringToken,
    pub site: StringSite,
    /// The character that triggered the request, if any. Inside a string the
    /// trigger characters are ordinary text, so a triggered request answers
    /// nothing (posit-dev/positron#1884).
    pub trigger: Option<char>,
}

/// What the string at the cursor is for.
#[derive(Clone, Debug, PartialEq)]
pub enum StringSite {
    /// A name of `object` in `x["|"]` or `x[c("a", "|")]`. Only a session can
    /// list them, and the string is not a file path.
    Subset { object: String },
    /// A string eligible for file paths or a custom completion callback for
    /// `call`.
    Other { call: Option<CallSite> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct StringToken {
    /// The literal, from its opening delimiter to its closing delimiter or,
    /// when unclosed, to the end of the file.
    pub range: TextRange,
    /// The literal's text from its opening delimiter up to the cursor.
    pub prefix: String,
    /// Whether the literal has its closing delimiter.
    pub closed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GeneralContext {
    /// The call whose parentheses contain the cursor, within the innermost
    /// braces around it.
    pub call: Option<CallSite>,
    /// The `x[` or `x[[` whose brackets contain the cursor, within the
    /// innermost braces around it.
    pub subset: Option<SubsetSite>,
    /// The pipe whose right side holds `call`, as in `df |> f(|)` or
    /// `df |> f(g(|))`.
    pub pipe: Option<PipeSite>,
    /// Whether a name can go at the cursor, so that names in scope, keywords
    /// and the search path apply. False at an empty argument of a call, where
    /// only the call's formals answer, at a parameter name in `function(`,
    /// and after a complete expression on the same line, as in `f()|`.
    pub names: bool,
}

impl GeneralContext {
    /// The object a session can use for S3 dispatch when completing `call`'s
    /// formals. Oak uses the first argument in the call after accounting for
    /// the pipe, unless that argument has a name or no value.
    ///
    /// - In `df |> f(x)`, the first argument is `df`. After other stages, as in
    ///   `df |> g() |> f(x)`, it is `g(df)`, but the pipe root stands for it,
    ///   so that the session doesn't run `g()`.
    /// - In `df |> f(x, data = _)`, R builds `f(x, data = df)`, so the first
    ///   argument is `x`.
    /// - When Oak can't place the input of `|>`, there is no dispatch object.
    /// - The input of `%>%` counts as the first argument.
    ///
    /// Oak doesn't match arguments to the generic's formals. For example,
    /// with `f <- function(x, y) UseMethod("f")`, R dispatches on the argument
    /// matched to `x`. In `f(x = df)`, R uses `df` and Oak gives no hint.
    /// In `f(df, x = 2)`, R uses `2` and Oak suggests `df`.
    pub fn dispatch(&self) -> Dispatch<'_> {
        let Some(call) = &self.call else {
            return Dispatch::None;
        };
        match (call.pipe, &self.pipe) {
            (PipePlacement::Unplaced, _) => return Dispatch::None,
            // `call.pipe` is `None` for `%>%` too.
            (PipePlacement::None | PipePlacement::Prepended, Some(pipe))
                if pipe.call_receives_root =>
            {
                return Dispatch::PipeRoot(&pipe.root);
            },
            _ => {},
        }
        match call.dispatch_argument() {
            Some(argument) => Dispatch::FirstArgument(argument),
            None => Dispatch::None,
        }
    }
}

/// The innermost pipe chain whose right side holds the cursor's call, with
/// `|>` or `%>%`. In `a |> f(b |> g(|))`, the call `g` is in `b`'s chain.
#[derive(Clone, Debug, PartialEq)]
pub struct PipeSite {
    /// Text of the chain's root, as `df` in `df |> f() |> g(|)`, which a
    /// session evaluates. Its names apply anywhere in the right side,
    /// including inside a nested call, as `x` in `df |> filter(is.na(x|))`,
    /// since functions such as `dplyr::filter()` evaluate their arguments
    /// among the root's columns.
    pub root: String,
    /// Whether the call is the pipe's right operand, as `f` in `df |> f(|)`.
    /// False for a call nested in the right operand, as `g` in
    /// `df |> f(g(obj, |))`, which receives nothing from the pipe.
    ///
    /// This doesn't say which argument the input becomes: `f` is also the
    /// right operand in `df |> f(obj, data = _)`. [`CallSite::pipe`] gives the
    /// placement, and [`GeneralContext::dispatch()`] combines the two.
    pub call_receives_root: bool,
}

/// What [GeneralContext::dispatch()] dispatches on, each as source text a
/// session evaluates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Dispatch<'a> {
    /// The pipe root, which a session may evaluate once for both dispatch
    /// and the root's names.
    PipeRoot(&'a str),
    /// The first argument written in the call, given without a name.
    FirstArgument(&'a str),
    /// No dispatch object. Use the callee's own formals.
    None,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SubsetSite {
    pub object: String,
    pub operator: SubsetOperator,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SubsetOperator {
    /// `x[`
    Single,
    /// `x[[`
    Double,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ExtractOperator {
    /// `$`
    Dollar,
    /// `@`
    At,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CursorFacts {
    pub offset: TextSize,
    /// The text typed so far, which the client filters items by. `None` when
    /// the cursor follows no name.
    pub typed: Option<TypedText>,
    /// How the name at the cursor is used, for building function items.
    pub name: NameUsage,
}

impl CursorFacts {
    /// The typed name without backquotes, which sources match against names.
    /// Empty when the cursor follows no name.
    pub fn typed_name(&self) -> &str {
        match &self.typed {
            Some(typed) => &typed.name,
            None => "",
        }
    }

    /// Whether the typed name starts with `.`, allowing dot-prefixed visible
    /// and workspace names to be offered.
    pub fn dot_prefixed(&self) -> bool {
        self.typed_name().starts_with('.')
    }
}

/// Text from the start of a name up to the cursor, as `mea` in `mea|n`. Text
/// after the cursor is excluded. The opening backquote of ``foo$`ba|`` is
/// included in `text` because the client filters against source text in
/// `range`.
#[derive(Clone, Debug, PartialEq)]
pub struct TypedText {
    pub range: TextRange,
    pub text: String,
    /// `text` without the backquotes of a backquoted name, as `my f` in
    /// `` `my f| `` or `` `my f|un` ``, for matching against names, which
    /// have no backquotes.
    pub name: String,
}
