//! The selection MILP split into its independent blocks, each solved by
//! HiGHS on its own.
//!
//! Two columns are in one block when a row reads both, directly or through
//! other columns; a row is in the block of its columns. Blocks share no
//! column and no row, so the MILP's optimum is the sum of the blocks'
//! optima and the plan is the union of their selections: the split is
//! exact. It happens after the model is built, so every sharing the model
//! offers stays in it; a block is only a part of the model no row links
//! to the rest.
//!
//! Example: a workload of PromQL queries over `data` and SQL queries over
//! `http` and `flows`, no state read across sources, has (at least) three
//! blocks, one per source. Solved together, HiGHS spends most of its time
//! on the hardest block's root cuts and heuristics while carrying the
//! others; solved apart, the easy blocks finish in milliseconds and the
//! blocks run on parallel threads.
//!
//! A column no row reads ([`MilpBlocks::loose_columns`]) takes its
//! cheapest bound; a row that reads no column
//! ([`MilpBlocks::rows_without_columns`]) is checked against 0.

use std::sync::atomic::{AtomicUsize, Ordering};

use good_lp::{Constraint, Expression, IntoAffineExpression, ProblemVariables};
use highs::HighsModelStatus;

/// One column of a [`Milp`]: its objective coefficient, bounds and
/// integrality.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct MilpColumn {
    pub(super) cost: f64,
    pub(super) lower: f64,
    pub(super) upper: f64,
    pub(super) integer: bool,
}

/// One row of a [`Milp`]: `lower` ≤ Σ coefficient × column ≤ `upper`,
/// its `(column, coefficient)` entries ascending by column.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct MilpRow {
    pub(super) lower: f64,
    pub(super) upper: f64,
    pub(super) entries: Vec<(usize, f64)>,
}

/// A minimization MILP as HiGHS takes it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Milp {
    pub(super) columns: Vec<MilpColumn>,
    pub(super) rows: Vec<MilpRow>,
}

impl Milp {
    /// The MILP good_lp hands HiGHS for minimizing `objective` over
    /// `problem`'s variables under `constraints`: a column per variable, in
    /// order, and a row per constraint, in order (good_lp keeps a
    /// constraint as `expression <= 0` or `expression == 0`).
    pub(super) fn of(
        problem: &ProblemVariables,
        objective: &Expression,
        constraints: &[Constraint],
    ) -> Self {
        let column_of = super::column_of(problem);
        let mut columns: Vec<MilpColumn> = problem
            .iter_variables_with_def()
            .map(|(_, definition)| MilpColumn {
                cost: 0.0,
                lower: definition.get_min(),
                upper: definition.get_max(),
                integer: definition.is_integer(),
            })
            .collect();
        for (variable, coefficient) in objective.linear_coefficients() {
            columns[column_of[&variable]].cost += coefficient;
        }
        let rows = constraints
            .iter()
            .map(|constraint| {
                let expression = constraint.expression();
                let upper = -expression.constant();
                let mut entries: Vec<(usize, f64)> = expression
                    .linear_coefficients()
                    .map(|(variable, coefficient)| (column_of[&variable], coefficient))
                    .collect();
                entries.sort_unstable_by_key(|&(column, _)| column);
                MilpRow {
                    lower: if constraint.is_equality() {
                        upper
                    } else {
                        f64::NEG_INFINITY
                    },
                    upper,
                    entries,
                }
            })
            .collect();
        Milp { columns, rows }
    }
}

/// One independent block: its columns and rows, ascending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MilpBlock {
    pub(super) columns: Vec<usize>,
    pub(super) rows: Vec<usize>,
}

/// A [`Milp`]'s independent blocks, ordered by their first column, with
/// the columns and rows in none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MilpBlocks {
    pub(super) blocks: Vec<MilpBlock>,
    /// The columns no row reads, ascending.
    pub(super) loose_columns: Vec<usize>,
    /// The rows that read no column, ascending.
    pub(super) rows_without_columns: Vec<usize>,
}

