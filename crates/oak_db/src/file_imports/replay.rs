//! First positions on the search path. Expand a view once, then project its
//! positions for each name that reaches the attach band.

use std::sync::Arc;

use biome_rowan::TextSize;
use oak_semantic::semantic_index::AttachRegion;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::SemanticCallKind;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::semantic_index::SourceRank;
use oak_semantic::semantic_index::UseKind;
use oak_semantic::UseId;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use super::AttachView;
use super::CollationView;
use super::ImportView;
use super::InheritedLayers;
use super::LookupLayer;
use crate::load_context::search_path_kind;
use crate::lookup_walk::Coverage;
use crate::package_resolve::Binding;
use crate::search::attach_closure;
use crate::Db;
use crate::File;
use crate::ImportLayer;
use crate::Name;
use crate::Package;

/// A possible first position. A local eager candidate and a visible repeat
/// keep their package values. A call missing from the ordinary deferred band
/// or a caller's band (even a pinned caller's) is opaque: navigation reads
/// the supplier, but inference gets `Unknown` without depending on which
/// package might bind the name. An intervening import that can win only via
/// such a dropped position likewise keeps its coverage but not its value.
#[derive(Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) enum PossibleSupplier<'db> {
    Known(Package),
    Dropped(AttachSupplier<'db>),
}

/// A slot in a name's projection. Navigation depends on the package field;
/// inference only needs to know whether the slot covers this use.
#[salsa::tracked]
pub(crate) struct AttachSupplier<'db> {
    #[tracked]
    #[returns(copy)]
    pub(crate) package: Package,
    #[returns(copy)]
    pub(crate) binds: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ReplayContext {
    Loader,
    Caller(File, CallerView),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CallerView {
    Pinned(SourceRank),
    /// The target determines which branch can have sourced it.
    Deferred(File),
    Whole,
}

/// The ordinary path weakens the direct whole-file alternative, but
/// lifts an ancestor's whole-file attaches as a certain merged band.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CallerBand {
    Selected,
    Whole,
    LiftedWhole,
}

/// Ranks with the same eligible calls share the expansion and the name
/// projections. Per caller there is at most one selection per pinned rank,
/// one merged and one deferred selection per target, and two whole views.
/// Slot ordinals can change on edits. Intern these selections and replay
/// keys inside tracked queries after reading the index, so Salsa can reuse
/// their low-durability slots rather than pinning each old selection.
#[salsa::interned]
struct CallerCalls<'db> {
    #[returns(ref)]
    calls: Vec<Occurrence>,
    #[returns(copy)]
    band: CallerBand,
}

/// At most one key per distinct local use view and caller selection (or
/// loader), shared across names and independent of byte offsets.
#[salsa::interned]
struct ReplayKey<'db> {
    #[returns(copy)]
    file: File,
    #[returns(copy)]
    caller: Option<(File, CallerCalls<'db>)>,
    #[returns(copy)]
    view: CollationView,
    #[returns(ref)]
    calls: Vec<Occurrence>,
}

#[salsa::tracked]
impl<'db> File {
    /// Keep the untracked entry points keyed by use and context, not by
    /// changing attach ordinals. Reading the index before interning also
    /// makes the supplier query's argument tuple eligible for slot reuse.
    #[salsa::tracked(returns(deref))]
    pub(crate) fn attach_layers(
        self,
        db: &'db dyn Db,
        scope: ScopeId,
        use_id: UseId,
        context: ReplayContext,
    ) -> Arc<[LookupLayer<'db>]> {
        let index = self.semantic_index(db);
        let site = &index.uses(scope)[use_id];
        let name = Name::new(db, index.symbols(scope).symbol(site.symbol()).name());
        self.attach_layers_at(db, scope, site.range().start(), name, site.kind(), context)
    }
}

