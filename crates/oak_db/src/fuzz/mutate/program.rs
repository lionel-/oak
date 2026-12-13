//! Mutates source calls, statements, and their nesting.

use oak_semantic::effects::fuzz::callee;
use oak_semantic::effects::fuzz::EffectRecipe;
use oak_semantic::effects::fuzz::Form;
use oak_semantic::effects::fuzz::SourceProvider;
use oak_semantic::effects::TargetAccess;
use oak_semantic::fuzz::Expr;
use oak_semantic::fuzz::Invocation;
use oak_semantic::fuzz::LoopForm;
use oak_semantic::fuzz::Program;
use oak_semantic::fuzz::Stmt;
use oak_semantic::semantic_index::EvalEnv;
use oak_semantic::semantic_index::EvalTiming;

use super::pick;
use crate::fuzz::budgets::MAX_DEPTH;
use crate::fuzz::budgets::MAX_FILES;
use crate::fuzz::budgets::MAX_STATEMENTS;
use crate::fuzz::budgets::MAX_TEXT;
use crate::fuzz::build::function_def;
use crate::fuzz::build::library;
use crate::fuzz::build::shadow;
use crate::fuzz::build::source_with;
use crate::fuzz::choose::binding_name;
use crate::fuzz::choose::change_value;
use crate::fuzz::choose::has_constant;
use crate::fuzz::choose::name_vocabulary;
use crate::fuzz::choose::random_condition;
use crate::fuzz::choose::random_value;
use crate::fuzz::choose::value_statement;
use crate::fuzz::choose::Choose;
use crate::fuzz::generate::UNINSTALLED;
use crate::fuzz::scenario::Scenario;
use crate::fuzz::source_graph::source_file_target;
use crate::fuzz::source_graph::SourceGraph;
use crate::fuzz::targets::SourceCandidates;
use crate::fuzz::traversal::block_at;
use crate::fuzz::traversal::block_at_mut;
use crate::fuzz::traversal::block_mut;
use crate::fuzz::traversal::block_slots;
use crate::fuzz::traversal::child_block;
use crate::fuzz::traversal::count_statements;
use crate::fuzz::traversal::height;
use crate::fuzz::traversal::owner_of;
use crate::fuzz::traversal::program_mut;
use crate::fuzz::traversal::programs;
use crate::fuzz::traversal::rebase_after_removal;
use crate::fuzz::traversal::slot_owner;
use crate::fuzz::traversal::slots_where;
use crate::fuzz::traversal::statement_mut;
use crate::fuzz::traversal::take_statement;
use crate::fuzz::traversal::Slot;

// == Sampling choices ==

// Keep unresolved attachments reachable without dominating live packages.
const UNINSTALLED_PERCENT: u32 = 15;

// == Choice vocabularies ==

const PROVIDERS: [SourceProvider; 3] = [
    SourceProvider::File,
    SourceProvider::Dir,
    SourceProvider::FileOrDir,
];

// == Source edges ==

/// Selects the insertion slot before the target because relative source paths
/// resolve against the containing file's root.
pub(super) fn add_source_edge(rng: &mut impl Choose, scenario: &mut Scenario) {
    let Some(slot) = pick(rng, insertable_block_slots(scenario)) else {
        return;
    };
    let candidates = SourceCandidates::for_owner(&scenario.initial, slot_owner(scenario, &slot));
    let provider = random_provider(rng);
    let target = candidates.target(rng, provider);
    let invocation = random_invocation(rng);
    insert_at(
        rng,
        scenario,
        &slot,
        source_with(&target, provider, invocation),
    );
}

pub(super) fn redirect_source_edge(rng: &mut impl Choose, scenario: &mut Scenario) {
    let Some(slot) = pick(rng, slots_where(scenario, is_source)) else {
        return;
    };
    let candidates = SourceCandidates::for_owner(&scenario.initial, slot_owner(scenario, &slot));
    let Some(Stmt::Effect {
        recipe: EffectRecipe::Source { path, provider },
        ..
    }) = statement_mut(scenario, &slot)
    else {
        panic!("source candidate is not a source: {slot:?}");
    };
    let Some(target) = candidates.redirect(rng, *provider, path) else {
        return;
    };
    *path = target;
}

