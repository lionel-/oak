//! The scan's flow state: the bindings each frame holds on the paths reaching
//! the current point.

use std::borrow::Cow;
use std::rc::Rc;

use aether_syntax::RSyntaxNode;
use biome_rowan::TextRange;
use rustc_hash::FxHashMap;

use super::ScanOrder;
use crate::effects::EffectSite;
use crate::effects::Lookups;
use crate::effects::StaticValue;
use crate::name_set::NameSet;
use crate::semantic_index::builder::attaches::FlowAttaches;
use crate::semantic_index::builder::body_names::BodyNames;
use crate::semantic_index::builder::control::Snapshot;
use crate::semantic_index::builder::effects_resolve::DeferredCall;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::FrameCoverage;
use crate::semantic_index::ScopeKind;
use crate::semantic_index::UseKind;
use crate::use_def_map::WriteFlow;
use crate::value_eval::within_budget;

/// Escaped names retain their source spelling in the scan. For example,
/// `"\x70" <- v` writes `p`, not the name the scan records, and
/// `` `\x70` `` reads `p`. Such a spelling never holds a value, and writing
/// it is an unknown write.
pub(super) fn names_unknown_binding(name: &str) -> bool {
    name.contains('\\')
}

/// A static value past the folding budget keeps only its lookups.
pub(super) fn within_value_budget(value: FlowValue) -> FlowValue {
    match value {
        FlowValue::Static(data) if !within_budget(data.value()) => {
            FlowValue::Other(CalleeKind::NonFunction, data.into_lookups())
        },
        value => value,
    }
}

/// The scan tracks each frame separately. A block can bind a name on some
/// paths and leave lookup to the caller on others. Keeping the value in each
/// frame lets a read join just the bindings it can reach.
///
/// It's the scan's own flow state, a coarse variant of the walk's use-def map,
/// which isn't built yet. `is_bound` answers "is this name definitely bound
/// here?" so the scan can tell whether a callee is shadowed and decide whether a
/// call is NSE. A conditional shadow drops out here, so it falls through to the
/// effect and the walk records the ambiguity. `static_value()` supplies
/// values and evaluation lookups for identifier reads.
///
/// Possibly bound names, vetoes and the hook-order uncertainty accumulate along
/// each path. Joins take their union. When a region may share the caller's
/// frame, the caller keeps these facts without assuming the region ran.
#[derive(Clone)]
pub(in crate::semantic_index::builder) struct FlowState {
    /// Lookup starts at the last frame and works outward. The file scan
    /// starts with the file frame. A lazy body starts with its inherited
    /// bindings and an empty frame of its own. Each eager `Nested` block
    /// adds a frame.
    /// Snapshots share frames until a write copies the affected frame.
    chain: Vec<Rc<FrameBindings>>,
    /// Hook order is unknown, so a sibling hook may have rebound a callee.
    unordered_hooks: bool,
    /// The global writes of the helper being evaluated that reach this path
    /// (see [`WriteFlow`]). Keep them with the bindings so snapshots, swaps
    /// and joins carry both.
    pub(in crate::semantic_index::builder) writes: WriteFlow,
}

impl Default for FlowState {
    fn default() -> Self {
        Self {
            chain: vec![Rc::default()],
            unordered_hooks: false,
            writes: WriteFlow::default(),
        }
    }
}

/// What the scan knows about the bindings of one frame.
#[derive(Clone, Default)]
pub(super) struct FrameBindings {
    /// The frame a [`KnownFunction`] names when it was defined here. The
    /// level holding a lazy body's inherited bindings has the default id,
    /// which names no frame.
    pub(super) id: FrameId,
    /// The scope to report in [`LocalLookup::skipped`]. A lazy body's
    /// inherited bindings share one level with no single scope. Their
    /// kinds are unknown, so lookup doesn't skip them.
    pub(super) scope: Option<WrittenScope>,
    names: NameBoundness,
    /// Values on paths where this frame binds the name. A missing entry for
    /// a bound name means [`FlowValue::unknown()`], not that lookup should
    /// continue in the parent.
    values: FxHashMap<String, FlowValue>,
    /// Boundness alone can't settle a bare call. Lookup skips a known
    /// non-function and continues in the enclosing frame.
    pub(super) callees: FxHashMap<String, CalleeBinding>,
    /// Names that hold no value for the rest of the frame, because a write
    /// to them may run later than the scan sees it. Unknown targets are
    /// recorded for export completeness, not as lexical vetoes.
    pub(super) lazy_targets: NameSet,
    /// Names that may have been written outside this frame. Even a private
    /// block must invalidate these names in its parent when it ends.
    pub(super) untracked_writes: NameSet,
}

/// A frame of the current scan unit that a write can land in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TrackedFrame {
    /// The innermost frame on the current path.
    Current,
    /// The outermost frame. In the file scan this is the destination of a
    /// global `source()` from a script block. In a lazy body it holds the
    /// inherited bindings, not the file's live state.
    File,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BindingStatus {
    /// Bound or written on some path reaching the current point.
    MaybeBound,
    /// Bound on every path reaching the current point.
    DefinitelyBound,
}

/// Whether each name is bound on some or every path reaching the current
/// point.
///
/// The state of the file tracks every name, and a name without an entry is
/// unbound. The state of a lazy body may instead track only a domain of
/// [`BodyNames`], the names that the body, or a lazy body enclosing it, can
/// ask about, so capturing its seed copies the boundness of these alone
/// rather than of every earlier name in the file (see
/// [`NameBoundness::seed()`]). Any other name without an entry may be bound:
/// the body inherits its boundness, which the seed does not know. This is
/// also the conservative answer. A callee through a possibly bound name is
/// uncertain, so the scan never trusts an imported function that an
/// inherited binding may shadow, nor treats an inherited binding as a
/// certain local function.
#[derive(Clone, Default)]
struct NameBoundness {
    /// Names bound or written on some path reaching the current point.
    entries: FxHashMap<String, BindingStatus>,
    /// The names tracked exactly, or every name for `None`.
    domain: Option<Rc<BodyNames>>,
}

/// A seed copies every entry of the enclosing state when its body has at
/// least this many bytes per entry, and otherwise collects the body's names
/// (see [`NameBoundness::seed()`]). Copying an entry allocates its name and
/// hashes it into a new table, while collecting reads every token of the
/// body and allocates each distinct name. The ratio is approximate: package
/// code indexes equally fast with ratios from 4 to 16.
const BODY_BYTES_PER_COPIED_ENTRY: usize = 8;

impl NameBoundness {
    fn get(&self, name: &str) -> Option<BindingStatus> {
        if let Some(boundness) = self.entries.get(name) {
            return Some(*boundness);
        }
        match &self.domain {
            Some(domain) if !domain.contains(name) => Some(BindingStatus::MaybeBound),
            _ => None,
        }
    }

    fn bind(&mut self, name: String) {
        self.entries.insert(name, BindingStatus::DefinitelyBound);
    }

    fn mark_possible(&mut self, name: &str) {
        if !self.entries.contains_key(name) {
            self.entries
                .insert(name.to_string(), BindingStatus::MaybeBound);
        }
    }

