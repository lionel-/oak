mod bquote;
mod c;
mod library;
mod substitute;

use bquote::BquoteHandler;
use c::CHandler;
use library::LibraryHandler;
use substitute::SubstituteHandler;

use crate::effects::contrib::assign;
use crate::effects::contrib::nse;
use crate::effects::contrib::returns_quoted_arg;
use crate::effects::contrib::source;
use crate::effects::contrib::Entry;
use crate::effects::ArgumentDomain;
use crate::effects::ArgumentDomains;
use crate::effects::Domain;
use crate::effects::EffectsHandlers;
use crate::effects::EnvSelector;
use crate::effects::EvalAnnotation;
use crate::effects::FunctionHandlers;
use crate::effects::SelectedEnv;
use crate::semantic_index::EvalEnv::Current;
use crate::semantic_index::EvalEnv::Nested;
use crate::semantic_index::EvalTiming::Eager;
use crate::semantic_index::EvalTiming::Lazy;
use crate::signature::prefix_signature;
use crate::signature::Signature;

pub(crate) static ENTRIES: &[Entry] = &[
    // base NSE
    nse!("evalq", ("expr", Current, Eager)),
    // `on.exit()` evaluates its captured `expr` in the function frame when it
    // exits, so its effect is lazy in the current scope.
    nse!("on.exit", ("expr", Current, Lazy)),
    nse!("local", ("expr", Nested, Eager)),
    nse!("with", ["data", "expr"], ("expr", Nested, Eager)),
    nse!("with.default", ["data", "expr"], ("expr", Nested, Eager)),
    nse!("within", ["data", "expr"], ("expr", Nested, Eager)),
    nse!(
        "within.data.frame",
        ["data", "expr"],
        ("expr", Nested, Eager)
    ),
    // base quote
    returns_quoted_arg!("quote", "expr"),
    Entry {
        function: "eval",
        handlers: FunctionHandlers::with_effects(
            prefix_signature!("expr", "envir", "enclos"),
            EffectsHandlers {
                eval: Some(EvalAnnotation {
                    expr: "expr",
                    env: EnvSelector::FromArg {
                        formal: "envir",
                        default: SelectedEnv::Caller,
                    },
                }),
                ..EffectsHandlers::EMPTY
            },
        ),
    },
    // `bquote` quotes `expr` too, but its `.()` holes escape to evaluation, so
    // it needs a handler rather than a static per-argument effect.
    Entry {
        function: "bquote",
        handlers: FunctionHandlers::with_effects(
            prefix_signature!("expr", "where", "splice"),
            EffectsHandlers {
                arguments: Some(&BquoteHandler),
                ..EffectsHandlers::EMPTY
            },
        ),
    },
    // `substitute` quotes `expr` too, but replaces the symbols its environment
    // binds, so it needs a handler that queries the scope rather than a static
    // per-argument effect.
    Entry {
        function: "substitute",
        handlers: FunctionHandlers::with_effects(
            prefix_signature!("expr", "env"),
            EffectsHandlers {
                arguments: Some(&SubstituteHandler),
                ..EffectsHandlers::EMPTY
            },
        ),
    },
    // base attach. `library`/`require` share `LibraryHandler` (below).
    attach_entry("library", LIBRARY_SIGNATURE),
    attach_entry("require", REQUIRE_SIGNATURE),
    Entry {
        function: "requireNamespace",
        handlers: FunctionHandlers::with_domains(
            prefix_signature!("package", "...", "quietly"),
            &LOADED_PACKAGE_DOMAINS,
        ),
    },
    Entry {
        function: "loadNamespace",
        handlers: FunctionHandlers::with_domains(
            prefix_signature!(
                "package",
                "lib.loc",
                "keep.source",
                "partial",
                "versionCheck",
                "keep.parse.data",
            ),
            &LOADED_PACKAGE_DOMAINS,
        ),
    },
    // base source. The full signature lets a call that names an option
    // (`source(p, echo = TRUE)`) pass the exact-name placement check (see
    // `EffectHandler::depends_on_placement()`).
    source!(
        "source",
        [
            "file",
            "local",
            "echo",
            "print.eval",
            "exprs",
            "spaced",
            "verbose",
            "prompt.echo",
            "max.deparse.length",
            "width.cutoff",
            "deparseCtrl",
            "chdir",
            "catch.aborts",
            "encoding",
            "continue.echo",
            "skip.echo",
            "keep.source",
        ],
        "file",
        EnvSelector::If {
            condition: "local",
            default: false,
            then_env: SelectedEnv::Caller,
            else_env: SelectedEnv::Global
        }
    ),
    // base assign
    assign!(
        "assign",
        ["x", "value", "pos", "envir", "inherits", "immediate"],
        "x",
        "value",
        ["pos", "envir"],
        [],
        Some("inherits")
    ),
    assign!(
        "delayedAssign",
        ["x", "value", "eval.env", "assign.env"],
        "x",
        "value",
        ["assign.env"],
        ["eval.env"],
        None
    ),
    Entry {
        function: "c",
        handlers: FunctionHandlers::with_value(
            prefix_signature!("...", "recursive", "use.names"),
            &CHandler,
        ),
    },
];

/// Build the attach [`Entry`] for a base function served by [`LibraryHandler`].
/// The attach handler and the argument domains read arguments through the
/// same `signature`.
const fn attach_entry(function: &'static str, signature: &'static Signature) -> Entry {
    Entry {
        function,
        handlers: FunctionHandlers {
            domains: Some(&ATTACHED_PACKAGE_DOMAINS),
            ..FunctionHandlers::with_effects(signature, EffectsHandlers {
                attach: Some(&LibraryHandler),
                ..EffectsHandlers::EMPTY
            })
        },
    }
}

/// `library()` and `require()` order their formals differently, so the
/// `NULL` in `require(pkg, NULL)` binds `lib.loc` rather than `library()`'s
/// `help`.
static LIBRARY_SIGNATURE: &Signature = prefix_signature!(
    "package",
    "help",
    "pos",
    "lib.loc",
    "character.only",
    "logical.return",
    "warn.conflicts",
    "quietly",
    "verbose",
    "mask.ok",
    "exclude",
    "include.only",
    "attach.required",
);

static REQUIRE_SIGNATURE: &Signature = prefix_signature!(
    "package",
    "lib.loc",
    "quietly",
    "warn.conflicts",
    "character.only",
    "mask.ok",
    "exclude",
    "include.only",
    "attach.required",
);

/// `character.only = TRUE` makes `package` an evaluated expression rather
/// than an unevaluated package name.
static ATTACHED_PACKAGE_DOMAINS: ArgumentDomains = ArgumentDomains {
    arguments: &[ArgumentDomain {
        name: "package",
        domain: Domain::Package { quoted: true },
        disabled_by: Some("character.only"),
    }],
};

/// Namespace loaders evaluate `package`, so a bare name refers to a variable
/// rather than naming the package.
static LOADED_PACKAGE_DOMAINS: ArgumentDomains = ArgumentDomains {
    arguments: &[ArgumentDomain {
        name: "package",
        domain: Domain::Package { quoted: false },
        disabled_by: None,
    }],
};