/// The independent blocks of `milp`.
pub(super) fn independent_blocks(milp: &Milp) -> MilpBlocks {
    let column_count = milp.columns.len();
    // Union-find over the columns: every row joins its columns.
    let mut parent: Vec<usize> = (0..column_count).collect();
    fn root(parent: &mut [usize], mut column: usize) -> usize {
        while parent[column] != column {
            parent[column] = parent[parent[column]];
            column = parent[column];
        }
        column
    }
    for row in &milp.rows {
        if let Some(&(first, _)) = row.entries.first() {
            for &(column, _) in &row.entries[1..] {
                let (a, b) = (root(&mut parent, first), root(&mut parent, column));
                if a != b {
                    parent[a.max(b)] = a.min(b);
                }
            }
        }
    }
    let mut has_row = vec![false; column_count];
    let mut rows_without_columns = Vec::new();
    for (index, row) in milp.rows.iter().enumerate() {
        match row.entries.first() {
            Some(&(first, _)) => has_row[root(&mut parent, first)] = true,
            None => rows_without_columns.push(index),
        }
    }
    // Blocks in the order of their first column.
    let mut block_of_root: Vec<Option<usize>> = vec![None; column_count];
    let mut blocks: Vec<MilpBlock> = Vec::new();
    let mut loose_columns = Vec::new();
    for column in 0..column_count {
        let at = root(&mut parent, column);
        if !has_row[at] {
            loose_columns.push(column);
            continue;
        }
        let block = *block_of_root[at].get_or_insert_with(|| {
            blocks.push(MilpBlock {
                columns: Vec::new(),
                rows: Vec::new(),
            });
            blocks.len() - 1
        });
        blocks[block].columns.push(column);
    }
    for (index, row) in milp.rows.iter().enumerate() {
        if let Some(&(first, _)) = row.entries.first() {
            let block = block_of_root[root(&mut parent, first)].expect("a block per row's columns");
            blocks[block].rows.push(index);
        }
    }
    MilpBlocks {
        blocks,
        loose_columns,
        rows_without_columns,
    }
}

/// The aggregator's bit in HiGHS's `presolve_rule_off`
/// (`kPresolveRuleAggregator`).
const PRESOLVE_AGGREGATOR: i32 = 1 << 12;

/// Whether HiGHS presolves with its aggregator, a rule that substitutes
/// variables through equations. Either way it can lose the optimum or fail, and
/// rarely both ways on one model, so no block's result rests on one way alone
/// where that matters ([`solve_block`]).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) enum Aggregator {
    #[default]
    On,
    Off,
    /// Both, at the same time: the lower objective counts.
    OnAndOff,
    /// Off, in several ways at the same time: with the start, without it, and
    /// without it at [`INTEGER_TOLERANCE_OF_REPEAT`]. The lowest objective counts.
    /// HiGHS can return the start as the optimum, and lose the optimum without one.
    OffInSeveralWays,
}

/// The integer tolerance of a solve that repeats one HiGHS got wrong. At 1e-8
/// and below it fails more often (1 and 4 of 720 random workloads, none at
/// 1e-7).
pub(super) const INTEGER_TOLERANCE_OF_REPEAT: f64 = 1e-7;

/// How HiGHS solves each block.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct HighsSettings<'a> {
    /// HiGHS's primal and MIP feasibility tolerance; its default when
    /// `None`.
    pub(super) feasibility_tolerance: Option<f64>,
    /// How far from a whole number an integer column may be
    /// (`mip_feasibility_tolerance` alone); `feasibility_tolerance` when that is
    /// less, or HiGHS's default of 1e-6 without either.
    pub(super) integer_tolerance: Option<f64>,
    pub(super) aggregator: Aggregator,
    /// Without presolve, the aggregator included.
    pub(super) without_presolve: bool,
    /// Solve the LP relaxation instead of the MILP.
    pub(super) relaxation: bool,
    /// How far above the optimum, relative to it, a block's solve may stop;
    /// 0 solves to the optimum.
    pub(super) relative_gap: f64,
    /// A solution to start from, by column ([`solution_with`]): it changes
    /// how soon the optimum is found, not the optimum.
    pub(super) start: Option<&'a [f64]>,
}

