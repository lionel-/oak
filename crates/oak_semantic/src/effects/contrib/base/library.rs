use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RCall;
use biome_rowan::AstSeparatedList;

use crate::effects::argument_name;
use crate::effects::resolve_quoted_symbol_or_string;
use crate::effects::AttachTarget;
use crate::effects::BoundArguments;
use crate::effects::CallContext;
use crate::effects::EffectHandler;
use crate::effects::Formals;

/// Handler for `library()` and `require()`. Names the attached package from the
/// first argument, read as quoted (the symbol or string as written, so
/// `library(dplyr)` attaches `dplyr`). `character.only = TRUE` flips that
/// argument to standard eval (a value to resolve, `library(pkg, character.only =
/// TRUE)`), matching R. That flag is specific to these callees, so it lives in
/// this handler rather than the shared attach vocabulary.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LibraryHandler;

impl EffectHandler for LibraryHandler {
    type Output = AttachTarget;

    fn resolve(&self, call: &RCall, ctx: &mut CallContext<'_>) -> Option<AttachTarget> {
        let formals: Formals = &["package", "help", "pos", "lib.loc", "character.only"];
        let bound = BoundArguments::new(call, formals)?;

        let abbreviated = |formal: &str| {
            call.arguments().is_ok_and(|args| {
                args.items()
                    .iter()
                    .flatten()
                    .filter_map(|arg| argument_name(&arg))
                    .any(|name| formal.starts_with(&name) && formal != name)
            })
        };
        let Some(package) = bound.get("package") else {
            // library() and library(help = ...) do not attach anything. The
            // exact-name matcher can, however, have missed a partial target.
            return abbreviated("package").then_some(AttachTarget::Dynamic(None));
        };
        let flag = match bound.get("character.only") {
            Some(flag) => ctx.resolve_static_bool(flag),
            None if abbreviated("character.only") => None,
            None => Some(false),
        };
        let name = match flag {
            Some(true) => ctx.resolve_static_string(package),
            Some(false) => resolve_quoted_symbol_or_string(package),
            None if matches!(
                package,
                AnyRExpression::AnyRValue(AnyRValue::RStringValue(_))
            ) =>
            {
                resolve_quoted_symbol_or_string(package)
            },
            None => {
                return Some(AttachTarget::Dynamic(resolve_quoted_symbol_or_string(
                    package,
                )))
            },
        };
        Some(name.map_or(AttachTarget::Dynamic(None), AttachTarget::Known))
    }
}
