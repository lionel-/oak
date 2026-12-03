use rustc_hash::FxHashSet;

use crate::Environment;
use crate::ImportLayer;
use crate::Package;
use crate::SourceDb;

/// The default R search path packages always attached at startup
///
/// Listed in the order R's `search()` reports them (last attached = searched first, so
/// `stats` is highest-priority and `base` is lowest), which is important for when they
/// are attached as [crate::ImportLayer::Package] layers.
///
/// One day we may want to retrieve these from R's `R_DEFAULT_PACKAGES` environment
/// variable, or via `getOption("defaultPackages")`.
pub(crate) const DEFAULT_SEARCH_PATH_PACKAGES: [&str; 7] = [
    "stats",
    "graphics",
    "grDevices",
    "utils",
    "datasets",
    "methods",
    "base",
];

/// Packages that attaching `package_name` attaches in turn: its `Depends`
/// (passed in as `depends`), then the members that the `tidyverse` and
/// `tidymodels` meta-packages attach when they are themselves attached.
/// Members come last because those packages attach them from `.onAttach()`,
/// after R has attached `Depends`.
pub fn implied_attach_names<'a>(
    package_name: &str,
    depends: &'a [String],
) -> impl Iterator<Item = &'a str> {
    // `DESCRIPTION` does not declare the attachments made by these hooks.
    let members: &[&str] = match package_name {
        // https://github.com/tidyverse/tidyverse/blob/0231aafb/R/attach.R#L1
        "tidyverse" => &[
            "dplyr",
            "readr",
            "forcats",
            "stringr",
            "ggplot2",
            "tibble",
            "lubridate",
            "tidyr",
            "purrr",
        ],
        // https://github.com/tidymodels/tidymodels/blob/aa3f82cf/R/attach.R#L1
        "tidymodels" => &[
            "broom",
            "dials",
            "dplyr",
            "ggplot2",
            "infer",
            "modeldata",
            "parsnip",
            "purrr",
            "recipes",
            "rsample",
            "tibble",
            "tidyr",
            "tune",
            "workflows",
            "workflowsets",
            "yardstick",
        ],
        _ => &[],
    };
    depends
        .iter()
        .map(String::as_str)
        .chain(members.iter().copied())
}

/// What attaching a sequence of package names puts on the search path, from
/// [`attach_closure()`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttachWalk {
    /// Attached packages in lookup order (latest attached first).
    pub packages: Vec<Package>,

    /// Names the walk's environment does not resolve, in the order the walk
    /// met them. What they would have attached in turn is unknown.
    pub unresolved: Vec<String>,

    /// Packages the walk needed `Depends` for but could not read, because
    /// their `DESCRIPTION` is missing or unparseable. They need not be
    /// attached themselves. The walk proceeds without their `Depends`, so it
    /// can miss further attachments.
    pub depends_unknown: Vec<Package>,
}

impl AttachWalk {
    /// Whether the walk resolved every name and every `Depends` it needed
    /// was available.
    pub(crate) fn is_complete(&self) -> bool {
        self.unresolved.is_empty() && self.depends_unknown.is_empty()
    }

    /// The attached packages as search-path layers, in lookup order.
    pub(crate) fn into_layers(self) -> Vec<ImportLayer> {
        self.packages
            .into_iter()
            .map(ImportLayer::Package)
            .collect()
    }

    /// The attached packages' names, in lookup order, for seeding a walk
    /// that runs after this one.
    pub(crate) fn package_names<'db>(
        &self,
        db: &'db dyn SourceDb,
    ) -> impl Iterator<Item = &'db str> + use<'db, '_> {
        self.packages
            .iter()
            .map(move |package| package.name(db).as_str())
    }
}

/// Attach `names` in `environment` in runtime order (first attached first),
/// following R's `library()`: a name already attached is skipped, otherwise
/// the packages [`implied_attach_names()`] lists are attached first,
/// transitively, and then the package itself. Implied names resolve in the
/// same `environment` because R attaches them through the same `.libPaths()`.
///
/// `already_attached` names packages on the search path before the walk
/// starts, such as the search-path tail's packages
/// ([`crate::load_context::SearchPathKind::attached_names()`]). A name listed
/// there, explicit or implied, is skipped without being resolved, so it stays
/// where the caller placed it and never counts as unresolved. R's `library()`
/// likewise returns early for a package already in `search()`, without
/// moving it or attaching its `Depends`.
///
/// A package therefore ranks above its dependencies, a later name above an
/// earlier one, and a package attached earlier keeps the earlier position.
/// Each package appears once, which also stops `Depends` cycles.
///
/// Meta-package members come below the meta-package, although R attaches them
/// from its `.onAttach()`, after the meta-package. Callers walk each band of
/// the lookup order separately. In a file's own load context,
/// [`crate::file_imports::FileLoadLayers::loader_lookup_order()`] seeds the
/// top-level, later-files and function-body walks in runtime order. Each seed
/// includes the tail, loader, earlier files and preceding walks' packages.
/// Sourcing contexts seed the walk over own attaches with only the sourced
/// file's tail, so packages can appear in both own and inherited layers.
///
/// Gaps are reported rather than failing the walk, see [`AttachWalk`].
pub(crate) fn attach_closure<'a, 'n: 'a>(
    db: &'a dyn SourceDb,
    environment: Environment,
    already_attached: &[&'a str],
    names: impl IntoIterator<Item = &'n str>,
) -> AttachWalk {
    attach_closure_with_sites(db, environment, already_attached, names, |_, _| {})
}

/// The same walk, also reporting which explicit attach first introduced each
/// package (including its Depends). Batches are in runtime order, before the
/// final reversal for lookup. A repeated attach contributes an empty batch.
pub(crate) fn attach_closure_with_sites<'a, 'n: 'a>(
    db: &'a dyn SourceDb,
    environment: Environment,
    already_attached: &[&'a str],
    names: impl IntoIterator<Item = &'n str>,
    mut introduced: impl FnMut(usize, &[Package]),
) -> AttachWalk {
    let mut walk = Walk {
        db,
        environment,
        already_attached,
        seen: FxHashSet::default(),
        result: AttachWalk {
            packages: Vec::new(),
            unresolved: Vec::new(),
            depends_unknown: Vec::new(),
        },
    };
    for (site, name) in names.into_iter().enumerate() {
        let start = walk.result.packages.len();
        walk.attach(name);
        introduced(site, &walk.result.packages[start..]);
    }
    let mut result = walk.result;
    result.packages.reverse();
    result
}

struct Walk<'a, 'b> {
    db: &'a dyn SourceDb,
    environment: Environment,
    already_attached: &'b [&'a str],
    seen: FxHashSet<&'a str>,
    /// `packages` is in attach order until [`attach_closure()`] reverses it.
    result: AttachWalk,
}

impl<'a> Walk<'a, '_> {
    /// Recursion depth is bounded by the length of a `Depends` chain because
    /// `seen` is marked before descending.
    fn attach(&mut self, name: &'a str) {
        if self.already_attached.contains(&name) {
            return;
        }
        if !self.seen.insert(name) {
            return;
        }
        let db = self.db;
        let Some(package) = self.environment.package_by_name(db, name) else {
            self.result.unresolved.push(name.to_string());
            return;
        };
        let depends = match package.depends(db) {
            Some(depends) => depends.as_slice(),
            None => {
                self.result.depends_unknown.push(package);
                &[]
            },
        };
        for implied in implied_attach_names(name, depends) {
            self.attach(implied);
        }
        self.result.packages.push(package);
    }
}