    /// The boundness the lazy `body` defined at the current point inherits.
    ///
    /// Copy every entry when there are few for the body's length, otherwise
    /// only those of the body's names. Either way a seed costs time at most
    /// proportional to its body's length, so capturing every seed of a file
    /// costs at most the summed length of its lazy bodies, where copying
    /// every entry would be quadratic in its number of definitions.
    fn seed(&self, body: &RSyntaxNode) -> NameBoundness {
        let body_len = usize::from(body.text_trimmed_range().len());
        if self.entries.len() * BODY_BYTES_PER_COPIED_ENTRY <= body_len {
            return self.clone();
        }
        self.restrict(Rc::new(BodyNames::collect(body)))
    }

    /// This boundness for only the names in `domain`.
    fn restrict(&self, domain: Rc<BodyNames>) -> NameBoundness {
        let entries = domain
            .iter()
            .filter_map(|name| Some((name.to_string(), self.get(name)?)))
            .collect();
        NameBoundness {
            entries,
            domain: Some(domain),
        }
    }

    /// Join another path's boundness in the same scan unit: a name stays
    /// definitely bound only if it is on both paths.
    fn join(&mut self, other: NameBoundness) {
        let mut other = other.entries;
        for (name, boundness) in &mut self.entries {
            if other.remove(name) != Some(BindingStatus::DefinitelyBound) {
                *boundness = BindingStatus::MaybeBound;
            }
        }
        self.entries.extend(
            other
                .into_keys()
                .map(|name| (name, BindingStatus::MaybeBound)),
        );
    }

    /// Mark as possibly bound every name `owner` may bind.
    fn inherit_possible(&mut self, owner: &NameBoundness) {
        for name in owner.entries.keys() {
            self.mark_possible(name);
        }

        // `owner` may also bind any name outside its domain.
        let Some(theirs) = &owner.domain else {
            return;
        };
        match self.domain.clone() {
            None => self.domain = Some(Rc::clone(theirs)),
            Some(mine) if Rc::ptr_eq(&mine, theirs) => {},
            Some(mine) => {
                for name in mine.iter().filter(|name| !theirs.contains(name)) {
                    self.mark_possible(name);
                }
            },
        }
    }
}

/// What a lazy body inherits from its definition point: the boundness of
/// each name it can ask about (see [`NameBoundness`]) and uncertainty about hook
/// order, which make callees uncertain in the body too.
///
/// Names may be rebound before the body runs, so it inherits no values.
/// It inherits no vetoes either. They come from writes that may run later in
/// the defining frame (call arguments, defaults), and a function body or
/// `reactive()` body runs in a frame of its own, whose local bindings those
/// writes can't reach. A hook that runs in the defining frame gets the
/// owner's vetoes back from `inherit_restrictions()`.
pub(super) struct InheritedBindings {
    names: NameBoundness,
    unordered_hooks: bool,
}

/// The bindings of one name that can reach this point in a single frame.
/// `definite` describes presence, not the kinds of the values when present.
#[derive(Clone)]
pub(super) struct CalleeBinding {
    definite: bool,
    pub(super) kind: CalleeKind,
    site: EffectSite,
    /// The last definite write, only if every path agrees on its site.
    last_write: Option<TextRange>,
    competitor: Option<EffectSite>,
    pub(super) producers: Lookups,
}

impl CalleeBinding {
    fn new(kind: CalleeKind, site: EffectSite) -> Self {
        Self {
            definite: true,
            kind,
            site,
            last_write: None,
            competitor: kind.competes(UseKind::Function).then_some(site),
            producers: Lookups::default(),
        }
    }

    fn join(&mut self, other: Self) {
        self.competitor = EffectSite::prefer_witness(self.competitor, other.competitor);
        if self.site.witness().is_none() {
            self.site = other.site;
        }
        if self.last_write != other.last_write {
            self.last_write = None;
        }
        self.definite &= other.definite;
        self.kind = self.kind.join(other.kind);
        self.producers = std::mem::take(&mut self.producers).join(other.producers);
    }
}

impl FrameBindings {
    /// The frame holding what a lazy body inherits: each name with its
    /// boundness, of unknown kind and value.
    fn inherited(names: NameBoundness) -> Self {
        let callees = names
            .entries
            .iter()
            .map(|(name, status)| {
                let mut binding = CalleeBinding::new(CalleeKind::Unknown, EffectSite::Unconfirmed);
                binding.definite = *status == BindingStatus::DefinitelyBound;
                (name.clone(), binding)
            })
            .collect();
        Self {
            names,
            callees,
            ..Self::default()
        }
    }

    fn bind(&mut self, name: String, value: FlowValue, site: EffectSite) {
        let mut binding = CalleeBinding::new(value.kind(), site);
        binding.last_write = site.witness();
        if binding.kind.skips(UseKind::Function) {
            binding.producers = value.lookups().clone();
        }
        self.callees.insert(name.clone(), binding);
        self.write(name, value);
    }

    /// As in [`Self::bind()`], keep `producers` only when a bare call can
    /// skip this binding. The skip depends on the lookups that established
    /// `kind` even though the write itself is only possible.
    pub(super) fn possible_write(
        &mut self,
        name: &str,
        kind: CalleeKind,
        site: EffectSite,
        producers: Lookups,
    ) {
        let mut binding = CalleeBinding::new(kind, site);
        if binding.kind.skips(UseKind::Function) {
            binding.producers = producers;
        }
        self.names.mark_possible(name);
        self.values.remove(name);
        self.include(name, binding);
    }

    fn write(&mut self, name: String, value: FlowValue) {
        if value.is_unknown() {
            self.values.remove(&name);
        } else {
            self.values.insert(name.clone(), value);
        }
        self.names.bind(name);
    }

    /// Join a possible overwrite with the previous alternatives. It cannot
    /// make a previously absent name definite or unbind an existing one.
    fn include(&mut self, name: &str, mut binding: CalleeBinding) {
        binding.last_write = None;
        if let Some(previous) = self.callees.get_mut(name) {
            binding.definite = true;
            previous.join(binding);
        } else {
            binding.definite = false;
            self.callees.insert(name.to_string(), binding);
        }
    }

    fn join(&mut self, other: FrameBindings) {
        let FrameBindings {
            id,
            scope,
            names,
            values,
            callees,
            lazy_targets,
            untracked_writes,
        } = other;
        stdext::soft_assert!(self.id == id);
        stdext::soft_assert!(self.scope == scope);
        self.join_values(&names, values);
        self.join_callees(callees);
        self.names.join(names);
        self.lazy_targets.extend(lazy_targets);
        self.untracked_writes.extend(untracked_writes);
    }

    /// An unbound path contributes no value to this frame. Lookup on that
    /// path continues in the parent at read time. A bound path with no
    /// recorded value contributes [`FlowValue::unknown()`] instead.
    ///
    /// Join `self` first because the union of lookups keeps the first
    /// record for each call site.
    fn join_values(
        &mut self,
        other_names: &NameBoundness,
        mut other: FxHashMap<String, FlowValue>,
    ) {
        self.values.retain(|name, value| {
            let other_value = match other.remove(name) {
                Some(other_value) => other_value,
                None if other_names.get(name).is_some() => FlowValue::unknown(),
                None => return true,
            };
            *value = std::mem::replace(value, FlowValue::unknown()).join(other_value);
            !value.is_unknown()
        });

        for (name, other_value) in other {
            let value = if self.names.get(&name).is_some() {
                FlowValue::unknown().join(other_value)
            } else {
                other_value
            };
            if !value.is_unknown() {
                self.values.insert(name, value);
            }
        }
    }

