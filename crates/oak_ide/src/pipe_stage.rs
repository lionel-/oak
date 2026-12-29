//! How the call at the cursor gets its input from magrittr's `%>%`.

use aether_syntax::RCall;
use biome_rowan::TextSize;
use oak_db::Db;
use oak_db::File;
use oak_index::magrittr::Insertion;
use oak_index::magrittr::PipeStage;
use oak_semantic::SemanticModel;

use crate::PipePlacement;

/// How `%>%` supplies the input of a call directly on its right, with the
/// operator looked up. Signature help and completion both use it.
pub(crate) struct ResolvedStage {
    /// magrittr's placement if the lookup identifies its operator and every
    /// package the lookup reports has settled. Otherwise [`PipePlacement::None`],
    /// as in the call site read from syntax.
    pub(crate) pipe: PipePlacement,
    /// Whether outstanding work in a package that the lookup consulted
    /// ([`oak_db::Package::is_pending()`]) can change the placement.
    pub(crate) is_pending: bool,
}

/// Look up the `%>%` that supplies the input of `call`. `None` without any
/// lookup if `call` isn't a stage ([`PipeStage::of_call()`]).
///
/// `edited_at` is where the caller is about to replace a value, if anywhere
/// ([`PipeStage::insertion()`]).
pub(crate) fn resolve_stage(
    db: &dyn Db,
    file: File,
    call: &RCall,
    edited_at: Option<TextSize>,
) -> Option<ResolvedStage> {
    let stage = PipeStage::of_call(call)?;
    let operator = SemanticModel::new(db, file).pipe_operator(stage.operator());
    let is_pending = operator
        .packages
        .iter()
        .any(|package| package.is_pending(db));

    let pipe = if operator.is_magrittr && !is_pending {
        match stage.insertion(edited_at) {
            Insertion::PrependDot => PipePlacement::PrependedDot,
            Insertion::AsWritten => PipePlacement::WrittenDot,
        }
    } else {
        PipePlacement::None
    };
    Some(ResolvedStage { pipe, is_pending })
}
