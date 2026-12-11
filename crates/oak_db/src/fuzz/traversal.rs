//! Addresses programs and nested blocks shared by validation and mutation.

use oak_semantic::effects::fuzz::EffectRecipe;
use oak_semantic::fuzz::Block;
use oak_semantic::fuzz::Expr;
use oak_semantic::fuzz::LoopForm;
use oak_semantic::fuzz::Program;
use oak_semantic::fuzz::Stmt;

use crate::fuzz::scenario::Op;
use crate::fuzz::scenario::Scenario;
use crate::fuzz::spec::FileId;
use crate::fuzz::spec::Owner;

// == Scenario traversal ==

/// Address a statement by its program and index path through nested blocks.
#[derive(Clone, Debug)]
pub(super) struct Slot {
    pub(super) program: usize,
    pub(super) path: Vec<usize>,
}

/// Include programs from the initial workspace and every edit replacement.
pub(super) fn programs(scenario: &Scenario) -> Vec<&Program> {
    sited_programs(scenario)
        .into_iter()
        .map(|(_, program)| program)
        .collect()
}

/// Match the file and operation labels in the artifact when reporting a
/// rejected program.
pub(super) enum ProgramSite {
    File(usize),
    Op(usize),
}

impl ProgramSite {
    pub(super) fn render(&self) -> String {
        match self {
            ProgramSite::File(index) => format!("file [{index}]"),
            ProgramSite::Op(index) => format!("op {index}"),
        }
    }
}

/// Share the traversal between validation and mutation so both include edit
/// replacements in the same order.
pub(super) fn sited_programs(scenario: &Scenario) -> Vec<(ProgramSite, &Program)> {
    let mut out: Vec<(ProgramSite, &Program)> = scenario
        .initial
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| (ProgramSite::File(index), &file.program))
        .collect();
    out.extend(
        scenario
            .ops
            .iter()
            .enumerate()
            .filter_map(|(index, op)| match op {
                Op::Edit(edit) => Some((ProgramSite::Op(index), &edit.program)),
                Op::Query(_) | Op::Facts(_) | Op::Depends(_) | Op::RemoveReexport(_) => None,
            }),
    );
    out
}

/// Returns the owner whose root resolves relative paths in `slot`. An edit
/// replacement retains the owner of the file it replaces.
pub(super) fn slot_owner(scenario: &Scenario, slot: &Slot) -> Owner {
    let file = match sited_programs(scenario)[slot.program].0 {
        ProgramSite::File(index) => FileId(index),
        ProgramSite::Op(index) => match &scenario.ops[index] {
            Op::Edit(edit) => edit.file,
            Op::Query(_) | Op::Facts(_) | Op::Depends(_) | Op::RemoveReexport(_) => {
                panic!("slot {slot:?} does not address an edit")
            },
        },
    };
    scenario.initial.file(file).owner
}

fn programs_mut(scenario: &mut Scenario) -> Vec<&mut Program> {
    let mut out: Vec<&mut Program> = scenario
        .initial
        .files
        .iter_mut()
        .map(|file| &mut file.program)
        .collect();
    out.extend(scenario.ops.iter_mut().filter_map(|op| match op {
        Op::Edit(edit) => Some(&mut edit.program),
        Op::Query(_) | Op::Facts(_) | Op::Depends(_) | Op::RemoveReexport(_) => None,
    }));
    out
}

pub(super) fn program_mut(scenario: &mut Scenario, index: usize) -> Option<&mut Program> {
    programs_mut(scenario).into_iter().nth(index)
}

pub(super) fn statement_mut<'scenario>(
    scenario: &'scenario mut Scenario,
    slot: &Slot,
) -> Option<&'scenario mut Stmt> {
    let program = program_mut(scenario, slot.program)?;
    let (owner, index) = owner_of(&mut program.statements, &slot.path)?;
    owner.get_mut(index)
}

pub(super) fn block_mut<'scenario>(
    scenario: &'scenario mut Scenario,
    slot: &Slot,
) -> Option<&'scenario mut Block> {
    let program = program_mut(scenario, slot.program)?;
    block_at_mut(&mut program.statements, &slot.path)
}

pub(super) fn slots_where(scenario: &Scenario, keep: impl Fn(&Stmt) -> bool) -> Vec<Slot> {
    let mut slots = Vec::new();
    for (index, program) in programs(scenario).into_iter().enumerate() {
        let mut path = Vec::new();
        collect_statement_slots(&program.statements, index, &mut path, &keep, &mut slots);
    }
    slots
}

