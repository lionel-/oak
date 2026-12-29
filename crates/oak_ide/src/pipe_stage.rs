//! How the call at the cursor gets its input from magrittr's `%>%`.

use aether_syntax::RCall;
use oak_db::Db;
use oak_db::File;
use oak_index::magrittr::Insertion;
use oak_index::magrittr::PipeStage;
use oak_semantic::SemanticModel;

use crate::CallSite;
use crate::PipePlacement;

/// A call directly on the right of `%>%`, with the operator looked up.
/// Signature help and completion both use it.
pub(crate) struct ResolvedStage {
    /// The call site with magrittr's input placement if the lookup identifies
    /// its operator and every consulted package has settled. Otherwise the
    /// call site is unchanged.
    pub(crate) site: CallSite,
    /// Whether outstanding work in a package that the lookup consulted
    /// ([`oak_db::Package::is_pending()`]) can change the placement.
    pub(crate) is_pending: bool,
}

impl CallSite {
    /// Look up the `%>%` that supplies the input of `call`, the call this site
    /// was read from. `None` without any lookup if `call` isn't a stage
    /// ([`PipeStage::of_call()`]).
    pub(crate) fn resolve_stage(
        &self,
        db: &dyn Db,
        file: File,
        call: &RCall,
    ) -> Option<ResolvedStage> {
        let stage = PipeStage::of_call(call)?;
        let operator = SemanticModel::new(db, file).pipe_operator(stage.operator());
        let is_pending = operator
            .packages
            .iter()
            .any(|package| package.is_pending(db));

        let mut site = self.clone();
        if operator.is_magrittr && !is_pending {
            site.pipe = match stage.insertion() {
                Insertion::PrependDot => PipePlacement::PrependedDot,
                Insertion::AsWritten => PipePlacement::WrittenDot,
            };
        }
        Some(ResolvedStage { site, is_pending })
    }
}