/// A solved [`Milp`]: every column's value and the objective.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct SolvedMilp {
    pub(super) columns: Vec<f64>,
    pub(super) objective: f64,
}

/// Why a [`Milp`] has no solution: the status of the first block (in
/// block order) without one, or HiGHS's failure.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum MilpSolveError {
    Status(HighsModelStatus),
    Solver(String),
}

/// The most threads that solve blocks at once. Each HiGHS solve runs on one
/// thread, so a plan is the same whatever the thread count.
pub(super) const MOST_BLOCK_SOLVER_THREADS: usize = 4;

/// Solves `milp` block by block (`blocks` is [`independent_blocks`] of
/// it), at gap 0, on up to `threads` threads; the result is assembled in
/// block order, so it does not depend on which thread solved which block.
pub(super) fn solve_by_blocks(
    milp: &Milp,
    blocks: &MilpBlocks,
    settings: HighsSettings<'_>,
    threads: usize,
) -> Result<SolvedMilp, MilpSolveError> {
    // The largest blocks first, so a large block does not start last.
    let mut order: Vec<usize> = (0..blocks.blocks.len()).collect();
    order.sort_by_key(|&block| std::cmp::Reverse(blocks.blocks[block].columns.len()));
    let threads = threads.clamp(1, blocks.blocks.len().max(1));
    let mut solved: Vec<Option<BlockResult>> = vec![None; blocks.blocks.len()];
    if threads == 1 {
        for &block in &order {
            solved[block] = Some(solve_block(milp, &blocks.blocks[block], settings));
        }
    } else {
        let next = AtomicUsize::new(0);
        let per_thread: Vec<Vec<(usize, BlockResult)>> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    scope.spawn(|| {
                        let mut done = Vec::new();
                        while let Some(&block) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                            done.push((block, solve_block(milp, &blocks.blocks[block], settings)));
                        }
                        done
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().expect("a block solver thread"))
                .collect()
        });
        for (block, result) in per_thread.into_iter().flatten() {
            solved[block] = Some(result);
        }
    }
    let mut columns = vec![0.0; milp.columns.len()];
    let mut objective = 0.0;
    // Assembled in block order, whichever thread solved a block.
    for (block, result) in blocks.blocks.iter().zip(solved) {
        let (values, block_objective) = result.expect("every block solved")?;
        for (&column, value) in block.columns.iter().zip(values) {
            columns[column] = value;
        }
        objective += block_objective;
    }
    for &column in &blocks.loose_columns {
        let MilpColumn {
            cost, lower, upper, ..
        } = milp.columns[column];
        let value = if cost > 0.0 {
            lower
        } else if cost < 0.0 {
            upper
        } else {
            0.0_f64.clamp(lower, upper)
        };
        if !value.is_finite() {
            return Err(MilpSolveError::Status(HighsModelStatus::Unbounded));
        }
        columns[column] = value;
        objective += cost * value;
    }
    for &row in &blocks.rows_without_columns {
        let MilpRow { lower, upper, .. } = milp.rows[row];
        if lower > HIGHS_PRIMAL_FEASIBILITY_TOLERANCE || upper < -HIGHS_PRIMAL_FEASIBILITY_TOLERANCE
        {
            return Err(MilpSolveError::Status(HighsModelStatus::Infeasible));
        }
    }
    Ok(SolvedMilp { columns, objective })
}

/// A solution of `milp` with the columns of `values` at those values, the
/// other columns the best for them; `None` without one.
pub(super) fn solution_with(
    milp: &Milp,
    values: impl Iterator<Item = (usize, f64)>,
    threads: usize,
) -> Option<Vec<f64>> {
    let mut fixed = milp.clone();
    for (column, value) in values {
        fixed.columns[column].lower = value;
        fixed.columns[column].upper = value;
    }
    let blocks = independent_blocks(&fixed);
    let solved = solve_by_blocks(&fixed, &blocks, HighsSettings::default(), threads);
    solved.ok().map(|solved| solved.columns)
}