fn collect_statement_slots(
    block: &Block,
    program: usize,
    path: &mut Vec<usize>,
    keep: &impl Fn(&Stmt) -> bool,
    slots: &mut Vec<Slot>,
) {
    for (index, stmt) in block.iter().enumerate() {
        path.push(index);
        if keep(stmt) {
            slots.push(Slot {
                program,
                path: path.clone(),
            });
        }
        if let Some(body) = child_block(stmt) {
            collect_statement_slots(body, program, path, keep, slots);
        }
        path.pop();
    }
}

/// Every block, addressed by the path of the statement that owns it. The empty
/// path is a program's top level.
pub(super) fn block_slots(scenario: &Scenario) -> Vec<Slot> {
    let mut slots = Vec::new();
    for (index, program) in programs(scenario).into_iter().enumerate() {
        slots.push(Slot {
            program: index,
            path: Vec::new(),
        });
        let mut path = Vec::new();
        collect_block_slots(&program.statements, index, &mut path, &mut slots);
    }
    slots
}

fn collect_block_slots(
    block: &Block,
    program: usize,
    path: &mut Vec<usize>,
    slots: &mut Vec<Slot>,
) {
    for (index, stmt) in block.iter().enumerate() {
        let Some(body) = child_block(stmt) else {
            continue;
        };
        path.push(index);
        slots.push(Slot {
            program,
            path: path.clone(),
        });
        collect_block_slots(body, program, path, slots);
        path.pop();
    }
}

// == Block navigation ==

pub(super) fn block_at<'block>(block: &'block Block, path: &[usize]) -> Option<&'block Block> {
    let mut current = block;
    for &index in path {
        current = child_block(current.get(index)?)?;
    }
    Some(current)
}

pub(super) fn block_at_mut<'block>(
    block: &'block mut Block,
    path: &[usize],
) -> Option<&'block mut Block> {
    let mut current = block;
    for &index in path {
        current = child_block_mut(current.get_mut(index)?)?;
    }
    Some(current)
}

pub(super) fn owner_of<'block>(
    block: &'block mut Block,
    path: &[usize],
) -> Option<(&'block mut Block, usize)> {
    let (last, parent) = path.split_last()?;
    let owner = block_at_mut(block, parent)?;
    if *last >= owner.len() {
        return None;
    }
    Some((owner, *last))
}

pub(super) fn take_statement(block: &mut Block, path: &[usize]) -> Option<Stmt> {
    let (owner, index) = owner_of(block, path)?;
    Some(owner.remove(index))
}

/// Rebases a block address after `removed` was taken out from under it.
pub(super) fn rebase_after_removal(path: &mut [usize], removed: &[usize]) {
    let Some((last, parent)) = removed.split_last() else {
        return;
    };
    if path.len() <= parent.len() || path[..parent.len()] != *parent {
        return;
    }
    if path[parent.len()] > *last {
        path[parent.len()] -= 1;
    }
}

/// The one nested block a statement owns, which slots address.
///
/// An `if` or a loop is a leaf here: [`Scenario::validate()`] holds its
/// branches or body to [`is_flat_statement()`]s, so no slot needs to address
/// inside them. They still count towards [`height()`].
pub(super) fn child_block(stmt: &Stmt) -> Option<&Block> {
    match stmt {
        Stmt::Bind { value, .. } | Stmt::Expr(value) => expr_block(value),
        Stmt::Effect { recipe, .. } => recipe_block(recipe),
        Stmt::Replace { .. } | Stmt::If { .. } | Stmt::Loop { .. } => None,
    }
}

fn expr_block(expr: &Expr) -> Option<&Block> {
    match expr {
        Expr::Function { body } | Expr::Hole(body) => Some(body),
        Expr::Num(_) |
        Expr::Null |
        Expr::Ident(_) |
        Expr::Str(_) |
        Expr::Logical(_) |
        Expr::Apply { .. } |
        Expr::Call { .. } => None,
    }
}

fn recipe_block(recipe: &EffectRecipe) -> Option<&Block> {
    match recipe {
        EffectRecipe::Eval { body, .. } |
        EffectRecipe::Quote { body } |
        EffectRecipe::QuoteHoles { body } |
        EffectRecipe::Substitute { body } => Some(body),
        EffectRecipe::Assign { value, .. } | EffectRecipe::Rebind { value, .. } => {
            expr_block(value)
        },
        EffectRecipe::Source { .. } | EffectRecipe::Attach { .. } => None,
    }
}

fn child_block_mut(stmt: &mut Stmt) -> Option<&mut Block> {
    match stmt {
        Stmt::Bind { value, .. } | Stmt::Expr(value) => expr_block_mut(value),
        Stmt::Effect { recipe, .. } => recipe_block_mut(recipe),
        Stmt::Replace { .. } | Stmt::If { .. } | Stmt::Loop { .. } => None,
    }
}

