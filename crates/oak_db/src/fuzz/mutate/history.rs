//! Mutates edit histories and selects replacement queries.

use oak_semantic::fuzz::Program;

use super::initial_depends_edit;
use super::pick;
use super::workspace::reexport_slots;
use crate::fuzz::budgets::MAX_DEPENDS;
use crate::fuzz::budgets::MAX_OPS;
use crate::fuzz::choose::observed_file;
use crate::fuzz::choose::observing_query;
use crate::fuzz::choose::random_facts_edit;
use crate::fuzz::choose::random_query;
use crate::fuzz::choose::Choose;
use crate::fuzz::choose::Shape;
use crate::fuzz::generate::UNINSTALLED;
use crate::fuzz::scenario::Edit;
use crate::fuzz::scenario::Op;
use crate::fuzz::scenario::Query;
use crate::fuzz::scenario::Scenario;
use crate::fuzz::scenario::Site;
use crate::fuzz::spec::DependsEdit;
use crate::fuzz::spec::FactsEdit;
use crate::fuzz::spec::FileId;
use crate::fuzz::spec::PackageId;
use crate::fuzz::spec::ReexportRemoval;
use crate::NamespaceVisibility;

// == Sampling choices ==

// Favor queries so edit histories exercise several entry points per edit.
const QUERY_PERCENT: u32 = 60;

/// Probability of choosing a direct observer instead of the full query
/// distribution.
const OBSERVE_EDIT_PERCENT: u32 = 70;

// Of insertions that are not queries, reserve some for host writes.
const FACTS_PERCENT: u32 = 25;

// Conditional probability of a `DESCRIPTION` rewrite after excluding
// queries and host writes.
const DEPENDS_PERCENT: u32 = 25;

// == History ==

pub(super) fn insert_op(rng: &mut impl Choose, scenario: &mut Scenario) {
    if scenario.ops.len() >= MAX_OPS {
        return;
    }
    let shape = Shape::of(&scenario.initial);

    if rng.odds(QUERY_PERCENT) {
        // Append so the observer follows the selected replacement regardless of
        // where that edit appears.
        let pending = pick(rng, pending_replacements(scenario, scenario.ops.len()));
        if let Some(file) = pending.filter(|_| rng.odds(OBSERVE_EDIT_PERCENT)) {
            scenario
                .ops
                .push(Op::Query(observing_query(rng, &shape, file)));
            return;
        }
        let index = rng.index(scenario.ops.len() + 1);
        scenario
            .ops
            .insert(index, Op::Query(random_query(rng, &shape)));
        return;
    }

    let index = rng.index(scenario.ops.len() + 1);
    let file = FileId(rng.index(scenario.initial.files.len()));
    if rng.odds(FACTS_PERCENT) {
        let edit = random_facts_edit(rng, &scenario.initial);
        scenario.ops.insert(index, Op::Facts(edit));
        if scenario.ops.len() < MAX_OPS && rng.odds(OBSERVE_EDIT_PERCENT) {
            scenario
                .ops
                .insert(index + 1, Op::Query(Query::VisibleNamesAt(file, Site::Eof)));
        }
        return;
    }
    let depends = rng
        .odds(DEPENDS_PERCENT)
        .then(|| initial_depends_edit(rng, &scenario.initial))
        .flatten();
    if let Some(edit) = depends {
        scenario.ops.insert(index, Op::Depends(edit));
        if scenario.ops.len() < MAX_OPS && rng.odds(OBSERVE_EDIT_PERCENT) {
            scenario
                .ops
                .insert(index + 1, Op::Query(Query::VisibleNamesAt(file, Site::Eof)));
        }
        return;
    }
    scenario.ops.insert(
        index,
        Op::Edit(Edit {
            file,
            program: scenario.initial.file(file).program.clone(),
        }),
    );

    // Pair edits with observing queries without making them inseparable during shrinking.
    if scenario.ops.len() < MAX_OPS && rng.odds(OBSERVE_EDIT_PERCENT) {
        scenario
            .ops
            .insert(index + 1, Op::Query(observing_query(rng, &shape, file)));
    }
}

