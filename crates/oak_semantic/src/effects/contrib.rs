use crate::effects::FunctionHandlers;

mod base;
mod magrittr;
mod rlang;
mod s7;
mod shiny;
mod targets;
#[cfg(test)]
mod tests;
mod testthat;
mod withr;

// Fields are read by the query API (`lookup`, `annotates`) in the parent
// `effects` module, hence `pub(super)`.
pub(crate) struct Entry {
    pub(super) function: &'static str,
    pub(super) handlers: FunctionHandlers,
}

/// A package's function entries, grouped under the name they all share.
pub(crate) struct PackageEntries {
    pub(super) name: &'static str,
    pub(super) functions: &'static [Entry],
}

/// Declares non-standard evaluation effects.
macro_rules! nse {
    ($func:literal, $(($name:literal, $scope:expr, $timing:expr)),+ $(,)?) => {
        $crate::effects::contrib::nse!($func, [$($name),+], $(($name, $scope, $timing)),+)
    };
    ($func:literal, [$($formal:literal),+ $(,)?], $(($name:literal, $scope:expr, $timing:expr)),+ $(,)?) => {
        $crate::effects::contrib::Entry {
            function: $func,
            handlers: $crate::effects::FunctionHandlers::with_effects(
                $crate::signature::prefix_signature!($($formal),+),
                $crate::effects::EffectsHandlers {
                    arguments: Some(&$crate::effects::ArgumentsAnnotation {
                        arguments: &[$($crate::effects::Argument {
                            name: $name,
                            effect: $crate::effects::ArgumentEffect::EvalQ {
                                env: $scope,
                                timing: $timing,
                            },
                        }),+],
                    }),
                    ..$crate::effects::EffectsHandlers::EMPTY
                },
            ),
        }
    };
}
pub(crate) use nse;

/// A function that captures its sole argument and returns that syntax unchanged.
macro_rules! returns_quoted_arg {
    ($func:literal, $formal:literal) => {
        $crate::effects::contrib::Entry {
            function: $func,
            handlers: $crate::effects::FunctionHandlers {
                returns_quoted_arg: Some($formal),
                ..$crate::effects::FunctionHandlers::with_effects(
                    $crate::signature::prefix_signature!($formal),
                    $crate::effects::EffectsHandlers {
                        arguments: Some(&$crate::effects::ArgumentsAnnotation {
                            arguments: &[$crate::effects::Argument {
                                name: $formal,
                                effect: $crate::effects::ArgumentEffect::Quote,
                            }],
                        }),
                        ..$crate::effects::EffectsHandlers::EMPTY
                    },
                )
            },
        }
    };
}
pub(crate) use returns_quoted_arg;

/// Declares a source function's signature prefix, path formal, [`SourceTarget`],
/// no-argument default and [`EnvSelector`]. The target defaults to
/// [`SourceTarget::File`].
///
/// [`SourceTarget`]: crate::effects::SourceTarget
/// [`SourceTarget::File`]: crate::effects::SourceTarget::File
/// [`EnvSelector`]: crate::effects::EnvSelector
macro_rules! source {
    ($func:literal, [$($formal:literal),+ $(,)?], $path:literal, $env:expr) => {
        $crate::effects::contrib::source!(
            $func,
            [$($formal),+],
            $path,
            $crate::effects::SourceTarget::File,
            None,
            $env
        )
    };
    (
        $func:literal,
        [$($formal:literal),+ $(,)?],
        $path:literal,
        $target:expr,
        $default:expr,
        $env:expr
    ) => {
        $crate::effects::contrib::Entry {
            function: $func,
            handlers: $crate::effects::FunctionHandlers::with_effects(
                $crate::signature::prefix_signature!($($formal),+),
                $crate::effects::EffectsHandlers {
                    source: Some(&$crate::effects::SourceAnnotation {
                        path: $path,
                        target: $target,
                        default_path: $default,
                        env: $env,
                    }),
                    ..$crate::effects::EffectsHandlers::EMPTY
                },
            ),
        }
    };
}
pub(crate) use source;

/// Declares an assign function and the formals needed to record its local
/// binding: its full signature, the name and value formals, the formals that
/// select the target environment, those that select where the value is
/// evaluated, and the formal, if any, that makes it bind in an enclosing
/// frame.
macro_rules! assign {
    (
        $func:literal,
        [$($formal:literal),+ $(,)?],
        $name:literal,
        $value:literal,
        [$($target_env:literal),* $(,)?],
        [$($value_env:literal),* $(,)?],
        $inherits:expr
    ) => {
        $crate::effects::contrib::Entry {
            function: $func,
            handlers: $crate::effects::FunctionHandlers::with_effects(
                $crate::signature::prefix_signature!($($formal),+),
                $crate::effects::EffectsHandlers {
                    assign: Some(&$crate::effects::AssignAnnotation {
                        name: $name,
                        value: $value,
                        target_env: &[$($target_env),*],
                        value_env: &[$($value_env),*],
                        inherits: $inherits,
                    }),
                    ..$crate::effects::EffectsHandlers::EMPTY
                },
            ),
        }
    };
}
pub(crate) use assign;

/// An assign-operator entry: `(target access)`. A binding operator (`x %<>% f`,
/// `x := v`) that binds a name in the current scope. It captures its LHS
/// unevaluated, so the name comes from the LHS text rather than a positional
/// argument, hence no position.
macro_rules! assign_op {
    ($func:literal, $target:expr) => {
        $crate::effects::contrib::Entry {
            function: $func,
            handlers: $crate::effects::FunctionHandlers::with_effects(
                $crate::signature::prefix_signature!(),
                $crate::effects::EffectsHandlers {
                    assign: Some(&$crate::effects::BindingOperatorHandler { target: $target }),
                    ..$crate::effects::EffectsHandlers::EMPTY
                },
            ),
        }
    };
}
pub(crate) use assign_op;

pub(super) static REGISTRY: &[PackageEntries] = &[
    PackageEntries {
        name: "base",
        functions: base::ENTRIES,
    },
    PackageEntries {
        name: "magrittr",
        functions: magrittr::ENTRIES,
    },
    PackageEntries {
        name: "rlang",
        functions: rlang::ENTRIES,
    },
    PackageEntries {
        name: "S7",
        functions: s7::ENTRIES,
    },
    PackageEntries {
        name: "shiny",
        functions: shiny::ENTRIES,
    },
    PackageEntries {
        name: "targets",
        functions: targets::ENTRIES,
    },
    PackageEntries {
        name: "testthat",
        functions: testthat::ENTRIES,
    },
    PackageEntries {
        name: "withr",
        functions: withr::ENTRIES,
    },
];