    fn join_callees(&mut self, mut other: FxHashMap<String, CalleeBinding>) {
        for (name, binding) in &mut self.callees {
            if let Some(right) = other.remove(name) {
                binding.join(right);
            } else {
                binding.definite = false;
                binding.last_write = None;
            }
        }
        for (name, mut binding) in other {
            binding.definite = false;
            binding.last_write = None;
            self.callees.insert(name, binding);
        }
    }
}

#[derive(Default)]
pub(in crate::semantic_index::builder) struct LocalLookup {
    pub(in crate::semantic_index::builder) coverage: FrameCoverage,
    pub(in crate::semantic_index::builder) competitor: Option<EffectSite>,
    pub(in crate::semantic_index::builder) producers: Lookups,
    /// For a bare call, the function it selects, if no nearer binding
    /// competes and the frame that ends the lookup holds this function on
    /// every path. The winning binding itself is recorded as a competitor
    /// because a function value has kind `CalleeKind::Unknown`, so only the
    /// frames before it can rule the function out.
    ///
    /// The frame that ends the lookup need not be the function's defining
    /// frame: an alias copies the value into another frame.
    pub(in crate::semantic_index::builder) function: Option<KnownFunction>,
    /// The outermost scope where lookup skipped a non-function, even if
    /// it found no callee. The scan can recognize a non-function where
    /// typed lookup sees only `Unknown`.
    pub(in crate::semantic_index::builder) skipped: Option<WrittenScope>,
}

impl FlowState {
    pub(in crate::semantic_index::builder) fn lookup(
        &self,
        name: &str,
        kind: UseKind,
    ) -> LocalLookup {
        let mut lookup = LocalLookup::default();
        if !self.may_be_bound(name) {
            return lookup;
        }
        if !self.has_entry(name) {
            // The restricted seed cannot rule out names outside its domain.
            lookup.competitor = Some(EffectSite::Unconfirmed);
            return lookup;
        }
        for (index, frame) in self.chain.iter().enumerate().rev() {
            let nearer_competitor = lookup.competitor.is_some();
            let coverage = if let Some(binding) = frame.callees.get(name) {
                let skip = binding.kind.skips(kind);
                if skip {
                    lookup.producers = lookup.producers.join(binding.producers.clone());
                    // Frames are visited from the innermost out, so the last
                    // skipped frame is the outermost.
                    lookup.skipped = frame.scope.or(lookup.skipped);
                }
                let competitor = match kind {
                    UseKind::Function => binding.competitor,
                    UseKind::Value => Some(binding.site),
                };
                lookup.competitor = EffectSite::prefer_witness(lookup.competitor, competitor);
                FrameCoverage::default().advance(binding.definite, skip)
            } else {
                FrameCoverage::default()
            };
            if coverage.ends_path() || index == 0 {
                lookup.coverage = coverage;
                if coverage.ends_path() && kind == UseKind::Function && !nearer_competitor {
                    lookup.function = match frame.values.get(name) {
                        Some(FlowValue::Function(function)) => Some(*function),
                        _ => None,
                    };
                }
                break;
            }
        }
        lookup
    }

    pub(super) fn from_seed(
        seed: InheritedBindings,
        frame: FrameId,
        scope: Option<WrittenScope>,
    ) -> FlowState {
        let own = FrameBindings {
            id: frame,
            scope,
            ..FrameBindings::default()
        };
        FlowState {
            chain: vec![Rc::new(FrameBindings::inherited(seed.names)), Rc::new(own)],
            unordered_hooks: seed.unordered_hooks,
            writes: WriteFlow::default(),
        }
    }

    /// A hook such as `on.exit()` has its own level on the lookup chain
    /// but runs in its owner's frame. Both levels use the same [`FrameId`].
    pub(super) fn current_frame(&self) -> FrameId {
        self.frame(TrackedFrame::Current).id
    }

    /// The innermost level of the chain that holds `frame`, if that frame
    /// is still live on this path.
    pub(super) fn level_of(&self, frame: FrameId) -> Option<usize> {
        self.chain.iter().rposition(|level| level.id == frame)
    }

    /// Set aside the levels above `level`, so that lookup from a function
    /// defined at `level` can't see them. The levels move without copying
    /// their bindings. [`Self::resume_levels()`] puts them back.
    pub(super) fn suspend_above(&mut self, level: usize) -> Vec<Rc<FrameBindings>> {
        self.chain.split_off(level + 1)
    }

    pub(super) fn resume_levels(&mut self, suspended: Vec<Rc<FrameBindings>>) {
        self.chain.extend(suspended);
    }

    pub(super) fn frame(&self, frame: TrackedFrame) -> &FrameBindings {
        let frame = match frame {
            TrackedFrame::Current => self.chain.last(),
            TrackedFrame::File => self.chain.first(),
        };
        match frame {
            Some(frame) => frame,
            None => panic!("A flow state has at least one frame"),
        }
    }

    fn frame_mut(&mut self, frame: TrackedFrame) -> &mut FrameBindings {
        let frame = match frame {
            TrackedFrame::Current => self.chain.last_mut(),
            TrackedFrame::File => self.chain.first_mut(),
        };
        match frame {
            Some(frame) => Rc::make_mut(frame),
            None => panic!("A flow state has at least one frame"),
        }
    }

    /// Enter a frame whose parent is the current one. A region that may
    /// share the caller's frame keeps the caller's vetoes, because a
    /// delayed write to the caller's binding may then overwrite its own.
    pub(super) fn push_frame(&mut self, fresh: bool, id: FrameId, scope: WrittenScope) {
        let frame = FrameBindings {
            id,
            scope: Some(scope),
            lazy_targets: if fresh {
                NameSet::default()
            } else {
                self.frame(TrackedFrame::Current).lazy_targets.clone()
            },
            ..FrameBindings::default()
        };
        self.chain.push(Rc::new(frame));
    }

    /// Leave the current frame, which must not be the bottom one.
    pub(super) fn pop_frame(&mut self) -> Rc<FrameBindings> {
        stdext::soft_assert!(self.chain.len() > 1);
        if self.chain.len() == 1 {
            return Rc::default();
        }
        self.chain.pop().unwrap_or_default()
    }

    /// A loop checks for overwrites in its own frame even when the scan
    /// has entered a nested block (see [`BackEdge::reaches()`]).
    pub(super) fn depth(&self) -> usize {
        self.chain.len() - 1
    }

    /// A definite binding in any one frame suffices. Possible bindings in
    /// several frames don't prove that every path binds `name`.
    fn status(&self, name: &str) -> Option<BindingStatus> {
        let mut status = None;
        for frame in self.chain.iter().rev() {
            match frame.names.get(name) {
                Some(BindingStatus::DefinitelyBound) => {
                    return Some(BindingStatus::DefinitelyBound)
                },
                Some(BindingStatus::MaybeBound) => status = Some(BindingStatus::MaybeBound),
                None => {},
            }
        }
        status
    }

    /// Whether some frame records `name` itself, rather than only leaving it
    /// possible outside a restricted domain.
    fn has_entry(&self, name: &str) -> bool {
        self.chain
            .iter()
            .any(|frame| frame.names.entries.contains_key(name))
    }

