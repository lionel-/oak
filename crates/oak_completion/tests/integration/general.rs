use oak_completion::ArgumentsStatus;
use oak_completion::ContextKind;
use oak_completion::Dispatch;
use oak_completion::GeneralContext;
use oak_completion::Reference;
use oak_completion::SubsetOperator;
use oak_completion::SubsetSite;
use oak_ide::ArgumentPosition;
use oak_ide::CallSite;
use oak_ide::PipePlacement;

use crate::support::argument;
use crate::support::bare_topic;
use crate::support::context;
use crate::support::context_at;
use crate::support::general;
use crate::support::name;
use crate::support::no_name;
use crate::support::pipe;
use crate::support::quoted_typed;
use crate::support::range;
use crate::support::typed;

fn call(
    callee: &str,
    callee_start: u32,
    arguments: Vec<oak_ide::CallArgument>,
    active: usize,
    position: ArgumentPosition,
) -> Option<CallSite> {
    Some(CallSite {
        callee: callee.to_string(),
        callee_range: range(callee_start, callee_start + callee.len() as u32),
        topic: bare_topic(callee),
        arguments,
        active,
        position,
        pipe: PipePlacement::None,
    })
}

fn subset(object: &str, operator: SubsetOperator) -> Option<SubsetSite> {
    Some(SubsetSite {
        object: object.to_string(),
        operator,
    })
}

fn general_at(code: &str) -> GeneralContext {
    match context_at(code).map(|context| context.kind) {
        Some(ContextKind::General(context)) => context,
        kind => panic!("not a general context: {kind:?}"),
    }
}

fn callee(context: &GeneralContext) -> Option<&str> {
    context.call.as_ref().map(|call| call.callee.as_str())
}

#[test]
fn test_start_of_file() {
    assert_eq!(
        context_at("<|>"),
        context(
            general(None, None, None, true),
            0,
            None,
            no_name(0, Reference::Call)
        )
    );
}

#[test]
fn test_typed_text_stops_at_cursor() {
    assert_eq!(
        context_at("mea<|>n"),
        context(
            general(None, None, None, true),
            3,
            typed(0, "mea"),
            name("mean", 0, Reference::Call, ArgumentsStatus::Absent, false)
        )
    );

    assert_eq!(
        context_at("x <- mea<|>n"),
        context(
            general(None, None, None, true),
            8,
            typed(5, "mea"),
            name("mean", 5, Reference::Call, ArgumentsStatus::Absent, false)
        )
    );
}

#[test]
fn test_cursor_in_callee_is_outside_the_call() {
    assert_eq!(
        context_at("mea<|>n(x)"),
        context(
            general(None, None, None, true),
            3,
            typed(0, "mea"),
            name("mean", 0, Reference::Call, ArgumentsStatus::Nonempty, false)
        )
    );
}

#[test]
fn test_typed_keyword() {
    assert_eq!(
        context_at("for<|>"),
        context(
            general(None, None, None, true),
            3,
            typed(0, "for"),
            name("for", 0, Reference::Call, ArgumentsStatus::Absent, true)
        )
    );
}

#[test]
fn test_dot_prefix() {
    let Some(context) = context_at(".hid<|>") else {
        panic!("no context");
    };
    assert!(context.cursor.dot_prefixed());

    let Some(context) = context_at("hid<|>") else {
        panic!("no context");
    };
    assert!(!context.cursor.dot_prefixed());

    let Some(context) = context_at("`.hid<|>") else {
        panic!("no context");
    };
    assert!(context.cursor.dot_prefixed());
}