impl File {
    /// A declaration can evaluate a head without publishing a use. Project
    /// exactly the same replay for that head's scope, position and use kind.
    pub(crate) fn attach_layers_at<'db>(
        self,
        db: &'db dyn Db,
        scope: ScopeId,
        offset: TextSize,
        name: Name<'db>,
        kind: UseKind,
        context: ReplayContext,
    ) -> Arc<[LookupLayer<'db>]> {
        let index = self.semantic_index(db);
        let view = ImportView::in_scope(index, scope, offset);
        let calls = eligible(index, view.attaches);
        let caller = match context {
            ReplayContext::Loader => None,
            ReplayContext::Caller(file, view) => Some((file, file.caller_attach_view(db, view))),
        };
        let key = ReplayKey::new(db, self, caller, view.collation, calls);
        Arc::clone(attach_suppliers(db, key, name, kind))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Occurrence {
    slot: usize,
    visible: bool,
}

fn eligible(index: &SemanticIndex, view: AttachView) -> Vec<Occurrence> {
    if !index.has_attaches() {
        return Vec::new();
    }
    let candidates = match view {
        AttachView::Eager(offset) => index
            .attach_candidates_at_start(offset)
            .collect::<FxHashSet<_>>(),
        _ => FxHashSet::default(),
    };
    index
        .attach_calls()
        .filter_map(|(slot, call)| {
            let SemanticCallKind::Attach { package, region } = call.kind() else {
                return None;
            };
            let visible = view.sees(index, call, region);
            let possible = match view {
                AttachView::Eager(_) => candidates.contains(&(package.as_str(), call.range())),
                _ => view.sees(index, call, &AttachRegion::Unconditional),
            };
            (visible || possible).then_some(Occurrence { slot, visible })
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Strength {
    Certain,
    /// A known value at a possible position.
    Possible,
    /// Not visible in the ordinary band for this view.
    Dropped,
    /// Ordinary whole-file alternative of an unpinned eager call.
    Whole,
}

#[derive(Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
enum Event {
    Package {
        package: Package,
        strength: Strength,
        /// Misses follow the ordinary consultations, not every possible
        /// first position. An eager wrapper of an unread closure is also
        /// consulted, even though its dependencies remain unknown.
        consult: bool,
    },
    Gap,
}

/// Bands in lookup order: the child's own attaches, then each caller's
/// own attaches, its inherited bands and finally its cross-file attaches.
/// First positions and repeats are independent in each band.
#[derive(Default, PartialEq, Eq, salsa::SalsaValue)]
struct Replay {
    bands: Vec<Band>,
}

/// Positions within one band, deepest first.
#[derive(Clone, Default, PartialEq, Eq, salsa::SalsaValue)]
struct Band {
    events: Vec<Event>,
}

impl Band {
    /// R leaves an attached package where it first entered. When a later
    /// call makes attachment certain, the earliest possible position is
    /// the floor: only intervening packages can compete with this one.
    fn push(&mut self, package: Package, mut strength: Strength, consult: bool) {
        let mut repeated = false;
        for prior in &mut self.events {
            let Event::Package {
                package: other,
                strength: position,
                ..
            } = prior
            else {
                continue;
            };
            if package != *other {
                continue;
            }
            if *position == Strength::Certain {
                return;
            }
            if strength == Strength::Certain {
                *position = if repeated {
                    Strength::Possible
                } else {
                    Strength::Certain
                };
            }
            repeated = true;
        }
        if repeated && strength == Strength::Certain {
            strength = Strength::Possible;
        }
        self.events.push(Event::Package {
            package,
            strength,
            consult,
        });
    }
}

/// Project a band in first-attach order. Only suppliers of this name
/// separate two possible positions of the same package.
fn project_band<'db>(
    db: &'db dyn Db,
    events: &[Event],
    name: Name<'db>,
    kind: UseKind,
    view: CollationView,
    layers: &mut Vec<LookupLayer<'db>>,
) {
    let start = layers.len();
    let mut last = None;
    let mut floors = FxHashMap::default();
    for &event in events {
        let Event::Package {
            package,
            strength,
            consult,
        } = event
        else {
            layers.push(LookupLayer::UnknownAttaches);
            last = None;
            continue;
        };
        let binding = package.possible_attach_evidence(db, name);
        let binds = Coverage::of(false, binding, kind).is_some();
        // Dataset evidence survives even when the callee skips the binding.
        if !binds && binding != Binding::LazyData {
            if consult {
                layers.push(LookupLayer::Consulted(AttachSupplier::new(
                    db, package, false,
                )));
            }
            continue;
        }
        if binds {
            // Cross-file layers already include the ordinary visits in
            // lookup order. Collapse only alternative first positions.
            if last == Some(package) && strength != Strength::Certain {
                continue;
            }
            last = Some(package);
            if view == CollationView::Deferred {
                if strength == Strength::Certain {
                    floors.insert(package, layers.len());
                } else if let Some(&floor) = floors.get(&package) {
                    hide_intervening_values(&mut layers[floor + 1..]);
                }
            }
        }
        layers.push(match strength {
            Strength::Certain | Strength::Whole => {
                LookupLayer::import(ImportLayer::Package(package), strength == Strength::Certain)
            },
            Strength::Possible => LookupLayer::PossibleAttach(PossibleSupplier::Known(package)),
            Strength::Dropped => LookupLayer::PossibleAttach(PossibleSupplier::Dropped(
                AttachSupplier::new(db, package, binds),
            )),
        });
    }
    layers[start..].reverse();
}

/// A lazy head keeps the visible repeat's signature. An intervening
/// package can win only through a dropped call. Its binding still stops
/// lookup, but its value contributes only uncertainty.
fn hide_intervening_values(layers: &mut [LookupLayer]) {
    for layer in layers {
        if let LookupLayer::Import {
            layer: ImportLayer::Package(package),
            certain: true,
            ..
        } = layer
        {
            *layer = LookupLayer::OpaqueImport(*package);
        }
    }
}

// Only finished lookups reach these queries: navigation, inference and
// supplier reports (including package_argument_hints via callee_domains).
// Index construction never calls them. No pending-source or type query
// is needed to establish coverage.
/// Suppliers, ordinary consulted packages and gaps for one name, in
/// lookup order.
#[salsa::tracked(returns(ref))]
fn attach_suppliers<'db>(
    db: &'db dyn Db,
    key: ReplayKey<'db>,
    name: Name<'db>,
    kind: UseKind,
) -> Arc<[LookupLayer<'db>]> {
    let replay = attach_replay(db, key);
    let view = key.view(db);
    let mut layers = Vec::new();
    for band in &replay.bands {
        project_band(db, &band.events, name, kind, view, &mut layers);
    }
    layers.into()
}

#[salsa::tracked(returns(ref))]
fn attach_replay<'db>(db: &'db dyn Db, key: ReplayKey<'db>) -> Replay {
    let caller = key.caller(db);
    let mut replay = Replay::default();
    let local = key.file(db).expand_calls(
        db,
        key.calls(db),
        key.view(db),
        caller.is_none(),
        CallerBand::Selected,
    );
    replay.bands.push(local);
    if let Some(caller) = caller {
        replay.inherit(db, caller, key.view(db));
    }
    replay
}

#[salsa::tracked]
impl<'db> File {
    /// Select eligible occurrences without expanding any package closures.
    /// A pinned rank matters only for selection, not for the replay key.
    #[salsa::tracked(returns(copy))]
    fn caller_attach_view(self, db: &'db dyn Db, view: CallerView) -> CallerCalls<'db> {
        let index = self.semantic_index(db);
        if !index.has_attaches() {
            return CallerCalls::new(db, Vec::new(), CallerBand::Selected);
        }
        let offset_at = |rank| self.source_attach_offsets(db).get(&rank).copied();
        let calls = match view {
            CallerView::Pinned(rank) => offset_at(rank).map_or_else(Vec::new, |offset| {
                eligible(index, AttachView::Eager(offset))
            }),
            CallerView::Deferred(child) => {
                let mut calls = eligible(index, AttachView::Eof);
                let edge = self.sourcing_edge_to(db, child, CollationView::Deferred);
                if let Some(offset) = edge.first_rank().and_then(offset_at) {
                    // Earlier calls must reach this site. At the same offset
                    // are the attaches forwarded by this call, including
                    // sourceDir() siblings. Later calls lack branch membership
                    // and can include a call in the other arm.
                    let before = eligible(index, AttachView::Eager(offset));
                    calls.retain(|call| {
                        index.semantic_calls()[call.slot].range().start() >= offset ||
                            before
                                .binary_search_by_key(&call.slot, |entry| entry.slot)
                                .is_ok()
                    });
                }
                calls
            },
            CallerView::Whole => eligible(index, AttachView::Anywhere),
        };
        let band = if view == CallerView::Whole {
            CallerBand::Whole
        } else {
            CallerBand::Selected
        };
        CallerCalls::new(db, calls, band)
    }

    /// All visible and possible caller events, shared across targets and
    /// call sites with the same prefix.
    #[salsa::tracked(returns(ref))]
    fn caller_attach_events(self, db: &'db dyn Db, calls: CallerCalls<'db>) -> Band {
        self.expand_calls(
            db,
            calls.calls(db),
            CollationView::Deferred,
            false,
            calls.band(db),
        )
    }

    /// All eager call offsets keyed by rank, one per call even for sourceDir().
    #[salsa::tracked(returns(ref))]
    fn source_attach_offsets(self, db: &'db dyn Db) -> FxHashMap<SourceRank, TextSize> {
        let index = self.semantic_index(db);
        let mut offsets = FxHashMap::default();
        let mut previous = None;
        for site in self.source_sites(db) {
            let offset = site.offset();
            if previous == Some(offset) {
                continue;
            }
            previous = Some(offset);
            if let Some(rank) = index.source_rank(offset) {
                offsets.insert(rank, offset);
            }
        }
        offsets
    }
}

impl InheritedLayers {
    /// A lifted caller contributes one band, not one alternative per call.
    /// Like `PinnedCalls::attaches`, take the union in source order. A
    /// whole-file contribution includes even calls in lazy bodies.
    fn lifted_calls<'db>(&self, db: &'db dyn Db) -> CallerCalls<'db> {
        if self.caller_view == CallerView::Whole {
            let whole = self.file.caller_attach_view(db, self.caller_view);
            return CallerCalls::new(db, whole.calls(db).clone(), CallerBand::LiftedWhole);
        }
        if self.calls.is_empty() {
            return self.file.caller_attach_view(db, self.caller_view);
        }
        let mut slots = FxHashMap::default();
        for call in &self.calls {
            for occurrence in self.file.caller_attach_view(db, call.view).calls(db) {
                let visible = slots.entry(occurrence.slot).or_insert(false);
                *visible |= occurrence.visible;
            }
        }
        let mut calls: Vec<_> = slots
            .into_iter()
            .map(|(slot, visible)| Occurrence { slot, visible })
            .collect();
        calls.sort_unstable_by_key(|call| call.slot);
        CallerCalls::new(db, calls, CallerBand::Selected)
    }
}