    /// Whether `name` is bound on every path reaching the current point.
    pub(super) fn is_bound(&self, name: &str) -> bool {
        self.status(name) == Some(BindingStatus::DefinitelyBound)
    }

    fn may_be_bound(&self, name: &str) -> bool {
        self.status(name).is_some()
    }

    pub(super) fn has_unordered_hooks(&self) -> bool {
        self.unordered_hooks
    }

    /// Whether a delayed write may assign `name` in `frame`, so a value
    /// written there now cannot be trusted later.
    pub(super) fn is_vetoed_in(&self, frame: TrackedFrame, name: &str) -> bool {
        self.frame(frame).lazy_targets.has_named_target(name)
    }

    /// Check the current frame and all its parents, even those a nearer
    /// binding may hide.
    pub(super) fn is_vetoed_on_path(&self, name: &str) -> bool {
        self.chain
            .iter()
            .any(|frame| frame.lazy_targets.has_named_target(name))
    }

    /// The file frame's delayed write targets. Read where the file ends,
    /// when the file frame is the only one.
    pub(super) fn lazy_targets(&self) -> &NameSet {
        &self.frame(TrackedFrame::File).lazy_targets
    }

    /// What a read of `name` sees: the join of what each frame holds when it
    /// binds the name, from the current frame down to the first frame that
    /// binds it on every path. `None` if a path may find no binding, so the
    /// read may reach an import.
    ///
    /// Usually a single frame supplies the value, which is then borrowed.
    pub(super) fn visible_value(&self, name: &str) -> Option<Cow<'_, FlowValue>> {
        let mut joined: Option<Cow<'_, FlowValue>> = None;
        for frame in self.chain.iter().rev() {
            let Some(status) = frame.names.get(name) else {
                continue;
            };
            let value = match frame.values.get(name) {
                Some(value) => Cow::Borrowed(value),
                None => Cow::Owned(FlowValue::unknown()),
            };
            joined = Some(match joined {
                None => value,
                Some(above) => Cow::Owned(above.into_owned().join(value.into_owned())),
            });
            if status == BindingStatus::DefinitelyBound {
                return joined;
            }
        }
        None
    }

    pub(super) fn alias(&self, name: &str, order: ScanOrder) -> FlowValue {
        match self.visible_value(name) {
            Some(value) if matches!(*value, FlowValue::Environment(..)) => value.into_owned(),
            Some(value) if order == ScanOrder::AtSite && !names_unknown_binding(name) => {
                value.into_owned()
            },
            _ => FlowValue::unknown(),
        }
    }

    /// What `name` holds, for a name bound on every path (see
    /// [`ScopeContext::static_value()`]).
    ///
    /// [`ScopeContext::static_value()`]: crate::effects::ScopeContext::static_value
    pub(super) fn static_value(
        &self,
        name: &str,
        order: ScanOrder,
    ) -> Option<Result<Cow<'_, StaticValue>, Cow<'_, Lookups>>> {
        if order != ScanOrder::AtSite || names_unknown_binding(name) {
            return None;
        }
        Some(match self.visible_value(name)? {
            Cow::Borrowed(value) => match value {
                FlowValue::Static(value) => Ok(Cow::Borrowed(value)),
                FlowValue::Other(_, lookups) | FlowValue::Environment(_, lookups) => {
                    Err(Cow::Borrowed(lookups))
                },
                FlowValue::Function(_) => Err(Cow::Borrowed(Lookups::empty())),
            },
            Cow::Owned(value) => match value {
                FlowValue::Static(value) => Ok(Cow::Owned(value)),
                FlowValue::Other(_, lookups) | FlowValue::Environment(_, lookups) => {
                    Err(Cow::Owned(lookups))
                },
                FlowValue::Function(_) => Err(Cow::Borrowed(Lookups::empty())),
            },
        })
    }

    /// The names the file frame binds on every path that hold a value static
    /// evaluation found exactly, with that value. Read where the file ends.
    pub(super) fn static_values(&self) -> impl Iterator<Item = (String, StaticValue)> + '_ {
        let frame = self.frame(TrackedFrame::File);
        frame.values.iter().filter_map(|(name, value)| match value {
            FlowValue::Static(value)
                if frame.names.get(name) == Some(BindingStatus::DefinitelyBound) =>
            {
                Some((name.clone(), value.clone()))
            },
            FlowValue::Static(_) |
            FlowValue::Other(..) |
            FlowValue::Environment(..) |
            FlowValue::Function(_) => None,
        })
    }

    /// The callee bindings of the file frame. Read where the file ends.
    pub(super) fn file_callees(&self) -> &FxHashMap<String, CalleeBinding> {
        &self.frame(TrackedFrame::File).callees
    }

    pub(in crate::semantic_index::builder) fn names_covered_by(&self, names: &NameSet) -> bool {
        self.chain.iter().all(|frame| {
            frame
                .names
                .entries
                .keys()
                .all(|name| names.has_named_target(name))
        })
    }

    pub(in crate::semantic_index::builder) fn possible_competitors(&self) -> NameSet {
        self.chain
            .iter()
            .flat_map(|frame| frame.callees.keys())
            .filter(|name| self.lookup(name, UseKind::Function).competitor.is_some())
            .map(String::as_str)
            .collect()
    }

    pub(in crate::semantic_index::builder) fn possible_binding_names(&self) -> NameSet {
        self.chain
            .iter()
            .flat_map(|frame| frame.names.entries.keys())
            .map(String::as_str)
            .collect()
    }

    pub(super) fn snapshot(&self) -> FlowState {
        self.clone()
    }

    /// Capture what the lazy `body` defined at the current point inherits.
    pub(super) fn body_seed(&self, body: &RSyntaxNode) -> InheritedBindings {
        InheritedBindings {
            names: self.seed_names(body),
            unordered_hooks: self.unordered_hooks,
        }
    }

    /// Collapse the enclosing frames into one inherited frame. As in
    /// [`NameBoundness::seed()`], restrict the result to the body's names
    /// when copying all entries would cost too much for a short body.
    fn seed_names(&self, body: &RSyntaxNode) -> NameBoundness {
        let [bottom, above @ ..] = &self.chain[..] else {
            return NameBoundness::default();
        };
        if above.is_empty() {
            return bottom.names.seed(body);
        }
        let body_len = usize::from(body.text_trimmed_range().len());
        let entries: usize = self
            .chain
            .iter()
            .map(|frame| frame.names.entries.len())
            .sum();
        if entries * BODY_BYTES_PER_COPIED_ENTRY > body_len {
            let domain = Rc::new(BodyNames::collect(body));
            let entries = domain
                .iter()
                .filter_map(|name| Some((name.to_string(), self.status(name)?)))
                .collect();
            return NameBoundness {
                entries,
                domain: Some(domain),
            };
        }
        let mut names = bottom.names.clone();
        for frame in above {
            for (name, status) in &frame.names.entries {
                match status {
                    BindingStatus::DefinitelyBound => names.bind(name.clone()),
                    BindingStatus::MaybeBound => names.mark_possible(name),
                }
            }
        }
        names
    }

    /// Inherit the owner's vetoes and hook-order uncertainty, and mark its names
    /// as possibly bound. Do not copy its values or definite boundness.
    pub(super) fn inherit_restrictions(&mut self, owner: &FlowState) {
        let unrecorded: Vec<String> = owner
            .chain
            .iter()
            .flat_map(|frame| frame.names.entries.keys())
            .filter(|name| !self.has_entry(name))
            .cloned()
            .collect();
        let current = self.frame_mut(TrackedFrame::Current);
        for name in unrecorded {
            current.include(
                &name,
                CalleeBinding::new(CalleeKind::Unknown, EffectSite::Unconfirmed),
            );
        }
        for frame in &owner.chain {
            current.lazy_targets.extend(frame.lazy_targets.clone());
        }
        // The inherited frame holds the domain of a restricted seed.
        let inherited = self.frame_mut(TrackedFrame::File);
        for frame in &owner.chain {
            inherited.names.inherit_possible(&frame.names);
        }
        self.unordered_hooks |= owner.unordered_hooks;
    }

    /// Join another path's state at a branch or loop join, frame by frame:
    /// a name stays definitely bound in a frame only if it is on both paths,
    /// so a binding made on just one path becomes possible.
    fn merge(&mut self, mut other: FlowState) {
        let writes = std::mem::take(&mut other.writes);
        self.merge_frames(other);
        self.writes.merge(writes);
    }

    /// [`Self::merge()`] without the helper evaluation's writes, for a
    /// state whose writes are joined some other way, as at a loop exit
    /// (see `leave_loop()`).
    pub(super) fn merge_frames(&mut self, other: FlowState) {
        stdext::soft_assert!(self.chain.len() == other.chain.len());
        for (mine, theirs) in self.chain.iter_mut().zip(other.chain) {
            if Rc::ptr_eq(mine, &theirs) {
                continue;
            }
            Rc::make_mut(mine).join(Rc::unwrap_or_clone(theirs));
        }
        self.unordered_hooks |= other.unordered_hooks;
    }

    /// The region may share the caller's frame. Keep its vetoes and hook
    /// order uncertainty, but don't assume its assignments ran. A hook starts
    /// from its own seed, so any frame it doesn't share with the owner may
    /// contribute new bindings or vetoes.
    pub(super) fn absorb(&mut self, inner: &FlowState) {
        for (index, frame) in inner.chain.iter().enumerate() {
            if self
                .chain
                .get(index)
                .is_some_and(|mine| Rc::ptr_eq(mine, frame))
            {
                continue;
            }
            self.absorb_frame(frame);
        }
        self.unordered_hooks |= inner.unordered_hooks;
    }

    /// A delayed write in `frame` may overwrite a later assignment in the
    /// caller, so keep its vetoes. Names absent from the caller's entire
    /// chain become possible bindings in the current frame.
    pub(super) fn absorb_frame(&mut self, frame: &FrameBindings) {
        let unrecorded: Vec<&String> = frame
            .names
            .entries
            .keys()
            .filter(|name| !self.has_entry(name))
            .collect();
        let current = self.frame_mut(TrackedFrame::Current);
        for name in unrecorded {
            current.names.mark_possible(name);
        }
        current.lazy_targets.extend(frame.lazy_targets.clone());
    }

    pub(super) fn bind(
        &mut self,
        frame: TrackedFrame,
        name: String,
        value: FlowValue,
        site: EffectSite,
    ) {
        self.frame_mut(frame).bind(name, value, site);
    }

    pub(super) fn possible_write(
        &mut self,
        frame: TrackedFrame,
        name: &str,
        kind: CalleeKind,
        site: EffectSite,
        producers: Lookups,
    ) {
        self.frame_mut(frame)
            .possible_write(name, kind, site, producers);
    }

    /// Forget the value but keep a possible binding. Removing the name
    /// could expose a parent value that the write shadows.
    pub(super) fn invalidate(&mut self, name: &str) {
        let current = self.frame_mut(TrackedFrame::Current);
        current.names.mark_possible(name);
        current.values.remove(name);
    }

    pub(super) fn mark_untracked(&mut self, name: &str) {
        self.frame_mut(TrackedFrame::Current)
            .untracked_writes
            .insert(name);
    }

    pub(super) fn include_callee(&mut self, name: &str, binding: CalleeBinding) {
        self.frame_mut(TrackedFrame::Current).include(name, binding);
    }

    pub(super) fn veto(&mut self, frame: TrackedFrame, name: &str) {
        self.frame_mut(frame).lazy_targets.insert(name);
    }

    pub(super) fn veto_all(&mut self, frame: TrackedFrame) {
        self.frame_mut(frame).lazy_targets.mark_incomplete();
    }

    pub(super) fn veto_names(&mut self, names: NameSet) {
        self.frame_mut(TrackedFrame::Current)
            .lazy_targets
            .extend(names);
    }

    pub(super) fn mark_unordered_hooks(&mut self) {
        self.unordered_hooks = true;
    }

    /// Start a scan with no inherited bindings or restrictions.
    pub(super) fn clear(&mut self, frame: FrameId, scope: WrittenScope) {
        *self = FlowState::default();
        let bottom = self.frame_mut(TrackedFrame::File);
        bottom.id = frame;
        bottom.scope = Some(scope);
    }
}