#[test]
fn test_typed_name_drops_backquotes() {
    // Unclosed, the name runs to the end of the file.
    let Some(context) = context_at("`my f<|>") else {
        panic!("no context");
    };
    assert_eq!(context.cursor.typed, quoted_typed(0, "`my f", "my f"));
    assert_eq!(context.cursor.typed_name(), "my f");

    let Some(context) = context_at("`my f<|>un`") else {
        panic!("no context");
    };
    assert_eq!(context.cursor.typed, quoted_typed(0, "`my f", "my f"));

    let Some(context) = context_at("`my fun`<|>") else {
        panic!("no context");
    };
    assert_eq!(context.cursor.typed, quoted_typed(0, "`my fun`", "my fun"));

    let Some(context) = context_at("`<|>") else {
        panic!("no context");
    };
    assert_eq!(context.cursor.typed, quoted_typed(0, "`", ""));
}

#[test]
fn test_empty_call_answers_only_formals() {
    assert_eq!(
        context_at("f(<|>)"),
        context(
            general(
                call("f", 0, vec![], 0, ArgumentPosition::Name),
                None,
                None,
                false
            ),
            2,
            None,
            no_name(2, Reference::Call)
        )
    );
}

#[test]
fn test_cursor_after_closing_parenthesis_is_outside_the_call() {
    assert_eq!(
        context_at("f()<|>"),
        context(
            general(None, None, None, false),
            3,
            None,
            no_name(3, Reference::Call)
        )
    );
}

#[test]
fn test_call_around_a_complete_call() {
    // The last token belongs to `f`, but its closing delimiter puts the cursor in `g`.
    assert_eq!(
        context_at("g(f()<|>)"),
        context(
            general(
                call(
                    "g",
                    0,
                    vec![argument(None, Some("f()"), 2, 5)],
                    0,
                    ArgumentPosition::Value
                ),
                None,
                None,
                false
            ),
            5,
            None,
            no_name(5, Reference::Call)
        )
    );
}

#[test]
fn test_argument_value() {
    assert_eq!(
        context_at("f(a = <|>"),
        context(
            general(
                call(
                    "f",
                    0,
                    vec![argument(Some("a"), None, 2, 5)],
                    0,
                    ArgumentPosition::Value
                ),
                None,
                None,
                true
            ),
            6,
            None,
            no_name(6, Reference::Call)
        )
    );
}

#[test]
fn test_argument_after_trailing_comma_and_newline() {
    // The newline is leading trivia of EOF, whose only ancestor is the root.
    // The `,` before the cursor is in the unclosed call.
    assert_eq!(
        context_at("f(1, \n<|>"),
        context(
            general(
                call(
                    "f",
                    0,
                    vec![argument(None, Some("1"), 2, 3), argument(None, None, 5, 5)],
                    1,
                    ArgumentPosition::Name
                ),
                None,
                None,
                false
            ),
            6,
            None,
            no_name(6, Reference::Call)
        )
    );
}

#[test]
fn test_typed_argument_is_a_name_or_a_value() {
    assert_eq!(
        context_at("match(1, tab<|>)"),
        context(
            general(
                call(
                    "match",
                    0,
                    vec![
                        argument(None, Some("1"), 6, 7),
                        argument(None, Some("tab"), 9, 12)
                    ],
                    1,
                    ArgumentPosition::Name
                ),
                None,
                None,
                true
            ),
            12,
            typed(9, "tab"),
            name("tab", 9, Reference::Call, ArgumentsStatus::Absent, true)
        )
    );
}

#[test]
fn test_dispatch_argument() {
    let Some(oak_completion::ContextKind::General(context)) =
        context_at("match(1, tab<|>)").map(|context| context.kind)
    else {
        panic!("not a general context");
    };
    let Some(call) = context.call else {
        panic!("no call");
    };
    assert_eq!(call.dispatch_argument(), Some("1"));

    let Some(oak_completion::ContextKind::General(context)) =
        context_at("match(x = 1, tab<|>)").map(|context| context.kind)
    else {
        panic!("not a general context");
    };
    let Some(call) = context.call else {
        panic!("no call");
    };
    assert_eq!(call.dispatch_argument(), None);
}