/// Adds a `source()` call that closes a cycle along an existing path of the
/// initial workspace's `source()` graph, so mutation reaches recovery on
/// purpose rather than through a random target.
pub(super) fn close_cycle(rng: &mut impl Choose, scenario: &mut Scenario) {
    let Some((sourcing, target)) = pick(rng, closable_cycles(scenario)) else {
        return;
    };
    let path = scenario.initial.files[target].path.clone();
    let slot = Slot {
        program: sourcing,
        path: vec![],
    };
    let stmt = source_with(&path, SourceProvider::File, random_invocation(rng));
    insert_at(rng, scenario, &slot, stmt);
}

/// Back-edges `(sourcing, target)` over the initial files whose program has
/// room for another statement. Initial files come first in [`programs()`], so
/// a file's index addresses its program.
///
/// Empty for a graph that already has a cycle, mirroring [`break_cycle()`]:
/// closing more cycles there would let mutated corpus entries accumulate
/// cycles, and every cycle recovery costs the oracle comparisons.
pub(super) fn closable_cycles(scenario: &Scenario) -> Vec<(usize, usize)> {
    let graph = SourceGraph::of_spec(&scenario.initial);
    if graph.is_cyclic() {
        return Vec::new();
    }
    let programs = programs(scenario);
    graph
        .back_edges()
        .into_iter()
        .filter(|&(sourcing, _)| has_room(programs[sourcing]))
        .collect()
}

/// Removes a top-level `source()` call of an initial file whose edge lies on
/// a cycle, so a cyclic descendant can become acyclic again.
pub(super) fn break_cycle(rng: &mut impl Choose, scenario: &mut Scenario) {
    let slots = cycle_edge_slots(scenario);
    remove_slot(rng, scenario, slots);
}

pub(super) fn cycle_edge_slots(scenario: &Scenario) -> Vec<Slot> {
    let initial = &scenario.initial;
    let graph = SourceGraph::of_spec(initial);
    let mut slots = slots_where(scenario, is_source);
    slots.retain(|slot| {
        let Some(file) = initial.files.get(slot.program) else {
            return false;
        };
        let [index] = slot.path.as_slice() else {
            return false;
        };
        let Some(path) = source_file_target(&file.program.statements[*index]) else {
            return false;
        };
        initial
            .files
            .iter()
            .position(|target| target.owner == file.owner && target.path == path)
            .is_some_and(|target| graph.closes_cycle(slot.program, target))
    });
    slots
}

pub(super) fn swap_provider(rng: &mut impl Choose, scenario: &mut Scenario) {
    let Some(slot) = pick(rng, slots_where(scenario, is_source)) else {
        return;
    };
    let candidates = SourceCandidates::for_owner(&scenario.initial, slot_owner(scenario, &slot));
    let Some(Stmt::Effect {
        recipe: EffectRecipe::Source { path, provider },
        ..
    }) = statement_mut(scenario, &slot)
    else {
        panic!("source candidate is not a source: {slot:?}");
    };
    let others: Vec<SourceProvider> = PROVIDERS
        .into_iter()
        .filter(|candidate| candidate != provider)
        .collect();
    let swapped = others[rng.index(others.len())];
    *provider = swapped;

    // Preserve a compatible path. Otherwise redraw so provider swaps do not
    // mostly produce mismatched path kinds.
    if !candidates.accepts(swapped, path) {
        *path = candidates.target(rng, swapped);
    }
}

pub(super) fn flip_invocation(rng: &mut impl Choose, scenario: &mut Scenario) {
    let Some(slot) = pick(rng, slots_where(scenario, is_flippable)) else {
        return;
    };
    let Some(Stmt::Effect { invocation, .. }) = statement_mut(scenario, &slot) else {
        panic!("invocation candidate is not an effect: {slot:?}");
    };
    *invocation = match invocation {
        Invocation::Bare => Invocation::Qualified,
        Invocation::Qualified => Invocation::Bare,
    };
}