/// A scope ID can't identify a frame. The walk hasn't allocated scopes for
/// eager bodies yet, and two calls to the same helper need distinct frames.
#[derive(Default)]
pub(in crate::semantic_index::builder) struct FrameIds(usize);

impl FrameIds {
    pub(super) fn fresh(&mut self) -> FrameId {
        self.0 += 1;
        FrameId(self.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::semantic_index::builder) struct FrameId(usize);

/// A scope in the source, identified by kind and range. The scan can
/// enter it before the walk allocates a scope ID, and each execution
/// gets a different [`FrameId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WrittenScope {
    File,
    /// A function body, by the range of its definition ([`frame_identity()`]).
    ///
    /// [`frame_identity()`]: super::frame_identity
    Function(TextRange),
    /// An NSE body, by the range of its argument.
    Block(TextRange),
}

impl WrittenScope {
    pub(in crate::semantic_index::builder) fn of(kind: ScopeKind, range: TextRange) -> Self {
        match kind {
            ScopeKind::File => Self::File,
            ScopeKind::Function => Self::Function(range),
            ScopeKind::Nse(..) | ScopeKind::UnidentifiedNested(_) => Self::Block(range),
        }
    }

    /// Both scopes must lie on the same lexical chain.
    pub(super) fn outermost(self, other: Self) -> Self {
        if self.encloses(other) {
            self
        } else {
            other
        }
    }