/// `milp` as one HiGHS problem, every column and row in one block: what
/// the planner solved before the split, kept for tests that compare the
/// two.
#[cfg(test)]
pub(super) fn solve_whole(
    milp: &Milp,
    settings: HighsSettings<'_>,
) -> Result<SolvedMilp, MilpSolveError> {
    let block = MilpBlock {
        columns: (0..milp.columns.len()).collect(),
        rows: (0..milp.rows.len()).collect(),
    };
    let (columns, objective) = solve_block(milp, &block, settings)?;
    Ok(SolvedMilp { columns, objective })
}

/// HiGHS's default primal feasibility tolerance (absolute), to which a
/// row that reads no column is checked against 0.
const HIGHS_PRIMAL_FEASIBILITY_TOLERANCE: f64 = 1e-7;

/// A solved block's column values (in its column order) and objective.
type BlockResult = Result<(Vec<f64>, f64), MilpSolveError>;

/// Solves `block` of `milp`, with and without the aggregator and the start as
/// `settings` say.
/// Further ways are tried until one finds a solution: the other way, then
/// without the start and at [`INTEGER_TOLERANCE_OF_REPEAT`], and after a failure
/// without presolve. That there is none
/// is the result only when two ways say so, and a failure of HiGHS only when
/// every way ends in one or they do not agree.
///
/// Of two solutions the lower objective counts, the first at a tie, so the result
/// does not depend on which is found first.
fn solve_block(milp: &Milp, block: &MilpBlock, settings: HighsSettings<'_>) -> BlockResult {
    let way = |aggregator| HighsSettings {
        aggregator,
        ..settings
    };
    let (on, off) = (way(Aggregator::On), way(Aggregator::Off));
    let repeat = HighsSettings {
        start: None,
        integer_tolerance: Some(INTEGER_TOLERANCE_OF_REPEAT),
        ..off
    };
    let without_start = HighsSettings { start: None, ..off };
    let without_presolve = HighsSettings {
        without_presolve: true,
        ..without_start
    };
    let solve = |settings| solve_one_way(milp, block, settings);
    let (first, others) = match (settings.aggregator, settings.start) {
        (Aggregator::On, _) => (vec![on], vec![off, repeat]),
        (Aggregator::Off, _) => (vec![off], vec![on, repeat]),
        (Aggregator::OnAndOff, _) => (vec![on, off], vec![repeat]),
        (Aggregator::OffInSeveralWays, Some(_)) => (vec![off, without_start, repeat], vec![on]),
        (Aggregator::OffInSeveralWays, None) => (vec![off, repeat], vec![on]),
    };
    let mut results = solve_at_once(milp, block, &first);
    let mut others = others.into_iter();
    let mut tried_without_presolve = false;
    loop {
        let found = results.iter().filter_map(|result| result.as_ref().ok());
        if let Some(best) = found.min_by(|a, b| a.1.total_cmp(&b.1)) {
            return Ok(best.clone());
        }
        let without_solution = results.iter().filter(|result| {
            matches!(
                result,
                Err(MilpSolveError::Status(
                    HighsModelStatus::Infeasible | HighsModelStatus::UnboundedOrInfeasible
                ))
            )
        });
        if without_solution.count() >= 2 {
            return Err(MilpSolveError::Status(HighsModelStatus::Infeasible));
        }
        // HiGHS's presolve can fail where there is no solution. Without it a large
        // block takes long, so only then.
        let failed = |result: &BlockResult| matches!(result, Err(MilpSolveError::Solver(_)));
        let after_failure =
            (!tried_without_presolve && results.iter().any(failed)).then_some(without_presolve);
        match others.next().or(after_failure) {
            Some(settings) => {
                tried_without_presolve |= settings.without_presolve;
                results.push(solve(settings));
            }
            None => {
                let failure = |result: &BlockResult| {
                    matches!(result, Err(MilpSolveError::Solver(_))).then(|| result.clone())
                };
                let last = results.last().expect("a result").clone();
                return results.iter().find_map(failure).unwrap_or(last);
            }
        }
    }
}