/// Inserts the removal of an initial re-export edge, usually followed by a
/// resolution of the removed name in the edge's package: the reader of every
/// chain and cycle through the edge, which reads its key again in the new
/// revision.
pub(super) fn insert_reexport_removal(rng: &mut impl Choose, scenario: &mut Scenario) {
    if scenario.ops.len() >= MAX_OPS {
        return;
    }
    let Some(removal) = pick(rng, reexport_removals(scenario)) else {
        return;
    };
    let resolve = Query::PackageResolve(
        removal.package,
        removal.name.clone(),
        NamespaceVisibility::Exported,
    );
    let index = rng.index(scenario.ops.len() + 1);
    scenario.ops.insert(index, Op::RemoveReexport(removal));
    if scenario.ops.len() < MAX_OPS && rng.odds(OBSERVE_EDIT_PERCENT) {
        scenario.ops.insert(index + 1, Op::Query(resolve));
    }
}

/// One removal per initial re-export edge. An edge that mutation removes from
/// the initial workspace later leaves its removal a no-op.
fn reexport_removals(scenario: &Scenario) -> Vec<ReexportRemoval> {
    reexport_slots(scenario)
        .into_iter()
        .map(|(package, reexport)| ReexportRemoval {
            package: PackageId(package),
            name: scenario.initial.packages[package].reexports[reexport]
                .name
                .clone(),
        })
        .collect()
}

/// Returns files whose latest replacement in `ops[..until]` has no later direct
/// observer recognized by [`observed_file()`]. Aggregate and indirect queries
/// may still analyze a pending file. Recomputing from the current history repairs
/// pairings removed or retargeted by later mutations.
pub(super) fn pending_replacements(scenario: &Scenario, until: usize) -> Vec<FileId> {
    pending_with(scenario, until, None)
}

/// Simulates one query retarget so [`settleable_queries()`] can reject changes
/// that do not reduce the final pending set. Tracks each file's latest program
/// because [`observed_file()`] reads it to decide whether a lookup observes.
fn pending_with(
    scenario: &Scenario,
    until: usize,
    observer: Option<(usize, FileId)>,
) -> Vec<FileId> {
    let mut programs: Vec<&Program> = scenario
        .initial
        .files
        .iter()
        .map(|file| &file.program)
        .collect();
    let mut pending: Vec<FileId> = Vec::new();
    for (index, op) in scenario.ops[..until].iter().enumerate() {
        let substituted = match observer {
            Some((at, file)) if at == index => Some(file),
            _ => None,
        };
        if let Some(file) = substituted {
            pending.retain(|candidate| *candidate != file);
            continue;
        }
        match op {
            Op::Edit(edit) => {
                if let Some(program) = programs.get_mut(edit.file.0) {
                    *program = &edit.program;
                }
                if !pending.contains(&edit.file) {
                    pending.push(edit.file);
                }
            },
            Op::Facts(_) | Op::Depends(_) | Op::RemoveReexport(_) => {},
            Op::Query(query) => {
                if let Some(observed) = observed_file(query, &programs) {
                    pending.retain(|candidate| *candidate != observed);
                }
            },
        }
    }
    pending
}