fn expr_block_mut(expr: &mut Expr) -> Option<&mut Block> {
    match expr {
        Expr::Function { body } | Expr::Hole(body) => Some(body),
        Expr::Num(_) |
        Expr::Null |
        Expr::Ident(_) |
        Expr::Str(_) |
        Expr::Logical(_) |
        Expr::Apply { .. } |
        Expr::Call { .. } => None,
    }
}

fn recipe_block_mut(recipe: &mut EffectRecipe) -> Option<&mut Block> {
    match recipe {
        EffectRecipe::Eval { body, .. } |
        EffectRecipe::Quote { body } |
        EffectRecipe::QuoteHoles { body } |
        EffectRecipe::Substitute { body } => Some(body),
        EffectRecipe::Assign { value, .. } | EffectRecipe::Rebind { value, .. } => {
            expr_block_mut(value)
        },
        EffectRecipe::Source { .. } | EffectRecipe::Attach { .. } => None,
    }
}

/// Count occupied statement levels. Empty bodies add no depth.
pub(super) fn height(stmt: &Stmt) -> usize {
    if let Stmt::If {
        then, otherwise, ..
    } = stmt
    {
        return if then.is_empty() && otherwise.is_empty() {
            1
        } else {
            2
        };
    }
    if let Stmt::Loop { body, .. } = stmt {
        return if body.is_empty() { 1 } else { 2 };
    }
    match child_block(stmt) {
        Some(body) => 1 + body.iter().map(height).max().unwrap_or(0),
        None => 1,
    }
}

/// Counts an `if` or a loop as one statement, like any other leaf: its
/// branches or body hold only flat statements, whose size the rendered-text limit bounds.
pub(super) fn count_statements(block: &Block) -> usize {
    block
        .iter()
        .map(|stmt| 1 + child_block(stmt).map_or(0, count_statements))
        .sum()
}

/// A statement without a nested block or effect, the only kind an `if`
/// branch or a loop body may hold.
pub(super) fn is_flat_statement(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Bind { value, .. } | Stmt::Expr(value) | Stmt::Replace { value, .. } => {
            is_flat_expr(value)
        },
        Stmt::Effect { .. } | Stmt::If { .. } | Stmt::Loop { .. } => false,
    }
}

/// An expression without a nested block.
pub(super) fn is_flat_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Num(_) |
        Expr::Null |
        Expr::Ident(_) |
        Expr::Str(_) |
        Expr::Logical(_) |
        Expr::Call { .. } => true,
        Expr::Apply { args, .. } => args.iter().all(is_flat_expr),
        Expr::Function { .. } | Expr::Hole(_) => false,
    }
}

/// Whether every block in `stmt` is one slots can address: an expression
/// holds a block only as its whole value, an `if` holds flat branches, a loop
/// a flat body, and call arguments and conditions hold none.
pub(super) fn is_addressable(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Bind { value, .. } | Stmt::Expr(value) => is_block_or_flat(value),
        Stmt::Replace { value, .. } => is_flat_expr(value),
        Stmt::Effect { recipe, .. } => match recipe {
            EffectRecipe::Assign { value, .. } | EffectRecipe::Rebind { value, .. } => {
                is_block_or_flat(value)
            },
            EffectRecipe::Source { .. } |
            EffectRecipe::Attach { .. } |
            EffectRecipe::Eval { .. } |
            EffectRecipe::Quote { .. } |
            EffectRecipe::QuoteHoles { .. } |
            EffectRecipe::Substitute { .. } => true,
        },
        Stmt::If {
            condition,
            then,
            otherwise,
        } => {
            is_flat_expr(condition) &&
                then.iter().all(is_flat_statement) &&
                otherwise.iter().all(is_flat_statement)
        },
        Stmt::Loop { form, body } => {
            let condition = match form {
                LoopForm::For => true,
                LoopForm::While { condition } => is_flat_expr(condition),
            };
            condition && body.iter().all(is_flat_statement)
        },
    }
}

fn is_block_or_flat(expr: &Expr) -> bool {
    matches!(expr, Expr::Function { .. } | Expr::Hole(_)) || is_flat_expr(expr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rebase_changes_only_later_siblings_and_their_descendants() {
        let cases = [
            (vec![2, 3], vec![1], vec![1, 3]),
            (vec![0, 2, 3], vec![0, 1], vec![0, 1, 3]),
            (vec![0, 0], vec![0, 1], vec![0, 0]),
            (vec![1, 2], vec![0, 1], vec![1, 2]),
            (vec![0], vec![0, 1], vec![0]),
            (vec![], vec![0], vec![]),
        ];
        for (mut path, removed, expected) in cases {
            rebase_after_removal(&mut path, &removed);
            assert_eq!(path, expected);
        }
    }
}
