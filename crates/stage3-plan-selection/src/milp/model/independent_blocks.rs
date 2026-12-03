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

use good_lp::{Constraint, Expression, ProblemVariables};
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
        let _ = (problem, objective, constraints);
        todo!("Milp::of")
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
    let _ = milp;
    todo!("independent_blocks")
}

/// How HiGHS solves each block.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct HighsSettings {
    /// HiGHS's primal and MIP feasibility tolerance; its default when
    /// `None`.
    pub(super) feasibility_tolerance: Option<f64>,
    /// Solve the LP relaxation instead of the MILP.
    pub(super) relaxation: bool,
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
    settings: HighsSettings,
    threads: usize,
) -> Result<SolvedMilp, MilpSolveError> {
    let _ = (milp, blocks, settings, threads);
    todo!("solve_by_blocks")
}

/// `milp` as one HiGHS problem, every column and row in one block: what
/// the planner solved before the split, kept for tests that compare the
/// two.
#[cfg(test)]
pub(super) fn solve_whole(milp: &Milp, settings: HighsSettings) -> Result<SolvedMilp, MilpSolveError> {
    let _ = (milp, settings);
    todo!("solve_whole")
}

#[cfg(test)]
mod tests;