/// Solves `block` of `milp` in each of `ways` at the same time, in their order.
fn solve_at_once(milp: &Milp, block: &MilpBlock, ways: &[HighsSettings<'_>]) -> Vec<BlockResult> {
    let Some((last, others)) = ways.split_last() else {
        return Vec::new();
    };
    std::thread::scope(|scope| {
        let solve = |way| scope.spawn(move || solve_one_way(milp, block, way));
        let others: Vec<_> = others.iter().copied().map(solve).collect();
        let last = solve_one_way(milp, block, *last);
        let mut results: Vec<BlockResult> = others
            .into_iter()
            .map(|solver| solver.join().expect("a block solver thread"))
            .collect();
        results.push(last);
        results
    })
}

/// Solves `block` of `milp` as its own HiGHS problem: its columns and rows
/// in their order in `milp`, at gap 0 on one thread.
fn solve_one_way(milp: &Milp, block: &MilpBlock, settings: HighsSettings<'_>) -> BlockResult {
    let mut problem = highs::RowProblem::default();
    let mut position = std::collections::HashMap::with_capacity(block.columns.len());
    let columns: Vec<highs::Col> = block
        .columns
        .iter()
        .enumerate()
        .map(|(at, &column)| {
            position.insert(column, at);
            let MilpColumn {
                cost,
                lower,
                upper,
                integer,
            } = milp.columns[column];
            problem.add_column_with_integrality(cost, lower..=upper, integer)
        })
        .collect();
    for &row in &block.rows {
        let MilpRow {
            lower,
            upper,
            ref entries,
        } = milp.rows[row];
        problem.add_row(
            lower..=upper,
            entries
                .iter()
                .map(|&(column, coefficient)| (columns[position[&column]], coefficient)),
        );
    }
    let mut model = problem
        .try_optimise(highs::Sense::Minimise)
        .map_err(|status| MilpSolveError::Solver(format!("{status:?}")))?;
    model.set_option("mip_rel_gap", settings.relative_gap);
    model.set_option("mip_abs_gap", 0.0);
    model.set_option("output_flag", false);
    model.set_option("threads", 1);
    if let Some(tolerance) = settings.feasibility_tolerance {
        model.set_option("primal_feasibility_tolerance", tolerance);
        model.set_option("mip_feasibility_tolerance", tolerance);
    }
    if let Some(tolerance) = settings.integer_tolerance {
        let least = settings.feasibility_tolerance.unwrap_or(tolerance);
        model.set_option("mip_feasibility_tolerance", tolerance.min(least));
    }
    if settings.aggregator == Aggregator::Off {
        model.set_option("presolve_rule_off", PRESOLVE_AGGREGATOR);
    }
    if settings.without_presolve {
        model.set_option("presolve", "off");
    }
    if settings.relaxation {
        model.set_option("solve_relaxation", true);
    }
    if let Some(start) = settings.start {
        let values: Vec<f64> = block.columns.iter().map(|&column| start[column]).collect();
        model
            .try_set_solution(Some(&values), None, None, None)
            .map_err(|status| MilpSolveError::Solver(format!("{status:?}")))?;
    }
    let solved = model
        .try_solve()
        .map_err(|status| MilpSolveError::Solver(format!("{status:?}")))?;
    if settings.relaxation && solved.status() != HighsModelStatus::Optimal {
        return Err(MilpSolveError::Status(solved.status()));
    }
    let values =
        super::solution_columns(&solved, block.columns.len()).map_err(MilpSolveError::Status)?;
    Ok((values, solved.objective_value()))
}

#[cfg(test)]
mod tests;
