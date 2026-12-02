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
        handlers: FunctionHandlers::with_effects(EffectsHandlers {
            eval: Some(EvalAnnotation {
                formals: &["expr", "envir", "enclos"],
                expr: "expr",
                env: EnvSelector::FromArg {
                    formal: "envir",
                    default: SelectedEnv::Caller,
                },
            }),
            ..EffectsHandlers::EMPTY
        }),
    },
    // `bquote` quotes `expr` too, but its `.()` holes escape to evaluation, so
    // it needs a handler rather than a static per-argument effect.
    Entry {
        function: "bquote",
        handlers: FunctionHandlers::with_effects(EffectsHandlers {
            arguments: Some(&BquoteHandler),
            ..EffectsHandlers::EMPTY
        }),
    },
    // `substitute` quotes `expr` too, but replaces the symbols its environment
    // binds, so it needs a handler that queries the scope rather than a static
    // per-argument effect.
    Entry {
        function: "substitute",
        handlers: FunctionHandlers::with_effects(EffectsHandlers {
            arguments: Some(&SubstituteHandler),
            ..EffectsHandlers::EMPTY
        }),
    },
    // base attach. `library`/`require` share `LibraryHandler` (below).
    attach_entry("library", &LIBRARY_HANDLER, &LIBRARY_DOMAINS),
    attach_entry("require", &REQUIRE_HANDLER, &REQUIRE_DOMAINS),
    Entry {
        function: "requireNamespace",
        handlers: FunctionHandlers::with_domains(&REQUIRE_NAMESPACE_DOMAINS),
    },
    Entry {
        function: "loadNamespace",
        handlers: FunctionHandlers::with_domains(&LOAD_NAMESPACE_DOMAINS),
    },
    // base source. The full signature lets a call that names an option
    // (`source(p, echo = TRUE)`) pass the exact-name placement check (see
    // `EffectHandler::placement_formals()`).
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
        handlers: FunctionHandlers::with_value(&CHandler),
    },
];

/// Build the attach [`Entry`] for a base function served by [`LibraryHandler`].
const fn attach_entry(
    function: &'static str,
    handler: &'static LibraryHandler,
    domains: &'static ArgumentDomains,
) -> Entry {
    Entry {
        function,
        handlers: FunctionHandlers {
            domains: Some(domains),
            ..FunctionHandlers::with_effects(EffectsHandlers {
                attach: Some(handler),
                ..EffectsHandlers::EMPTY
            })
        },
    }
}

static LIBRARY_HANDLER: LibraryHandler = LibraryHandler {
    formals: LIBRARY_DOMAINS.formals,
};

static REQUIRE_HANDLER: LibraryHandler = LibraryHandler {
    formals: REQUIRE_DOMAINS.formals,
};

/// `character.only = TRUE` makes `package` an evaluated expression rather
/// than an unevaluated package name.
const ATTACHED_PACKAGE: &[ArgumentDomain] = &[ArgumentDomain {
    name: "package",
    domain: Domain::Package { quoted: true },
    disabled_by: Some("character.only"),
}];

static LIBRARY_DOMAINS: ArgumentDomains = ArgumentDomains {
    formals: &[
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
    ],
    arguments: ATTACHED_PACKAGE,
};

static REQUIRE_DOMAINS: ArgumentDomains = ArgumentDomains {
    formals: &[
        "package",
        "lib.loc",
        "quietly",
        "warn.conflicts",
        "character.only",
        "mask.ok",
        "exclude",
        "include.only",
        "attach.required",
    ],
    arguments: ATTACHED_PACKAGE,
};

/// Namespace loaders evaluate `package`, so a bare name refers to a variable
/// rather than naming the package.
const LOADED_PACKAGE: &[ArgumentDomain] = &[ArgumentDomain {
    name: "package",
    domain: Domain::Package { quoted: false },
    disabled_by: None,
}];

static REQUIRE_NAMESPACE_DOMAINS: ArgumentDomains = ArgumentDomains {
    formals: &["package", "...", "quietly"],
    arguments: LOADED_PACKAGE,
};

static LOAD_NAMESPACE_DOMAINS: ArgumentDomains = ArgumentDomains {
    formals: &[
        "package",
        "lib.loc",
        "keep.source",
        "partial",
        "versionCheck",
        "keep.parse.data",
    ],
    arguments: LOADED_PACKAGE,
};