    /// In `local(function(p) p())`, the block encloses the function even
    /// though both have the same range.
    fn encloses(self, other: Self) -> bool {
        match (self, other) {
            (Self::File, _) => true,
            (_, Self::File) => false,
            (Self::Function(outer), Self::Block(inner)) => {
                outer != inner && outer.contains_range(inner)
            },
            (Self::Block(outer), Self::Function(inner)) |
            (Self::Function(outer), Self::Function(inner)) |
            (Self::Block(outer), Self::Block(inner)) => outer.contains_range(inner),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::semantic_index::builder) enum ScanEnv {
    Frame(FrameId),
    Global,
}

/// What a name holds on the paths where a frame binds it, as far as the scan
/// can tell. Whether every path binds it is recorded separately (see
/// [`FrameBindings::names`]): in `local({ if (k) p <- "a.R"; ... })`, the
/// block's `p` holds `"a.R"` when present, and a read joins it with the
/// parent's value on the paths where it's absent.
#[derive(Clone, Debug)]
pub(in crate::semantic_index::builder) enum FlowValue {
    /// Bound to a value static evaluation found exactly.
    Static(StaticValue),
    /// A frame identified on every path reaching this binding.
    Environment(ScanEnv, Lookups),
    /// Bound without a single statically known value, not necessarily an
    /// unknown type. Keep evaluation lookups so an effect reading the binding
    /// records the same dependencies as evaluating its expression directly.
    Other(CalleeKind, Lookups),
    /// Every reaching path supplies the same function literal evaluated in
    /// the same frame of this scan. Its callee kind is `CalleeKind::Unknown`,
    /// the same as for a function value without an identity, so losing the
    /// identity at a join changes no callee decision.
    Function(KnownFunction),
}

/// A function's identity within one scan pairs the literal's range with
/// its defining frame. The range distinguishes literals with identical
/// text. The frame distinguishes closures over the same literal, as in
/// `make(1)` and `make(2)` for `make <- function(x) function() x`.
///
/// Each scan and each block frame gets a fresh `FrameId`. Neither part of
/// the identity is valid outside the scan that recorded it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KnownFunction {
    pub(super) range: TextRange,
    pub(super) frame: FrameId,
}

impl KnownFunction {
    pub(in crate::semantic_index::builder) fn range(&self) -> TextRange {
        self.range
    }
}

impl FlowValue {
    /// No evaluation determines the binding's current value, so earlier
    /// evaluation lookups no longer apply.
    pub(in crate::semantic_index::builder) fn unknown() -> FlowValue {
        FlowValue::Other(CalleeKind::Unknown, Lookups::default())
    }

    /// Keep the result's lookups, but don't carry function identities or
    /// `ScanEnv::Frame` values across a helper return. An interrupted
    /// evaluation also gives an unknown result, even if all completed
    /// paths agree.
    pub(in crate::semantic_index::builder) fn into_helper_result(
        self,
        interrupted: bool,
    ) -> FlowValue {
        match self {
            value @ (FlowValue::Function(_) | FlowValue::Environment(ScanEnv::Frame(_), _)) => {
                FlowValue::Other(CalleeKind::Unknown, value.into_lookups())
            },
            value if interrupted => FlowValue::Other(CalleeKind::Unknown, value.into_lookups()),
            value => value,
        }
    }

    /// The same value, also depending on `lookups`. A function keeps no
    /// lookups, so it becomes unknown.
    pub(in crate::semantic_index::builder) fn with_lookups(self, lookups: Lookups) -> FlowValue {
        match self {
            FlowValue::Static(value) => FlowValue::Static(value.join_lookups(lookups)),
            FlowValue::Environment(env, own) => FlowValue::Environment(env, own.join(lookups)),
            FlowValue::Other(kind, own) => FlowValue::Other(kind, own.join(lookups)),
            FlowValue::Function(_) => FlowValue::Other(CalleeKind::Unknown, lookups),
        }
    }

    fn is_unknown(&self) -> bool {
        matches!(self, FlowValue::Other(CalleeKind::Unknown, lookups) if lookups.is_empty())
    }

    pub(super) fn kind(&self) -> CalleeKind {
        match self {
            Self::Static(_) | Self::Environment(..) => CalleeKind::NonFunction,
            Self::Other(kind, _) => *kind,
            Self::Function(_) => CalleeKind::Unknown,
        }
    }

    pub(super) fn join(self, other: FlowValue) -> FlowValue {
        match (self, other) {
            (FlowValue::Static(value), FlowValue::Static(other)) => match value.join(other) {
                Ok(value) => Self::Static(value),
                Err(lookups) => Self::Other(CalleeKind::NonFunction, lookups),
            },
            (FlowValue::Environment(env, lookups), FlowValue::Environment(other, more))
                if env == other =>
            {
                FlowValue::Environment(env, lookups.join(more))
            },
            (FlowValue::Function(function), FlowValue::Function(other)) if function == other => {
                FlowValue::Function(function)
            },
            (left, right) => Self::Other(
                left.kind().join(right.kind()),
                left.into_lookups().join(right.into_lookups()),
            ),
        }
    }

    pub(super) fn lookups(&self) -> &Lookups {
        match self {
            Self::Static(value) => value.lookups(),
            Self::Other(_, lookups) | Self::Environment(_, lookups) => lookups,
            Self::Function(_) => Lookups::empty(),
        }
    }

    pub(super) fn into_lookups(self) -> Lookups {
        match self {
            Self::Static(value) => value.into_lookups(),
            Self::Other(_, lookups) | Self::Environment(_, lookups) => lookups,
            Self::Function(_) => Lookups::default(),
        }
    }
}

impl From<Result<StaticValue, Lookups>> for FlowValue {
    fn from(evaluation: Result<StaticValue, Lookups>) -> Self {
        match evaluation {
            Ok(value) => FlowValue::Static(value),
            Err(lookups) => FlowValue::Other(CalleeKind::Unknown, lookups),
        }
    }
}

#[derive(Clone, Default)]
pub(in crate::semantic_index::builder) struct ScanPredecessor {
    pub(super) bindings: FlowState,
    pub(super) attaches: FlowAttaches,
}

impl Snapshot for ScanPredecessor {
    fn join_bindings(&mut self, other: Self) {
        self.bindings.merge(other.bindings);
    }

    fn join(&mut self, other: Self) {
        let prefix = self.attaches.common_prefix(&other.attaches);
        if prefix != self.attaches.len() ||
            prefix != other.attaches.len() ||
            !self.attaches.same_evidence(&other.attaches)
        {
            let first = self.attaches.clone();
            self.attaches.truncate(prefix);
            self.attaches.join_candidates(prefix, [
                (&first, &self.bindings),
                (&other.attaches, &other.bindings),
            ]);
        }
        self.bindings.merge(other.bindings);
    }
}

/// A named write can dispute a call before the first traversal reaches
/// the write. Only the actual back edge can supply a diagnostic witness.
pub(in crate::semantic_index::builder) struct BackEdge {
    pub(super) writes: NameSet,
    pub(super) range: TextRange,
    pub(super) depth: usize,
    pub(in crate::semantic_index::builder) calls: Vec<DeferredCall>,
}

impl BackEdge {
    /// Is the call at `call_range` inside this loop? The back edge can only
    /// supply a witness for such a call. A lookup replayed from a stored
    /// value may belong to a call outside the loop that is open at replay.
    pub(in crate::semantic_index::builder) fn contains(&self, call_range: TextRange) -> bool {
        self.range.contains_range(call_range)
    }