// == Statements ==

pub(super) fn insert_statement(rng: &mut impl Choose, scenario: &mut Scenario) {
    let Some(slot) = pick(rng, insertable_block_slots(scenario)) else {
        return;
    };
    let candidates = SourceCandidates::for_owner(&scenario.initial, slot_owner(scenario, &slot));
    let stmt = palette_statement(rng, scenario, &candidates, MAX_DEPTH - slot.path.len());
    insert_at(rng, scenario, &slot, stmt);
}

/// Covers every renderable recipe, not only the seed corpus's `source()` and
/// `library()` calls. `room` limits nesting, and `candidates` belongs to the
/// containing file's root.
fn palette_statement(
    rng: &mut impl Choose,
    scenario: &Scenario,
    candidates: &SourceCandidates,
    room: usize,
) -> Stmt {
    let name = binding_name(rng.index(MAX_FILES));
    match rng.index(12) {
        0 => Stmt::bind(&name, random_value(rng)),
        11 => value_statement(rng, &name, room),
        1 => function_def(&name, vec![]),
        2 => Stmt::use_of(&name),
        3 => library(&attachable(rng, scenario)),
        4 => {
            let provider = random_provider(rng);
            source_with(
                &candidates.target(rng, provider),
                provider,
                random_invocation(rng),
            )
        },
        5 => Stmt::effect(
            EffectRecipe::Assign {
                name,
                value: random_value(rng),
            },
            random_invocation(rng),
        ),
        6 => Stmt::effect(
            EffectRecipe::Rebind {
                name,
                value: Expr::Call {
                    name: "identity".to_string(),
                },
                target: if rng.odds(50) {
                    TargetAccess::Write
                } else {
                    TargetAccess::ReadWrite
                },
            },
            Invocation::Bare,
        ),
        7 => Stmt::effect(
            EffectRecipe::Eval {
                env: if rng.odds(50) {
                    EvalEnv::Current
                } else {
                    EvalEnv::Nested
                },
                timing: if rng.odds(50) {
                    EvalTiming::Eager
                } else {
                    EvalTiming::Lazy
                },
                body: vec![],
            },
            random_invocation(rng),
        ),
        8 => Stmt::effect(EffectRecipe::Quote { body: vec![] }, random_invocation(rng)),
        // The empty hole lets nesting build `bquote(.(source("b.R")))`.
        // Omit it when the destination has no remaining depth.
        9 => Stmt::effect(
            EffectRecipe::QuoteHoles {
                body: match room {
                    0 | 1 => vec![],
                    _ => vec![Stmt::Expr(Expr::Hole(vec![]))],
                },
            },
            random_invocation(rng),
        ),
        _ => Stmt::effect(
            EffectRecipe::Substitute { body: vec![] },
            random_invocation(rng),
        ),
    }
}

pub(super) fn shadow_callee(rng: &mut impl Choose, scenario: &mut Scenario) {
    let Some(slot) = pick(rng, shadowable_slots(scenario)) else {
        return;
    };
    let Some(Stmt::Effect { recipe, .. }) = statement_mut(scenario, &slot) else {
        panic!("shadow candidate is not an effect: {slot:?}");
    };
    let name = callee(recipe).name;
    let Some(program) = program_mut(scenario, slot.program) else {
        panic!("invalid shadow program: {slot:?}");
    };
    let Some((block, index)) = owner_of(&mut program.statements, &slot.path) else {
        panic!("invalid shadow slot: {slot:?}");
    };
    // Put the binding in the callee's own block, immediately before the call.
    block.insert(index, shadow(name));
}

