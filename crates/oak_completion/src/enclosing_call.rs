//! The call enclosing the cursor, with what static analysis knows of its
//! callee.

use std::slice::from_ref;

use oak_db::Db;
use oak_db::File;
use oak_db::Package;
use oak_ide::BindingOwner;
use oak_ide::CallSite;
use oak_ide::callee_help;
use oak_ide::documentation_target;
use stdext::result::ResultExt;

use crate::answer::Candidate;
use crate::answer::Candidates;
use crate::answer::Exactness;
use crate::answer::Fit;
use crate::answer::ItemDocumentation;
use crate::answer::NameShape;
use crate::answer::Origin;
use crate::answer::Reach;
use crate::answer::Relevance;
use crate::answer::RetryReasons;
use crate::answer::Source;
use crate::documentation::callee_formal_documentation;
use crate::item::ItemBuilder;
use crate::item::parameter_name;

/// The call enclosing the cursor, available through [`crate::Candidates::call()`].
/// Its binding owner and static formals come from the same callee lookup.
/// Hosts use [`crate::Candidates::supply_formals()`] to add missing formals.
#[derive(Clone, Debug, PartialEq)]
pub struct EnclosingCall {
    pub site: CallSite,
    pub owner: BindingOwner,
    formals: Formals,
    /// The documentation of formal candidates. [`ItemDocumentation::Undocumented`]
    /// when the cursor doesn't accept argument names, since no formal
    /// candidates are built there.
    documentation: ItemDocumentation,
}

/// What the cursor and static analysis allow for the callee's formals.
#[derive(Clone, Debug, PartialEq)]
enum Formals {
    /// The cursor doesn't accept argument names: in an argument's value, or
    /// after `$` or `@` inside an argument, as in `f(df$|)`. The callee's
    /// formals aren't read.
    NotAccepted,
    /// Static analysis describes the callee. Its formal names in signature
    /// order, possibly empty, with the origin they rank by.
    Static { names: Vec<String>, origin: Origin },
    /// Static analysis can't describe the callee, so a host may supply them.
    Unknown,
}

impl EnclosingCall {
    /// `accepts_formals` indicates whether the cursor accepts argument names.
    ///
    /// The owner can decide whether a host may answer for the call, as with a
    /// custom completer at `Sys.getenv(df$|)`, even where no formal can go.
    /// So whether a consulted package is pending
    /// ([`Package::is_pending()`]) goes into `retry` whatever the position:
    /// pending sources can supply the callee, change its owner or its
    /// formals.
    pub(crate) fn new(
        db: &dyn Db,
        file: File,
        site: &CallSite,
        accepts_formals: bool,
        retry: &mut RetryReasons,
    ) -> Self {
        if !accepts_formals {
            // `documentation_target()` resolves the owner without reading
            // the definitions' formals, which `callee_help()` parses.
            let lookup = documentation_target(db, file, site.callee_range);
            retry.packages_unsettled |= any_pending(db, lookup.packages());
            return Self {
                site: site.clone(),
                owner: lookup.owner().clone(),
                formals: Formals::NotAccepted,
                documentation: ItemDocumentation::Undocumented,
            };
        }

        let help = callee_help(db, file, site.callee_range);
        retry.packages_unsettled |= any_pending(db, &help.callee.packages);
        let owner = help.documentation.owner().clone();

        let formals = match &help.callee.description {
            Some(description) => Formals::Static {
                names: description
                    .formals
                    .iter()
                    .map(|formal| formal.name.clone())
                    .collect(),
                origin: match description.package {
                    Some(_) => Origin::Package,
                    None => Origin::File,
                },
            },
            None => Formals::Unknown,
        };

        // With an unknown owner, a session function of the same name may be
        // a different function. Its page must not document static formals,
        // which win over a host's and which signature help shows without
        // session descriptions.
        let documentation = match (&formals, &owner) {
            (Formals::Static { .. }, BindingOwner::Unknown) => ItemDocumentation::Undocumented,
            _ => callee_formal_documentation(db, file, site.callee_range, &help.documentation),
        };

        Self {
            site: site.clone(),
            owner,
            formals,
            documentation,
        }
    }

    /// Whether [`crate::Candidates::supply_formals()`] adds the formals it is
    /// given: the cursor accepts argument names, static formals are unknown,
    /// and user code doesn't own the callee
    /// ([`oak_ide::BindingOwner::UserCode`]). A host can skip asking its
    /// session for formals when this is `false`.
    pub fn accepts_supplied_formals(&self) -> bool {
        self.formals == Formals::Unknown && self.owner != BindingOwner::UserCode
    }

    /// Adds the static formals in signature order, if any. A formal whose
    /// item can't be built is logged and skipped.
    pub(crate) fn add_formals(&self, items: &ItemBuilder, out: &mut Candidates) {
        let Formals::Static { names, origin } = &self.formals else {
            return;
        };
        for name in names {
            let Some(candidate) = self.formal_candidate(items, name, *origin).log_err() else {
                continue;
            };
            out.candidates.push(candidate);
        }
    }

    /// The candidates for formals supplied by the host, empty unless
    /// [`Self::accepts_supplied_formals()`]. Like static formals, a formal
    /// whose item can't be built is logged and skipped.
    pub(crate) fn supplied_formal_candidates(
        &self,
        items: &ItemBuilder,
        formals: &[String],
    ) -> Vec<Candidate> {
        if !self.accepts_supplied_formals() {
            return Vec::new();
        }
        formals
            .iter()
            .filter_map(|parameter| {
                self.formal_candidate(items, parameter, Origin::Package)
                    .log_err()
            })
            .collect()
    }

    /// The candidate [`Self::supplied_formal_candidates()`] builds for the
    /// formal whose item is labelled `label`, if the call accepts supplied
    /// formals. The rebuilt item must carry `label`, so a label that no formal
    /// produces finds nothing.
    pub(crate) fn supplied_formal(&self, items: &ItemBuilder, label: &str) -> Option<Candidate> {
        let name = parameter_name(label)?;
        let candidate = self
            .supplied_formal_candidates(items, from_ref(&name))
            .pop()?;
        (candidate.item.label == label).then_some(candidate)
    }

    /// The candidate for the callee's formal `parameter`, static or supplied
    /// by the host. Both kinds rank alike apart from `origin`: static formals
    /// of a function defined in this file or a file loaded with it use
    /// [`Origin::File`].
    fn formal_candidate(
        &self,
        items: &ItemBuilder,
        parameter: &str,
        origin: Origin,
    ) -> anyhow::Result<Candidate> {
        let item = items.parameter(parameter, &self.site.callee, self.site.topic.as_ref())?;
        let relevance = Relevance {
            fit: Fit::Specific,
            exact: Exactness::of(parameter, items.cursor),
            reach: Reach::Visible,
            // Do not demote `.data` or `...` as symbolic names. Equally exact
            // formals retain signature order regardless of their first character.
            shape: NameShape::Word,
            origin,
        };
        Ok(Candidate {
            source: Source::Formals,
            relevance,
            item,
            documentation: self.documentation.clone(),
        })
    }
}

fn any_pending(db: &dyn Db, packages: &[Package]) -> bool {
    packages.iter().any(|package| package.is_pending(db))
}