pub(super) fn alter_op(rng: &mut impl Choose, scenario: &mut Scenario) {
    let files = scenario.initial.files.len();
    let shape = Shape::of(&scenario.initial);

    // At `MAX_OPS`, only retargeting can add a direct observer. Prefer a repair,
    // while leaving uniform alteration free to remove observations.
    let settleable = if rng.odds(OBSERVE_EDIT_PERCENT) {
        pick(rng, settleable_queries(scenario))
    } else {
        None
    };
    if let Some((index, file)) = settleable {
        let Op::Query(query) = &mut scenario.ops[index] else {
            panic!("settleable operation {index} is not a query");
        };
        *query = observing_query(rng, &shape, file);
        return;
    }

    let Some(index) = pick(rng, alterable_ops(scenario)) else {
        return;
    };
    let removals = reexport_removals(scenario);
    match &mut scenario.ops[index] {
        Op::Query(query) => *query = different_query(rng, &shape, query),
        Op::Facts(edit) => {
            let replacement = random_facts_edit(rng, &scenario.initial);
            *edit = if replacement != *edit {
                replacement
            } else {
                FactsEdit::Jobs(!matches!(edit, FactsEdit::Jobs(true)))
            };
        },
        Op::Depends(edit) => {
            // For workspace packages, absent and empty dependency lists produce
            // identical `DESCRIPTION` files. Compare rendered files rather than
            // `DependsEdit` values to reject equivalent replacements.
            let renders = |edit: &DependsEdit| {
                scenario
                    .initial
                    .render_description(&edit.package, edit.depends.as_deref())
            };
            match initial_depends_edit(rng, &scenario.initial) {
                Some(replacement)
                    if replacement.package != edit.package ||
                        renders(&replacement) != renders(edit) =>
                {
                    *edit = replacement
                },
                _ => toggle_uninstalled_depend(edit),
            }
        },
        Op::Edit(edit) => {
            let others: Vec<usize> = (0..files).filter(|&file| file != edit.file.0).collect();
            let Some(file) = pick(rng, others) else {
                return;
            };
            edit.file = FileId(file);
        },
        Op::RemoveReexport(removal) => {
            let others: Vec<ReexportRemoval> = removals
                .into_iter()
                .filter(|other| other != removal)
                .collect();
            let Some(other) = pick(rng, others) else {
                return;
            };
            *removal = other;
        },
    }
}

/// Returns query/file substitutions that reduce the pending set after the whole
/// history. Whole-history comparison rejects exchanging observers and queries
/// before a later replacement of the same file. A final replacement with no
/// later query cannot be repaired by retargeting.
pub(super) fn settleable_queries(scenario: &Scenario) -> Vec<(usize, FileId)> {
    let pending = pending_replacements(scenario, scenario.ops.len());
    if pending.is_empty() {
        return Vec::new();
    }

    let mut settleable = Vec::new();
    for (index, op) in scenario.ops.iter().enumerate() {
        if !matches!(op, Op::Query(_)) {
            continue;
        }
        for &file in &pending {
            if pending_with(scenario, scenario.ops.len(), Some((index, file))).len() < pending.len()
            {
                settleable.push((index, file));
            }
        }
    }
    settleable
}

/// Adding or removing a dependency changes the rendered `DESCRIPTION` even
/// for workspace packages, where absent and empty entries render identically.
fn toggle_uninstalled_depend(edit: &mut DependsEdit) {
    let names = edit.depends.get_or_insert_default();
    match names.iter().position(|name| name == UNINSTALLED) {
        Some(position) => {
            names.remove(position);
        },
        None => {
            names.truncate(MAX_DEPENDS - 1);
            names.push(UNINSTALLED.to_string());
        },
    }
}

/// Operations that have another value to take. A lone file leaves an `Edit`
/// nowhere to retarget, and a re-export removal needs another initial edge.
pub(super) fn alterable_ops(scenario: &Scenario) -> Vec<usize> {
    let files = scenario.initial.files.len();
    let removals = reexport_removals(scenario);
    scenario
        .ops
        .iter()
        .enumerate()
        .filter(|(_, op)| match op {
            Op::Query(_) | Op::Facts(_) | Op::Depends(_) => true,
            Op::Edit(_) => files > 1,
            Op::RemoveReexport(removal) => removals.iter().any(|other| other != removal),
        })
        .map(|(index, _)| index)
        .collect()
}

/// Keep the existing distribution for the first draw. A collision switches to
/// a different aggregate without an unbounded rejection loop.
pub(super) fn different_query(rng: &mut impl Choose, shape: &Shape, current: &Query) -> Query {
    let candidate = random_query(rng, shape);
    if candidate != *current {
        return candidate;
    }
    match current {
        Query::AllPackageDependencies => Query::AllWorkspaceFileDependencies,
        _ => Query::AllPackageDependencies,
    }
}