/// Insert immediately after a function binding so the alias reads that
/// function or the rebinding competes with it in the same scope. When two
/// aliases fit, read a package function alongside the local one.
pub(super) fn alias_or_rebind_function(rng: &mut impl Choose, scenario: &mut Scenario) {
    let Some(slot) = pick(rng, function_slots(scenario)) else {
        return;
    };
    let Some(program) = program_mut(scenario, slot.program) else {
        panic!("invalid program for function slot: {slot:?}");
    };
    let room_for_two = count_statements(&program.statements) + 2 <= MAX_STATEMENTS;
    let Some((block, index)) = owner_of(&mut program.statements, &slot.path) else {
        panic!("invalid function slot: {slot:?}");
    };
    let Stmt::Bind { name, .. } = &block[index] else {
        panic!("expected a function binding: {slot:?}");
    };
    let other = if name == "val_0" { "val_1" } else { "val_0" };
    let choice = rng.index(if room_for_two { 3 } else { 2 });
    if choice == 0 || slot.path.len() == MAX_DEPTH {
        let package_alias = if name == "val_2" { "val_3" } else { "val_2" };
        block.insert(index + 1, Stmt::bind(other, Expr::Ident(name.clone())));
        if room_for_two {
            block.insert(
                index + 2,
                Stmt::bind(package_alias, Expr::Ident("stop".to_string())),
            );
        }
        return;
    }

    // Branches must be flat so the mutator can address every nested block.
    // Bind a second function outside the branch and rebind through its name.
    let value = if choice == 1 {
        Expr::Num(1)
    } else {
        Expr::Ident(other.to_string())
    };
    let rebind = Stmt::If {
        condition: random_condition(rng),
        then: vec![Stmt::bind(name, value)],
        otherwise: vec![],
    };
    block.insert(index + 1, rebind);
    if choice == 2 {
        block.insert(index + 1, function_def(other, vec![]));
    }
}

/// Inside a function, only the current frame places `p` in the body.
pub(super) fn write_through_frame(rng: &mut impl Choose, scenario: &mut Scenario, slot: &Slot) {
    let Some(body) = block_mut(scenario, slot) else {
        panic!("invalid function slot: {slot:?}");
    };
    let producer = if rng.odds(50) {
        "environment"
    } else {
        "globalenv"
    };
    let frame = Stmt::bind("e", Expr::Call {
        name: producer.to_string(),
    });
    let write = Stmt::Expr(Expr::Apply {
        package: None,
        name: "assign".to_string(),
        args: vec![
            Expr::Str("p".to_string()),
            Expr::Num(1),
            Expr::Num(-1),
            Expr::Ident("e".to_string()),
        ],
    });
    body.splice(0..0, [frame, write]);
}

pub(super) fn frame_slots(scenario: &Scenario) -> Vec<Slot> {
    let programs = programs(scenario);
    function_slots(scenario)
        .into_iter()
        .filter(|slot| {
            slot.path.len() < MAX_DEPTH &&
                count_statements(&programs[slot.program].statements) + 2 <= MAX_STATEMENTS
        })
        .collect()
}

pub(super) fn function_slots(scenario: &Scenario) -> Vec<Slot> {
    let programs = programs(scenario);
    slots_where(scenario, |stmt| {
        matches!(stmt, Stmt::Bind {
            value: Expr::Function { .. },
            ..
        })
    })
    .into_iter()
    .filter(|slot| has_room(programs[slot.program]))
    .collect()
}

/// Renames one definition or use to a different generated name.
///
/// [`crate::fuzz::choose::name_vocabulary()`] includes declared export names so a rename can leave an export or re-export chain unresolved.
pub(super) fn rename_identifier(rng: &mut impl Choose, scenario: &mut Scenario) {
    let Some(slot) = pick(rng, renameable_slots(scenario)) else {
        return;
    };
    let Some(stmt) = statement_mut(scenario, &slot) else {
        panic!("invalid rename slot: {slot:?}");
    };
    let mut occurrences = identifiers_mut(stmt);
    if occurrences.is_empty() {
        panic!("rename candidate carries no identifier: {slot:?}");
    }
    let occurrence = occurrences.swap_remove(rng.index(occurrences.len()));

    let current = occurrence.clone();
    let others: Vec<String> = name_vocabulary()
        .into_iter()
        .filter(|candidate| *candidate != current)
        .collect();
    *occurrence = others[rng.index(others.len())].clone();
}

