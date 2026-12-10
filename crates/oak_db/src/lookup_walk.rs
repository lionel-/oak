//! Name lookup for one name, walked in one place.
//!
//! [`LookupWalk`] owns the lookup order, which paths are walked, each step's
//! coverage and where each path stops. Readers project what they need from
//! the [`Step`]s it visits and never decide to stop.

use biome_rowan::TextSize;
use oak_semantic::use_def_map::Bindings;
use oak_semantic::ScopeId;

use crate::file_imports::CollationView;
use crate::file_imports::LookupLayer;
use crate::file_resolve::export_claim;
use crate::file_resolve::file_layer_binding;
use crate::file_resolve::resolve_import_layer;
use crate::file_resolve::ExportAccess;
use crate::file_resolve::ExportClaim;
use crate::lookup_counts::count_work;
use crate::use_lookup::EnvironmentSource;
use crate::use_lookup::UseLookup;
use crate::Db;
use crate::Definition;
use crate::File;
use crate::ImportLayer;
use crate::Name;
use crate::Package;

/// Which layers definitely cover the name, so that their path ends there.
/// Scopes, and this file's own top level, cover the name definitely when
/// they bind it on every path, under either rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopRule {
    /// A layer covers the name definitely when its definitions bind the name
    /// on every path through it, or, when it has no definition, when its
    /// export metadata says it binds the name ([`ExportClaim::covers()`]): an
    /// explicit or listed export, or an `importFrom()` of a package that isn't
    /// installed. Pattern and conditional exports, an unindexed `base` and
    /// lazy data are possible bindings.
    Coverage,
    /// A layer covers the name definitely only when it has definitions that
    /// bind the name on every path through it. A layer without definitions
    /// never ends lookup, and export metadata isn't read, so a tracked caller
    /// doesn't depend on the metadata of packages it walks past.
    Definitions,
}

/// How a [`Step`] covers the name at the use, with the step's certainty of
/// being in front of the use already applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Coverage {
    /// The step may bind the name, or may not be in front of the use. Later
    /// steps on the path stay reachable.
    Possible,
    /// The step binds the name on every path and is certainly in front of the
    /// use. Nothing later on the path is queried.
    Definite,
}

impl Coverage {
    fn new(certain: bool, covers: bool) -> Self {
        if certain && covers {
            Coverage::Definite
        } else {
            Coverage::Possible
        }
    }
}

/// Where a [`Step`] sits in the walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Segment {
    /// A non-file scope around the use, shared by every path.
    Lexical,
    /// The loader environment, with this file's own top level at its load
    /// position, shared by every path.
    Environment,
    /// A layer of one path: the file's own fallback context or one sourcing
    /// context.
    Alternative,
}

/// One scope or layer that contributes to the name on a path.
pub(crate) struct Step<'db> {
    pub(crate) segment: Segment,
    /// The definitions that can reach the use from this step, in order. A
    /// `source()` import is replaced by the definitions it forwards to.
    /// Replacement writes are kept as they are.
    pub(crate) candidates: Vec<Definition<'db>>,
    pub(crate) coverage: Coverage,
}

/// The paths that continue after the steps shared by every path, from
/// [`LookupWalk::prefix()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AfterPrefix {
    /// A shared step covers the name definitely, so no path continues and no
    /// layer chain is built.
    Ended,
    Open {
        /// The loader environment doesn't cover the name definitely, so the
        /// file's own fallback context is walked.
        own_fallback: bool,
        /// The file's own top level doesn't bind the name on every path, so
        /// the sourcing contexts are walked. A later loader sibling can
        /// cover the name before the walk reaches this file's top level, and
        /// the sourcing contexts are still excluded then.
        sourcing: bool,
    },
}

/// Lookup of one name, as a sequence of [`Step`]s per path. On each path,
/// every candidate of each reached step is visited, and nothing after the
/// first step that covers the name definitely is queried.
///
/// The steps shared by every path come first: the use's non-file scopes,
/// innermost first, then the loader environment. Then each path walks its
/// own layer chain.
pub(crate) struct LookupWalk<'db> {
    db: &'db dyn Db,
    entry: Entry<'db>,
    rule: StopRule,
}

enum Entry<'db> {
    /// A use, whose lexical scopes, environment and alternatives come from
    /// [`UseLookup`].
    Use(UseLookup<'db>),
    /// A read that sees the end-of-file state of `file`, with no lexical
    /// scopes. The file contributes its end-of-file exports to the loader
    /// environment. The file's own context is its loader fallback
    /// ([`File::loader_fallback()`]) and the sourcing contexts come from
    /// [`File::imports_by_sourcing_file()`], every layer certainly in front.
    EndOfFile { file: File, name: Name<'db> },
}

/// What a step is evaluated from.
enum Position<'db> {
    /// Bindings of `scope` that reach the use: a non-file scope or this file's
    /// own top level.
    Bindings {
        scope: ScopeId,
        bindings: &'db Bindings,
    },
    /// This file's end-of-file exports.
    OwnExports,
    Layer(LookupLayer),
}