impl Replay {
    /// Match `build_inherited_layers`: the caller's loader and collation
    /// attaches follow every band lifted from its callers.
    fn inherit<'db>(
        &mut self,
        db: &'db dyn Db,
        caller: (File, CallerCalls<'db>),
        view: CollationView,
    ) {
        enum Pending<'db> {
            Caller(File, CallerCalls<'db>),
            CrossFile(File),
        }
        let mut seen = FxHashSet::default();
        let mut pending = vec![Pending::Caller(caller.0, caller.1)];
        while let Some(next) = pending.pop() {
            let (file, calls) = match next {
                Pending::Caller(file, calls) => (file, calls),
                Pending::CrossFile(file) => {
                    self.push_cross_file(db, file, view);
                    continue;
                },
            };
            if file.sourcing_edges(db).has_attaches() {
                self.bands
                    .push(file.caller_attach_events(db, calls).clone());
            }
            pending.push(Pending::CrossFile(file));
            for site in file.listed_layers(db, view).iter().rev() {
                // A diamond repeats the ordinary supplier evidence from
                // its shared ancestor. With no ordinary layers, visit a
                // shared prefix only once, not once per path through it.
                let calls = site.lifted_calls(db);
                if !site.attaches.layers().is_empty() || seen.insert((site.file, calls)) {
                    pending.push(Pending::Caller(site.file, calls));
                }
            }
        }
    }