pub(super) fn renameable_slots(scenario: &Scenario) -> Vec<Slot> {
    slots_where(scenario, has_identifier)
}

/// Shares [`identifiers_mut()`], so slot eligibility stays in lockstep.
fn has_identifier(stmt: &Stmt) -> bool {
    !identifiers_mut(&mut stmt.clone()).is_empty()
}

/// Returns the identifiers owned by a statement, excluding nested blocks because [`slots_where()`] addresses them separately. An `if` or a loop is a leaf for slots, so its branches' or body's identifiers count as its own. A `for` loop's variable is fixed, see [`oak_semantic::fuzz::LOOP_VARIABLE`].
///
/// `source()` paths and `library()` package names identify files and packages rather than bindings. A `c()` callee is kept so the value scan can fold the call.
fn identifiers_mut(stmt: &mut Stmt) -> Vec<&mut String> {
    match stmt {
        Stmt::Bind { name, value } => definition_with_uses(name, value),
        Stmt::Expr(value) => used_identifiers_mut(value),
        Stmt::Replace { target, value, .. } => definition_with_uses(target, value),
        Stmt::If {
            condition,
            then,
            otherwise,
        } => {
            let mut occurrences = used_identifiers_mut(condition);
            for branch in then.iter_mut().chain(otherwise.iter_mut()) {
                occurrences.extend(identifiers_mut(branch));
            }
            occurrences
        },
        Stmt::Loop { form, body } => {
            let mut occurrences = match form {
                LoopForm::For => Vec::new(),
                LoopForm::While { condition } => used_identifiers_mut(condition),
            };
            for stmt in body {
                occurrences.extend(identifiers_mut(stmt));
            }
            occurrences
        },
        Stmt::Effect { recipe, .. } => match recipe {
            EffectRecipe::Assign { name, value } => definition_with_uses(name, value),
            EffectRecipe::Rebind { name, value, .. } => definition_with_uses(name, value),
            EffectRecipe::Source { .. } |
            EffectRecipe::Attach { .. } |
            EffectRecipe::Eval { .. } |
            EffectRecipe::Quote { .. } |
            EffectRecipe::QuoteHoles { .. } |
            EffectRecipe::Substitute { .. } => Vec::new(),
        },
    }
}

fn definition_with_uses<'stmt>(
    name: &'stmt mut String,
    value: &'stmt mut Expr,
) -> Vec<&'stmt mut String> {
    let mut occurrences = vec![name];
    occurrences.extend(used_identifiers_mut(value));
    occurrences
}

fn used_identifiers_mut(expr: &mut Expr) -> Vec<&mut String> {
    match expr {
        Expr::Ident(name) | Expr::Call { name } => vec![name],
        Expr::Apply { args, .. } => args.iter_mut().flat_map(used_identifiers_mut).collect(),
        Expr::Num(_) |
        Expr::Null |
        Expr::Str(_) |
        Expr::Logical(_) |
        Expr::Function { .. } |
        Expr::Hole(_) => Vec::new(),
    }
}

/// Rewrites one constant without touching any name, so the semantic index
/// changes only in values and name queries can cut off early.
pub(super) fn change_value_at(rng: &mut impl Choose, scenario: &mut Scenario) {
    let Some(slot) = pick(rng, value_slots(scenario)) else {
        return;
    };
    let Some(stmt) = statement_mut(scenario, &slot) else {
        panic!("invalid value slot: {slot:?}");
    };
    if !change_value(rng, stmt) {
        panic!("value candidate holds no constant: {slot:?}");
    }
}

pub(super) fn value_slots(scenario: &Scenario) -> Vec<Slot> {
    slots_where(scenario, has_constant)
}

pub(super) fn reorder_statements(rng: &mut impl Choose, scenario: &mut Scenario) {
    let Some(slot) = pick(rng, reorderable_block_slots(scenario)) else {
        return;
    };
    let Some(block) = block_mut(scenario, &slot) else {
        panic!("selected mutation address is invalid");
    };
    assert!(block.len() >= 2);
    let first = rng.index(block.len());
    let second = (first + 1 + rng.index(block.len() - 1)) % block.len();
    block.swap(first, second);
}