    pub(in crate::semantic_index::builder) fn reaches(
        &self,
        name: &str,
        state: &FlowState,
    ) -> bool {
        if !self.writes.has_named_target(name) {
            return false;
        }
        // A definite write earlier in this iteration kills the back edge
        // only in the frame that owns the loop, not in an eager child.
        state
            .chain
            .get(self.depth)
            .and_then(|frame| frame.callees.get(name))
            .and_then(|binding| binding.last_write)
            .is_none_or(|site| !self.range.contains_range(site))
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use aether_parser::parse;
    use aether_parser::RParserOptions;
    use aether_syntax::RFunctionDefinition;
    use biome_rowan::AstNode;
    use biome_rowan::TextRange;

    use super::CalleeKind;
    use super::FlowState;
    use super::FlowValue;
    use super::FrameId;
    use super::Lookups;
    use super::ScanEnv;
    use super::ScanOrder;
    use super::StaticValue;
    use super::TrackedFrame;
    use super::UseKind;
    use super::WrittenScope;
    use crate::semantic_index::builder::body_names::tests::first_function;
    use crate::semantic_index::builder::super_targets;
    use crate::semantic_index::builder::SemanticIndexBuilder;
    use crate::stubs::bundled_declarations;
    use crate::value::Value;
    use crate::NoopImportsResolver;

    fn state_binding(names: &[&str]) -> FlowState {
        let mut state = FlowState::default();
        for name in names {
            write(&mut state, name, FlowValue::unknown());
        }
        state
    }

    fn write(state: &mut FlowState, name: &str, value: FlowValue) {
        state
            .frame_mut(TrackedFrame::Current)
            .write(name.to_string(), value);
    }

    #[test]
    fn test_alias_requires_a_lookup_point() {
        let mut state = FlowState::default();
        let value = FlowValue::Static(StaticValue::without_lookups(Value::Null));
        write(&mut state, "p", value.clone());
        assert!(matches!(
            state.alias("p", ScanOrder::AtSite),
            FlowValue::Static(_)
        ));
        assert!(state.alias("p", ScanOrder::Unordered).is_unknown());

        // Even a stored value can't supply an undecodable or unbound read.
        write(&mut state, r"\x70", value.clone());
        state
            .frame_mut(TrackedFrame::Current)
            .values
            .insert("unbound".into(), value);
        assert!(state.alias(r"\x70", ScanOrder::AtSite).is_unknown());
        assert!(state.alias("unbound", ScanOrder::AtSite).is_unknown());
    }

    #[test]
    fn test_static_read_of_a_frame_keeps_its_lookups() {
        let mut state = FlowState::default();
        write(
            &mut state,
            "e",
            FlowValue::Environment(ScanEnv::Frame(FrameId(1)), Lookups::default()),
        );
        let Some(FlowValue::Environment(_, lookups)) =
            state.frame(TrackedFrame::Current).values.get("e")
        else {
            panic!("missing frame")
        };
        assert!(matches!(
            state.static_value("e", ScanOrder::AtSite),
            Some(Err(Cow::Borrowed(read))) if std::ptr::eq(read, lookups)
        ));
    }

    /// The read gets the block's value on one path and the file's on the
    /// other. It stays exact only when the two values agree.
    #[test]
    fn test_read_joins_the_frames_that_may_bind_it() {
        let path = |path: &str| {
            FlowValue::Static(StaticValue::without_lookups(Value::Character(vec![Some(
                path.to_string(),
            )])))
        };
        let read = |state: &FlowState| match state.static_value("p", ScanOrder::AtSite) {
            Some(Ok(value)) => Some(value.value().clone()),
            _ => None,
        };
        let mut state = FlowState::default();
        write(&mut state, "p", path("a.R"));
        state.push_frame(
            true,
            FrameId::default(),
            WrittenScope::Block(TextRange::default()),
        );
        assert!(matches!(
            state.static_value("p", ScanOrder::AtSite),
            Some(Ok(Cow::Borrowed(_)))
        ));

        // Both arms agree on the value, though only one binds the name in
        // the block's frame.
        let mut arm = state.clone();
        write(&mut arm, "p", path("a.R"));
        let mut same = state.clone();
        same.merge(arm);
        assert_eq!(read(&same), read(&state));

        let mut arm = state.clone();
        write(&mut arm, "p", path("b.R"));
        state.merge(arm);
        assert_eq!(read(&state), None);
        assert!(state.is_bound("p"));

        state.pop_frame();
        assert_eq!(
            read(&state),
            Some(Value::Character(vec![Some("a.R".to_string())]))
        );
    }

    #[test]
    fn test_body_seed_answers_possibly_bound_outside_its_names() {
        // Three entries are too many to copy for this short body.
        let outer = state_binding(&["x", "y", "w"]);
        let body = FlowState::from_seed(
            outer.body_seed(&first_function("function() x + u")),
            FrameId::default(),
            None,
        );

        assert!(body.is_bound("x"));
        assert!(!body.may_be_bound("u"));
        // The seed doesn't know the boundness of names the body doesn't use.
        assert!(!body.is_bound("y"));
        assert!(body.may_be_bound("y"));
        assert!(body.may_be_bound("z"));
    }

    #[test]
    fn test_body_seed_copies_few_entries() {
        let outer = state_binding(&["y"]);
        let body = FlowState::from_seed(
            outer.body_seed(&first_function("function() x + u")),
            FrameId::default(),
            None,
        );

        assert!(body.is_bound("y"));
        assert!(!body.may_be_bound("z"));
    }

    #[test]
    fn test_bind_is_bound() {
        let mut state = FlowState::default();
        write(&mut state, "x", FlowValue::unknown());
        assert!(state.is_bound("x"));
    }

    #[test]
    fn test_merge_one_branch_binding_drops() {
        // `if (c) x <- 1`: the else path is empty, the if path binds `x`, so
        // `x` isn't on every path and drops at the join.
        let mut else_path = FlowState::default();
        let mut if_path = FlowState::default();
        write(&mut if_path, "x", FlowValue::unknown());
        else_path.merge(if_path);
        assert!(!else_path.is_bound("x"));
    }

    #[test]
    fn test_merge_both_branches_binding_persists() {
        // `if (c) x <- 1 else x <- 2`: both paths bind `x`, so it persists.
        let mut else_path = FlowState::default();
        write(&mut else_path, "x", FlowValue::unknown());
        let mut if_path = FlowState::default();
        write(&mut if_path, "x", FlowValue::unknown());
        else_path.merge(if_path);
        assert!(else_path.is_bound("x"));
    }

    #[test]
    fn test_merge_keeps_pre_branch_binding() {
        // `x <- 1; if (c) y <- 1`: `x` is bound before, `y` only in the branch.
        let mut pre = FlowState::default();
        write(&mut pre, "x", FlowValue::unknown());
        let mut if_path = pre.clone();
        write(&mut if_path, "y", FlowValue::unknown());
        let mut else_path = pre;
        else_path.merge(if_path);
        assert!(else_path.is_bound("x"));
        assert!(!else_path.is_bound("y"));
    }

    #[test]
    fn test_merge_loop_body_binding_drops() {
        // `for (i in xs) z <- 1`: `i` is bound before the body, `z` only inside,
        // so `z` drops when the body merges with the pre-loop state.
        let mut pre_body = FlowState::default();
        write(&mut pre_body, "i", FlowValue::unknown());
        let mut post_body = pre_body.clone();
        write(&mut post_body, "z", FlowValue::unknown());
        post_body.merge(pre_body);
        assert!(post_body.is_bound("i"));
        assert!(!post_body.is_bound("z"));
    }

    /// Scan `source` as `build_index()` does, without the walk. Return its
    /// flow state where the file ends and the range of each function literal,
    /// in source order.
    fn scan_exit(source: &str) -> (FlowState, Vec<TextRange>) {
        let tree = parse(source, RParserOptions::default()).tree();
        let mut builder = SemanticIndexBuilder::new(
            tree.syntax().text_trimmed_range(),
            NoopImportsResolver::new(bundled_declarations()),
        );
        builder.scan.super_targets = super_targets::collect(&tree, &builder.resolver);
        builder.scan_file(&tree.statements());
        let literals = tree
            .syntax()
            .descendants()
            .filter_map(RFunctionDefinition::cast)
            .map(|function| function.syntax().text_trimmed_range())
            .collect();
        (builder.scan.bound_so_far, literals)
    }

    fn held_function(state: &FlowState, name: &str) -> Option<TextRange> {
        match state.visible_value(name).as_deref() {
            Some(FlowValue::Function(function)) => Some(function.range),
            _ => None,
        }
    }

    /// Whether `name` is bound on every path, and its callee kind.
    fn callee(state: &FlowState, name: &str) -> Option<(bool, CalleeKind)> {
        let binding = state.file_callees().get(name)?;
        Some((binding.definite, binding.kind))
    }

    #[test]
    fn test_top_level_function_follows_aliases() {
        let (state, literals) = scan_exit("f <- function() 1\ng <- f\nh <- (g)");
        let [literal] = literals[..] else {
            panic!("Expected one literal")
        };
        for name in ["f", "g", "h"] {
            assert_eq!(held_function(&state, name), Some(literal));
            // The identity keeps the callee kind of any other function value.
            assert_eq!(callee(&state, name), Some((true, CalleeKind::Unknown)));
        }
    }

    #[test]
    fn test_rebinding_the_source_keeps_the_alias() {
        for rebinding in ["f <- identity", "f <- 1"] {
            let (state, literals) =
                scan_exit(&format!("f <- function() 1\ng <- f\n{rebinding}\nh <- f"));
            let [literal] = literals[..] else {
                panic!("Expected one literal")
            };
            assert_eq!(held_function(&state, "g"), Some(literal));
            assert_eq!(held_function(&state, "f"), None);
            assert_eq!(held_function(&state, "h"), None);
        }
    }

    #[test]
    fn test_branches_supplying_the_same_function_keep_it() {
        let (state, literals) =
            scan_exit("f <- function() 1\nif (cond) g <- f else { h <- f; g <- h }\nk <- g");
        let [literal] = literals[..] else {
            panic!("Expected one literal")
        };
        assert_eq!(held_function(&state, "g"), Some(literal));
        assert_eq!(held_function(&state, "k"), Some(literal));
        assert_eq!(callee(&state, "g"), Some((true, CalleeKind::Unknown)));
    }

    #[test]
    fn test_distinct_functions_with_the_same_text_are_lost_at_a_join() {
        let (state, literals) = scan_exit(
            "a <- function() 1\nb <- function() 1\n\
             if (cond) g <- a else g <- b\n\
             if (cond) f <- function() 1 else f <- function() 1\n\
             k <- g",
        );
        let [a, b, ..] = literals[..] else {
            panic!("Expected four literals")
        };
        assert_eq!(held_function(&state, "a"), Some(a));
        assert_eq!(held_function(&state, "b"), Some(b));
        for name in ["g", "f", "k"] {
            assert_eq!(held_function(&state, name), None);
            assert!(state
                .visible_value(name)
                .is_some_and(|value| value.is_unknown()));
            assert_eq!(callee(&state, name), Some((true, CalleeKind::Unknown)));
        }
    }

    #[test]
    fn test_missing_arm_loses_the_function() {
        let (state, literals) = scan_exit(
            "f <- function() 1\nif (cond) g <- f\n\
             if (cond) h <- function() 2\nk <- h\n\
             m <- 1\nif (cond) m <- f",
        );
        assert_eq!(literals.len(), 2);
        for name in ["g", "h"] {
            assert_eq!(held_function(&state, name), None);
            assert_eq!(callee(&state, name), Some((false, CalleeKind::Unknown)));
        }
        // `h` may be unbound, so its read supplies no value.
        assert_eq!(held_function(&state, "k"), None);
        // A non-function on one path and a function on the other.
        assert!(matches!(
            state.visible_value("m").as_deref(),
            Some(FlowValue::Other(CalleeKind::Mixed, _))
        ));
        assert_eq!(callee(&state, "m"), Some((true, CalleeKind::Mixed)));
    }

    #[test]
    fn test_vetoed_names_supply_no_function() {
        // A closure may assign `f` with `<<-` at any time, so `f` never holds
        // a value and `g` copies none.
        let (state, literals) =
            scan_exit("f <- function() 1\ng <- f\nset <- function() f <<- identity");
        assert_eq!(held_function(&state, "f"), None);
        assert_eq!(held_function(&state, "g"), None);
        assert_eq!(held_function(&state, "set"), literals.last().copied());

        // The promise may assign `f` later. That vetoes `f` from the call on,
        // but cannot change the closure that `g` already holds.
        let (state, literals) = scan_exit("f <- function() 1\ng <- f\nfoo(f <- identity)\nh <- f");
        let [literal] = literals[..] else {
            panic!("Expected one literal")
        };
        assert!(state.is_vetoed_in(TrackedFrame::Current, "f"));
        assert_eq!(held_function(&state, "f"), None);
        assert_eq!(held_function(&state, "h"), None);
        assert_eq!(held_function(&state, "g"), Some(literal));
    }

    #[test]
    fn test_closure_from_a_factory_has_no_identity() {
        let (state, literals) = scan_exit("make <- function(x) function() x\nh <- make(1)");
        let [outer, _inner] = literals[..] else {
            panic!("Expected two literals")
        };
        assert_eq!(held_function(&state, "make"), Some(outer));
        assert_eq!(held_function(&state, "h"), None);
    }

    /// The block's frame is the literal's defining environment, not the
    /// file's, even when the literal leaves the block as its result.
    #[test]
    fn test_literal_created_in_a_block_has_no_identity() {
        for source in [
            "h <- local(function() 1)",
            "h <- local({ f <- function() 1; f })",
            "f <- function() 1\nh <- local({ f <- function() 2; f })",
        ] {
            let (state, _) = scan_exit(source);
            assert_eq!(held_function(&state, "h"), None);
        }
        // A file-frame literal keeps its identity across the block.
        let (state, literals) = scan_exit("f <- function() 1\nlocal({ g <- f })\nh <- f");
        assert_eq!(held_function(&state, "h"), literals.first().copied());
    }

    #[test]
    fn test_restricted_seed_and_owner_changes() {
        let owner = state_binding(&["assign", "c", "x", "y", "z"]);
        let body = FlowState::from_seed(
            owner.body_seed(&first_function("function() x")),
            FrameId::default(),
            None,
        );
        assert!(body.may_be_bound("assign"));
        let mut hook = FlowState::default();
        hook.inherit_restrictions(&owner);
        assert!(hook.may_be_bound("c"));
        assert_eq!(
            (
                body.lookup("assign", UseKind::Function)
                    .competitor
                    .is_some(),
                hook.lookup("c", UseKind::Function).competitor.is_some()
            ),
            (true, true)
        );
    }
}