    fn push_cross_file(&mut self, db: &dyn Db, file: File, view: CollationView) {
        let cross = file.cross_file_layers(db, view).attaches();
        let mut band = Band::default();
        // Already in lookup order, including repeats across collation runs.
        for layer in cross.layers().iter().rev() {
            if let ImportLayer::Package(package) = layer {
                band.events.push(Event::Package {
                    package: *package,
                    strength: Strength::Certain,
                    consult: true,
                });
            }
        }
        if !band.events.is_empty() {
            self.bands.push(band);
        }
    }
}

impl File {
    fn expand_calls(
        self,
        db: &dyn Db,
        calls: &[Occurrence],
        view: CollationView,
        loader: bool,
        caller: CallerBand,
    ) -> Band {
        let mut band = Band::default();
        let index = self.semantic_index(db);
        let context = loader.then(|| self.cross_file_layers(db, view));
        let mut attached = match context {
            Some(context) => context.attached_before_own(db),
            None => search_path_kind(db, self).attached_names().to_vec(),
        };
        let environment = self.environment(db);
        let mut unread = false;
        let mut expand = |name, visible: bool, consulted: bool| {
            let walk = attach_closure(db, environment, &attached, [name]);
            // The ordinary band keeps the known packages of an incomplete
            // visible walk. Only an uncertain call adds a new gap that can
            // change a later package's first position.
            let gap = !visible && !walk.is_complete();
            if gap {
                band.events.push(Event::Gap);
            }
            let strength = if caller == CallerBand::Whole {
                Strength::Whole
            } else if !visible && view == CollationView::Deferred {
                Strength::Dropped
            } else if !visible || unread {
                Strength::Possible
            } else {
                Strength::Certain
            };
            if visible {
                attached.extend(walk.package_names(db));
            }
            let consult = consulted || (gap && view == CollationView::Eager);
            for package in walk.packages.into_iter().rev() {
                band.push(package, strength, consult);
            }
            unread |= gap;
        };
        // The later collation run comes between top-level and body attaches.
        for body in [false, true] {
            if let Some(context) = context.filter(|_| body) {
                for package in &context.later.run.names {
                    expand(package.as_str(), true, true);
                }
            }
            for &Occurrence { slot, visible } in calls {
                // An old view can be revalidated after the file lost a call.
                let Some(call) = index.semantic_calls().get(slot) else {
                    continue;
                };
                if index.scope_is_eager(call.scope()) == body {
                    continue;
                }
                if let SemanticCallKind::Attach { package, region } = call.kind() {
                    // The ordinary whole-file view consults every body
                    // attach, even in a conditional. Only eager conditional
                    // misses are omitted from its package list on replay.
                    let consulted = visible &&
                        (caller == CallerBand::Selected ||
                            body ||
                            matches!(region, AttachRegion::Unconditional));
                    expand(package.as_str(), visible, consulted);
                }
            }
        }
        band
    }
}