/// Move bodyless statements into nested blocks to exercise context-sensitive
/// effect handling.
pub(super) fn nest_statement(rng: &mut impl Choose, scenario: &mut Scenario) {
    let Some(moved) = pick(rng, nestable_slots(scenario)) else {
        return;
    };
    let Some(mut target) = pick(rng, nest_targets(scenario, &moved)) else {
        panic!("nesting candidate has no destination: {moved:?}");
    };

    let Some(program) = program_mut(scenario, moved.program) else {
        panic!("selected mutation address is invalid");
    };
    let Some(stmt) = take_statement(&mut program.statements, &moved.path) else {
        panic!("selected mutation address is invalid");
    };
    rebase_after_removal(&mut target.path, &moved.path);
    match block_at_mut(&mut program.statements, &target.path) {
        Some(block) => {
            let index = rng.index(block.len() + 1);
            block.insert(index, stmt);
        },
        None => panic!("destination became invalid after moving {moved:?}"),
    }
}

/// Require another block in the same program. A program with only top-level
/// statements offers no destination outside the statement's parent.
pub(super) fn nestable_slots(scenario: &Scenario) -> Vec<Slot> {
    let mut slots = slots_where(scenario, is_bodyless);
    slots.retain(|slot| !nest_targets(scenario, slot).is_empty());
    slots
}

fn nest_targets(scenario: &Scenario, moved: &Slot) -> Vec<Slot> {
    let parent = &moved.path[..moved.path.len() - 1];
    open_block_slots(scenario)
        .into_iter()
        .filter(|slot| slot.program == moved.program && slot.path != parent)
        .collect()
}

pub(super) fn unnest_statement(rng: &mut impl Choose, scenario: &mut Scenario) {
    let deep: Vec<Slot> = slots_where(scenario, |_| true)
        .into_iter()
        .filter(|slot| slot.path.len() >= 2)
        .collect();
    let Some(moved) = pick(rng, deep) else {
        return;
    };

    let depth = moved.path.len();
    let target = moved.path[..depth - 2].to_vec();
    let index = moved.path[depth - 2] + 1;

    let Some(program) = program_mut(scenario, moved.program) else {
        panic!("selected mutation address is invalid");
    };
    let Some(stmt) = take_statement(&mut program.statements, &moved.path) else {
        panic!("selected mutation address is invalid");
    };
    match block_at_mut(&mut program.statements, &target) {
        Some(block) => block.insert(index, stmt),
        None => panic!("destination became invalid after moving {moved:?}"),
    }
}

pub(super) fn remove_slot(rng: &mut impl Choose, scenario: &mut Scenario, slots: Vec<Slot>) {
    let Some(slot) = pick(rng, slots) else {
        return;
    };
    let Some(program) = program_mut(scenario, slot.program) else {
        panic!("selected mutation address is invalid");
    };
    let Some((owner, index)) = owner_of(&mut program.statements, &slot.path) else {
        panic!("selected mutation address is invalid");
    };
    owner.remove(index);
}

/// Callers use [`insertable_block_slots()`] to enforce growth thresholds. The
/// inserted statement's own body determines whether it fits the depth limit.
fn insert_at(rng: &mut impl Choose, scenario: &mut Scenario, slot: &Slot, stmt: Stmt) {
    assert!(slot.path.len() + height(&stmt) <= MAX_DEPTH);
    let Some(program) = program_mut(scenario, slot.program) else {
        panic!("selected mutation address is invalid");
    };
    let Some(block) = block_at_mut(&mut program.statements, &slot.path) else {
        panic!("selected mutation address is invalid");
    };
    let index = rng.index(block.len() + 1);
    block.insert(index, stmt);
}

// == Candidate selection ==

fn open_block_slots(scenario: &Scenario) -> Vec<Slot> {
    let mut slots = block_slots(scenario);
    slots.retain(|slot| slot.path.len() < MAX_DEPTH);
    slots
}