impl<'db> LookupWalk<'db> {
    pub(crate) fn at_use(lookup: UseLookup<'db>, rule: StopRule) -> Self {
        Self {
            db: lookup.db(),
            entry: Entry::Use(lookup),
            rule,
        }
    }

    pub(crate) fn at_end_of_file(
        db: &'db dyn Db,
        file: File,
        name: Name<'db>,
        rule: StopRule,
    ) -> Self {
        Self {
            db,
            entry: Entry::EndOfFile { file, name },
            rule,
        }
    }

    /// Visit every step of every path, in lookup order.
    pub(crate) fn run(&self, mut visit: impl FnMut(&Step<'db>)) {
        let after = self.prefix(&mut visit);
        self.alternatives(after, &mut visit);
    }

    /// Visit the steps shared by every path, and say which paths continue.
    pub(crate) fn prefix(&self, visit: &mut impl FnMut(&Step<'db>)) -> AfterPrefix {
        if let Entry::Use(lookup) = &self.entry {
            for (scope, bindings) in lookup.lexical() {
                let position = Position::Bindings { scope, bindings };
                if self.visit_step(Segment::Lexical, position, visit) {
                    return AfterPrefix::Ended;
                }
            }
        }

        let own_bound = self.own_bound();
        let environment_bound = match &self.entry {
            Entry::Use(lookup) => {
                let positions = lookup.environment().map(|source| match source {
                    EnvironmentSource::OwnTopLevel(bindings) => Position::Bindings {
                        scope: ScopeId::from(0),
                        bindings,
                    },
                    EnvironmentSource::Sibling(member) => sibling(member),
                });
                self.environment(positions, visit)
            },
            Entry::EndOfFile { file, .. } => {
                let file = *file;
                let layers = file.cross_file_layers(self.db, CollationView::Deferred);
                let positions = layers.environments.lookup_files().map(|member| {
                    if member == file {
                        Position::OwnExports
                    } else {
                        sibling(member)
                    }
                });
                self.environment(positions, visit)
            },
        };
        if environment_bound && own_bound {
            return AfterPrefix::Ended;
        }
        AfterPrefix::Open {
            own_fallback: !environment_bound,
            sourcing: !own_bound,
        }
    }

    /// Visit the environment's steps until one covers the name definitely,
    /// and return whether one did.
    fn environment(
        &self,
        positions: impl Iterator<Item = Position<'db>>,
        visit: &mut impl FnMut(&Step<'db>),
    ) -> bool {
        for position in positions {
            if self.visit_step(Segment::Environment, position, visit) {
                return true;
            }
        }
        false
    }

    /// Walk each path that continues after the prefix, up to its first step
    /// that covers the name definitely. An ended prefix builds no chain.
    fn alternatives(&self, after: AfterPrefix, visit: &mut impl FnMut(&Step<'db>)) {
        let AfterPrefix::Open {
            own_fallback,
            sourcing,
        } = after
        else {
            return;
        };
        match &self.entry {
            Entry::Use(lookup) => {
                for (_, layers) in lookup.alternatives(own_fallback, sourcing) {
                    self.path(layers.into_iter(), visit);
                }
            },
            Entry::EndOfFile { file, .. } => {
                if own_fallback {
                    let layers = file.loader_fallback(self.db);
                    self.path(layers.iter().map(LookupLayer::certain), visit);
                }
                if sourcing {
                    for layers in file.imports_by_sourcing_file(self.db) {
                        self.path(layers.iter().map(LookupLayer::certain), visit);
                    }
                }
            },
        }
    }

    fn path(&self, layers: impl Iterator<Item = LookupLayer>, visit: &mut impl FnMut(&Step<'db>)) {
        for layer in layers {
            if self.visit_step(Segment::Alternative, Position::Layer(layer), visit) {
                break;
            }
        }
    }

    /// Evaluate `position` and visit its step, if it has one. Returns whether
    /// the step covers the name definitely.
    fn visit_step(
        &self,
        segment: Segment,
        position: Position<'db>,
        visit: &mut impl FnMut(&Step<'db>),
    ) -> bool {
        count_work!(StepEvaluation);
        let Some((candidates, coverage)) = self.evaluate(position) else {
            return false;
        };
        let step = Step {
            segment,
            candidates,
            coverage,
        };
        visit(&step);
        step.coverage == Coverage::Definite
    }

    /// A position's candidates and coverage. `None` for an attach gap
    /// ([`LookupLayer::UnknownAttaches`]), which is not a step.
    fn evaluate(&self, position: Position<'db>) -> Option<(Vec<Definition<'db>>, Coverage)> {
        match position {
            Position::Bindings { scope, bindings } => Some((
                resolve_bindings(self.db, self.file(), scope, bindings),
                Coverage::new(true, !bindings.may_be_unbound()),
            )),
            Position::OwnExports => {
                let file = self.file();
                let name = self.name();
                Some((
                    file.resolve_export(self.db, name),
                    Coverage::new(true, file.export_is_bound(self.db, name)),
                ))
            },
            Position::Layer(layer) => {
                let (layer, certain) = layer.into_visible()?;
                Some(self.evaluate_layer(&layer, certain))
            },
        }
    }

    /// A layer's candidates and its coverage under [`Self::rule`]. Package
    /// definitions bind the name on every path. A file layer's definitions do
    /// when the file binds the name on every path, or at every call of a
    /// [`SourceCallView`](crate::SourceCallView).
    fn evaluate_layer(
        &self,
        layer: &ImportLayer,
        certain: bool,
    ) -> (Vec<Definition<'db>>, Coverage) {
        let name = self.name();
        let (candidates, definite) = match file_layer_binding(self.db, layer, name) {
            Some(binding) => (binding.definitions, binding.definite),
            None => (resolve_import_layer(self.db, layer, name), true),
        };
        let covers = match self.rule {
            _ if !candidates.is_empty() => definite,
            // Export metadata is read only for a layer that can end the path.
            StopRule::Coverage => certain && undefined_layer_covers(self.db, layer, name),
            StopRule::Definitions => false,
        };
        (candidates, Coverage::new(certain, covers))
    }

    fn own_bound(&self) -> bool {
        match &self.entry {
            Entry::Use(lookup) => lookup
                .top_level()
                .is_some_and(|bindings| !bindings.may_be_unbound()),
            Entry::EndOfFile { file, name } => file.export_is_bound(self.db, *name),
        }
    }

    fn file(&self) -> File {
        match &self.entry {
            Entry::Use(lookup) => lookup.file(),
            Entry::EndOfFile { file, .. } => *file,
        }
    }

    fn name(&self) -> Name<'db> {
        match &self.entry {
            Entry::Use(lookup) => lookup.name(),
            Entry::EndOfFile { name, .. } => *name,
        }
    }
}

fn sibling<'db>(member: File) -> Position<'db> {
    Position::Layer(LookupLayer::Import {
        layer: ImportLayer::File(member),
        certain: true,
    })
}

/// The definitions of `bindings` in `scope`, with `source()` imports
/// forwarded to the sourced file's definitions.
fn resolve_bindings<'db>(
    db: &'db dyn Db,
    file: File,
    scope: ScopeId,
    bindings: &Bindings,
) -> Vec<Definition<'db>> {
    bindings
        .definitions()
        .iter()
        .flat_map(|&def_id| file.resolve_definition(db, scope, def_id))
        .collect()
}

/// Whether a layer that resolves no definition of `name` still binds it,
/// from its package's export metadata ([`ExportClaim::covers()`]), without
/// routes. False for file layers.
fn undefined_layer_covers(db: &dyn Db, layer: &ImportLayer, name: Name) -> bool {
    let text = name.text(db).as_str();
    let covers = |package: Package, access: ExportAccess| {
        export_claim(db, package, text, access).is_some_and(ExportClaim::covers)
    };
    match layer {
        ImportLayer::File(_) | ImportLayer::SourcingFile(_) => false,
        ImportLayer::Import(package) => covers(*package, ExportAccess::Import),
        ImportLayer::Package(package) => covers(*package, ExportAccess::Attach),
        ImportLayer::From(importer) => {
            let Some(source) = importer.imported_from(db).get(text) else {
                return false;
            };
            match importer.dependency(db, source) {
                Some(package) => covers(package, ExportAccess::ImportFrom),
                // Reported as `SupplierEvidence::UnknownPackage`, which covers
                // the name.
                None => true,
            }
        },
    }
}

/// What a cursor at an offset looks up, from [`File::cursor_lookup()`].
pub(crate) enum CursorLookup<'db> {
    /// The cursor is on a use.
    Use(UseLookup<'db>),
    /// The cursor is on a binding's own name, a definition site rather than a
    /// use. It resolves to that binding without lookup, like rust-analyzer
    /// and ty.
    DefinitionSite(Option<Definition<'db>>),
}

impl File {
    /// What a cursor at `offset` looks up. `None` when `offset` is not on a
    /// name.
    pub(crate) fn cursor_lookup<'db>(
        self,
        db: &'db dyn Db,
        offset: TextSize,
    ) -> Option<CursorLookup<'db>> {
        let index = self.semantic_index(db);
        let Some((scope, use_id, _)) = index.use_at(offset) else {
            let (scope, def_id, _) = index.definition_at(offset)?;
            return Some(CursorLookup::DefinitionSite(
                self.definition(db, scope, def_id),
            ));
        };
        Some(CursorLookup::Use(self.use_lookup(db, scope, use_id)))
    }
}