#[test]
fn test_subset() {
    assert_eq!(
        context_at("x[<|>"),
        context(
            general(None, subset("x", SubsetOperator::Single), None, true),
            2,
            None,
            no_name(2, Reference::Call)
        )
    );

    assert_eq!(
        context_at("x[[<|>"),
        context(
            general(None, subset("x", SubsetOperator::Double), None, true),
            3,
            None,
            no_name(3, Reference::Call)
        )
    );

    assert_eq!(
        context_at("x[, c<|>]"),
        context(
            general(None, subset("x", SubsetOperator::Single), None, true),
            5,
            typed(4, "c"),
            name("c", 4, Reference::Call, ArgumentsStatus::Absent, true)
        )
    );
}

#[test]
fn test_cursor_after_closing_bracket_is_outside_the_subset() {
    assert_eq!(
        context_at("x[1]<|>"),
        context(
            general(None, None, None, false),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );
    assert_eq!(
        context_at("x[[1]]<|>"),
        context(
            general(None, None, None, false),
            6,
            None,
            no_name(6, Reference::Call)
        )
    );
}

#[test]
fn test_call_inside_subset() {
    assert_eq!(
        context_at("x[f(<|>)]"),
        context(
            general(
                call("f", 2, vec![], 0, ArgumentPosition::Name),
                subset("x", SubsetOperator::Single),
                None,
                false
            ),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );
}

#[test]
fn test_subset_inside_call() {
    assert_eq!(
        context_at("f(x[<|>])"),
        context(
            general(
                call(
                    "f",
                    0,
                    vec![argument(None, Some("x[]"), 2, 5)],
                    0,
                    ArgumentPosition::Value
                ),
                subset("x", SubsetOperator::Single),
                None,
                true
            ),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );
}

#[test]
fn test_braces_end_the_call() {
    assert_eq!(
        context_at("f({\n  <|>\n})"),
        context(
            general(None, None, None, true),
            6,
            None,
            no_name(6, Reference::Call)
        )
    );
}

#[test]
fn test_pipe_root() {
    assert_eq!(
        context_at("x |> foo() %>% bar(<|>)"),
        context(
            general(
                call("bar", 15, vec![], 0, ArgumentPosition::Name),
                None,
                pipe("x", true),
                false
            ),
            19,
            None,
            no_name(19, Reference::Call)
        )
    );

    // Only `|>` and `%>%` chains contribute pipe roots.
    assert_eq!(
        context_at("x |> foo() %||% bar(<|>)"),
        context(
            general(
                call("bar", 16, vec![], 0, ArgumentPosition::Name),
                None,
                None,
                false
            ),
            20,
            None,
            no_name(20, Reference::Call)
        )
    );
}

#[test]
fn test_no_pipe_root_outside_a_call() {
    assert_eq!(
        context_at("x |> fo<|>"),
        context(
            general(None, None, None, true),
            7,
            typed(5, "fo"),
            name("fo", 5, Reference::Call, ArgumentsStatus::Absent, true)
        )
    );
}

#[test]
fn test_no_pipe_root_for_a_call_on_the_left() {
    assert_eq!(
        context_at("bar(<|>) |> foo()"),
        context(
            general(
                call("bar", 0, vec![], 0, ArgumentPosition::Name),
                None,
                None,
                false
            ),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );
}

#[test]
fn test_piped_call_dispatches_on_the_pipe_root() {
    let context = general_at("df |> f(x, <|>)");
    assert_eq!(callee(&context), Some("f"));
    assert_eq!(context.pipe, pipe("df", true));
    assert_eq!(context.dispatch(), Dispatch::PipeRoot("df"));
}

/// The ordinary calls show which argument comes first after R substitutes
/// the pipe input.
#[test]
fn test_dispatch_follows_the_placement_of_the_pipe_input() {
    use Dispatch::FirstArgument;
    use Dispatch::PipeRoot;

    let root = |root: &str| pipe(root, true);
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (code, site, dispatch) in [
        // The input comes first
        ("2 |> f(o, <|>)", root("2"), PipeRoot("2")),
        ("f(2, o, <|>)", None, FirstArgument("2")),
        ("2 |> f(x = o, <|>)", root("2"), PipeRoot("2")),
        ("2 |> f(<|>)", root("2"), PipeRoot("2")),
        // A session evaluates the root, not the intermediate `f(df)`
        ("df |> f() |> g(<|>)", root("df"), PipeRoot("df")),
        // The input takes a named argument
        ("2 |> f(o, <|>, y = _)", root("2"), FirstArgument("o")),
        ("2 |> f(o, y = _, <|>)", root("2"), FirstArgument("o")),
        ("2 |> f(o, y = _<|>)", root("2"), FirstArgument("o")),
        ("f(o, y = 2, <|>)", None, FirstArgument("o")),
        ("2 |> f(y = _, o, <|>)", root("2"), Dispatch::None),
        ("f(y = 2, o, <|>)", None, Dispatch::None),
        ("2 |> f(x = o, <|>, y = _)", root("2"), Dispatch::None),
        ("2 |> f(x = o, y = _, <|>)", root("2"), Dispatch::None),
        ("f(x = o, y = 2, <|>)", None, Dispatch::None),
        ("2 |> f(<|>, y = _)", root("2"), Dispatch::None),
        ("f(<|>, y = 2)", None, Dispatch::None),
        (
            "a |> g() |> f(o, y = _, <|>)",
            root("a"),
            FirstArgument("o"),
        ),
        ("f(o, y = g(a), <|>)", None, FirstArgument("o")),
        // For dispatch, `%>%` puts the input first even when `.` appears
        // elsewhere. In a mixed chain, the pipe directly before the call
        // determines placement.
        ("df %>% f(o, <|>)", root("df"), PipeRoot("df")),
        ("df %>% f(o, y = ., <|>)", root("df"), PipeRoot("df")),
        (
            "a %>% f() |> g(o, y = _, <|>)",
            root("a"),
            FirstArgument("o"),
        ),
        ("a |> f(y = _) %>% g(o, <|>)", root("a"), PipeRoot("a")),
        ("a %>% f() |> g(o, <|>)", root("a"), PipeRoot("a")),
        // Oak can't place the input
        ("2 |> f(_, <|>)", root("2"), Dispatch::None),
        ("2 |> f(o, _, <|>)", root("2"), Dispatch::None),
        ("2 |> f(o, y = g(_), <|>)", root("2"), Dispatch::None),
        ("2 |> f(o, x = _, y = _, <|>)", root("2"), Dispatch::None),
        ("2 |> `[`(_, <|>)", root("2"), Dispatch::None),
        ("2 |> return(o, <|>)", root("2"), Dispatch::None),
        ("(|> f(o, <|>))", root("("), Dispatch::None),
        // A call inside the right side has its own first argument
        (
            "2 |> f(g(p, <|>), y = _)",
            pipe("2", false),
            FirstArgument("p"),
        ),
        ("2 |> f(g(<|>), y = _)", pipe("2", false), Dispatch::None),
        (
            "2 |> f({ g(p, <|>) }, y = _)",
            pipe("2", false),
            FirstArgument("p"),
        ),
        (
            "2 |> f(b |> g(p, z = _, <|>), y = _)",
            root("b"),
            FirstArgument("p"),
        ),
        ("2 |> f(b |> g(p, <|>), y = _)", root("b"), PipeRoot("b")),
        ("2 |> f(_, g(p, <|>))", pipe("2", false), FirstArgument("p")),
    ] {
        let context = general_at(code);
        let found = format!("{:?}", context.dispatch());
        actual.push((code, context.pipe, found));
        expected.push((code, site, format!("{dispatch:?}")));
    }
    assert_eq!(actual, expected);
}

/// The dispatch object is read from syntax, so it can differ from the object R
/// dispatches on. R's choice here is for
/// `f <- function(x, y, ...) UseMethod("f")`.
#[test]
fn test_dispatch_ignores_the_formals_of_the_generic() {
    for (code, dispatch) in [
        // R dispatches on `o`, which is `x`
        ("o |> f(x = _, <|>)", Dispatch::None),
        ("f(x = o, <|>)", Dispatch::None),
        // R dispatches on `2`: `x` is taken, so `o` is `y`
        ("2 |> f(o, x = _, <|>)", Dispatch::FirstArgument("o")),
        ("f(o, x = 2, <|>)", Dispatch::FirstArgument("o")),
        // R dispatches on `o`: `2` is `y`
        ("2 |> f(x = o, <|>)", Dispatch::PipeRoot("2")),
        ("f(2, x = o, <|>)", Dispatch::FirstArgument("2")),
        ("2 |> f(y = _, o, <|>)", Dispatch::None),
        ("f(y = 2, o, <|>)", Dispatch::None),
    ] {
        assert_eq!((code, general_at(code).dispatch()), (code, dispatch));
    }
}

/// Column-name completion needs the pipe root even when Oak can't place
/// the input or the cursor is in a nested call.
#[test]
fn test_pipe_root_does_not_depend_on_placement() {
    for (code, site) in [
        ("df |> f(o, x<|>, data = _)", pipe("df", true)),
        ("df |> f(is.na(x<|>), data = _)", pipe("df", false)),
        ("df |> f(x<|>, _)", pipe("df", true)),
        ("df |> f(is.na(x<|>), _)", pipe("df", false)),
        ("df %>% f(x<|>)", pipe("df", true)),
    ] {
        assert_eq!((code, general_at(code).pipe), (code, site));
    }
}

#[test]
fn test_call_nested_in_a_piped_call_dispatches_on_its_own_argument() {
    let context = general_at("df |> f(g(obj, <|>))");
    assert_eq!(callee(&context), Some("g"));
    assert_eq!(context.pipe, pipe("df", false));
    assert_eq!(context.dispatch(), Dispatch::FirstArgument("obj"));

    let context = general_at("df |> f(g(<|>))");
    assert_eq!(callee(&context), Some("g"));
    assert_eq!(context.pipe, pipe("df", false));
    assert_eq!(context.dispatch(), Dispatch::None);

    // A nested call retains the pipe root for column-name completions.
    let context = general_at("df |> filter(is.na(x<|>))");
    assert_eq!(callee(&context), Some("is.na"));
    assert_eq!(context.pipe, pipe("df", false));
}

#[test]
fn test_call_in_braces_or_a_function_in_a_piped_call() {
    let context = general_at("df |> f({ g(obj, <|>) })");
    assert_eq!(callee(&context), Some("g"));
    assert_eq!(context.pipe, pipe("df", false));
    assert_eq!(context.dispatch(), Dispatch::FirstArgument("obj"));

    let context = general_at("df |> f(function(x) g(obj, <|>))");
    assert_eq!(callee(&context), Some("g"));
    assert_eq!(context.pipe, pipe("df", false));
    assert_eq!(context.dispatch(), Dispatch::FirstArgument("obj"));
}

#[test]
fn test_pipe_nested_in_a_piped_call_has_its_own_root() {
    let context = general_at("a |> f(b |> g(<|>))");
    assert_eq!(callee(&context), Some("g"));
    assert_eq!(context.pipe, pipe("b", true));
    assert_eq!(context.dispatch(), Dispatch::PipeRoot("b"));
}

#[test]
fn test_call_without_pipe_dispatches_on_its_first_argument() {
    let context = general_at("f(x, <|>)");
    assert_eq!(context.pipe, None);
    assert_eq!(context.dispatch(), Dispatch::FirstArgument("x"));
}

#[test]
fn test_after_pipe() {
    assert_eq!(
        context_at("df |> <|>"),
        context(
            general(None, None, None, true),
            6,
            None,
            no_name(6, Reference::Call)
        )
    );

    // Air parses `(df |> y) <- 1`, but `y` starts after the cursor.
    assert_eq!(
        context_at("df |> <|>\ny <- 1"),
        context(
            general(None, None, None, true),
            6,
            None,
            no_name(6, Reference::Call)
        )
    );
}

#[test]
fn test_after_a_complete_expression_on_the_same_line() {
    assert_eq!(
        context_at("x <|>"),
        context(
            general(None, None, None, false),
            2,
            None,
            no_name(2, Reference::Call)
        )
    );
}

#[test]
fn test_newline_ends_a_statement() {
    assert_eq!(
        context_at("x <- 1\n<|>"),
        context(
            general(None, None, None, true),
            7,
            None,
            no_name(7, Reference::Call)
        )
    );

    assert_eq!(
        context_at("{\n  x\n  <|>\n}"),
        context(
            general(None, None, None, true),
            8,
            None,
            no_name(8, Reference::Call)
        )
    );
}

#[test]
fn test_newline_inside_parentheses_does_not_end_the_argument() {
    assert_eq!(
        context_at("f(x\n  <|>)"),
        context(
            general(
                call(
                    "f",
                    0,
                    vec![argument(None, Some("x"), 2, 3)],
                    0,
                    ArgumentPosition::Value
                ),
                None,
                None,
                false
            ),
            6,
            None,
            no_name(6, Reference::Call)
        )
    );
}

#[test]
fn test_custom_callback_call_keeps_the_general_kind() {
    // A possible custom callback cannot change the static context. Only a
    // session can determine whether the callback applies.
    assert_eq!(
        context_at("Sys.getenv(<|>)"),
        context(
            general(
                call("Sys.getenv", 0, vec![], 0, ArgumentPosition::Name),
                None,
                None,
                false
            ),
            11,
            None,
            no_name(11, Reference::Call)
        )
    );
}

#[test]
fn test_after_an_operator() {
    assert_eq!(
        context_at("x <- <|>"),
        context(
            general(None, None, None, true),
            5,
            None,
            no_name(5, Reference::Call)
        )
    );
}

#[test]
fn test_parameters() {
    assert_eq!(
        context_at("function(<|>"),
        context(
            general(None, None, None, false),
            9,
            None,
            no_name(9, Reference::Call)
        )
    );

    assert_eq!(
        context_at("function(x<|>"),
        context(
            general(None, None, None, false),
            10,
            typed(9, "x"),
            name("x", 9, Reference::Call, ArgumentsStatus::Absent, true)
        )
    );

    assert_eq!(
        context_at("function(x, y<|>"),
        context(
            general(None, None, None, false),
            13,
            typed(12, "y"),
            name("y", 12, Reference::Call, ArgumentsStatus::Absent, true)
        )
    );

    assert_eq!(
        context_at("function(x = <|>"),
        context(
            general(None, None, None, true),
            13,
            None,
            no_name(13, Reference::Call)
        )
    );
}

#[test]
fn test_function_body() {
    assert_eq!(
        context_at("function(x) <|>"),
        context(
            general(None, None, None, true),
            12,
            None,
            no_name(12, Reference::Call)
        )
    );

    assert_eq!(
        context_at("if (x) <|>"),
        context(
            general(None, None, None, true),
            7,
            None,
            no_name(7, Reference::Call)
        )
    );
}

#[test]
fn test_function_in_call_argument() {
    assert_eq!(
        context_at("lapply(x, function(i) <|>)"),
        context(
            general(
                call(
                    "lapply",
                    0,
                    vec![
                        argument(None, Some("x"), 7, 8),
                        argument(None, Some("function(i)"), 10, 21)
                    ],
                    1,
                    ArgumentPosition::Value
                ),
                None,
                None,
                true
            ),
            22,
            None,
            no_name(22, Reference::Call)
        )
    );
}