/// Exclude programs that have reached a statement or text threshold before
/// registering an insertion.
pub(super) fn insertable_block_slots(scenario: &Scenario) -> Vec<Slot> {
    let programs = programs(scenario);
    let mut slots = open_block_slots(scenario);
    slots.retain(|slot| has_room(programs[slot.program]));
    slots
}

/// Selects bare calls without an earlier explicit binding in the same block.
pub(super) fn shadowable_slots(scenario: &Scenario) -> Vec<Slot> {
    let programs = programs(scenario);
    slots_where(scenario, |stmt| {
        matches!(stmt, Stmt::Effect {
            invocation: Invocation::Bare,
            ..
        })
    })
    .into_iter()
    .filter(|slot| has_room(programs[slot.program]))
    .filter(|slot| !shadowed_in_its_block(programs[slot.program], slot))
    .collect()
}

/// Detects an equivalent explicit binding earlier in the call's own block, so
/// [`shadow_callee()`] does not spend the statement budget on a duplicate.
/// Enclosing scopes are deliberately ignored because matching their effect would
/// duplicate the builder's scope rules.
fn shadowed_in_its_block(program: &Program, slot: &Slot) -> bool {
    let Some((index, parent)) = slot.path.split_last() else {
        panic!("shadow candidate has no statement path: {slot:?}");
    };
    let Some(block) = block_at(&program.statements, parent) else {
        panic!("invalid shadow candidate block: {slot:?}");
    };
    let Some(Stmt::Effect { recipe, .. }) = block.get(*index) else {
        panic!("shadow candidate is not an effect: {slot:?}");
    };
    let name = callee(recipe).name;
    block[..*index]
        .iter()
        .any(|stmt| matches!(stmt, Stmt::Bind { name: bound, .. } if *bound == name))
}

pub(super) fn reorderable_block_slots(scenario: &Scenario) -> Vec<Slot> {
    let programs = programs(scenario);
    let mut slots = block_slots(scenario);
    slots.retain(
        |slot| match block_at(&programs[slot.program].statements, &slot.path) {
            Some(block) => block.len() >= 2,
            None => panic!("invalid block candidate: {slot:?}"),
        },
    );
    slots
}

fn has_room(program: &Program) -> bool {
    count_statements(&program.statements) < MAX_STATEMENTS && program.render().text.len() < MAX_TEXT
}

/// A statement without a block that is one level high, so it fits any open
/// block. An `if` with branches has no child block but is two levels high.
fn is_bodyless(stmt: &Stmt) -> bool {
    child_block(stmt).is_none() && height(stmt) == 1
}

pub(super) fn is_source(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Effect {
        recipe: EffectRecipe::Source { .. },
        ..
    })
}

/// Qualifying renders `pkg::name()`, so it changes nothing without a package or
/// with infix syntax. Matches `qualifies()` in `oak_semantic`.
pub(super) fn is_flippable(stmt: &Stmt) -> bool {
    let Stmt::Effect { recipe, .. } = stmt else {
        return false;
    };
    let target = callee(recipe);
    target.package.is_some() && target.form == Form::Call
}

fn random_provider(rng: &mut impl Choose) -> SourceProvider {
    PROVIDERS[rng.index(PROVIDERS.len())]
}

fn random_invocation(rng: &mut impl Choose) -> Invocation {
    if rng.odds(50) {
        Invocation::Bare
    } else {
        Invocation::Qualified
    }
}

fn attachable(rng: &mut impl Choose, scenario: &Scenario) -> String {
    let candidates: Vec<&str> = scenario
        .initial
        .installed
        .iter()
        .map(String::as_str)
        .chain(
            scenario
                .initial
                .packages
                .iter()
                .map(|package| package.name.as_str()),
        )
        .filter(|name| *name != "base")
        .collect();
    if candidates.is_empty() || rng.odds(UNINSTALLED_PERCENT) {
        return UNINSTALLED.to_string();
    }
    candidates[rng.index(candidates.len())].to_string()
}
