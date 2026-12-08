//! Cost model 1's latency bounds: rows of the selection MILP that keep the
//! plan within each query's `max_latency_ms`, each group latency bound and
//! each round's interval. A round's queries are all issued at its clock's
//! tick, so the bounds are those of a deterministic schedule (no queueing):
//!
//! - per query: its query-time latency $E_q \le$ `max_latency_ms` ($E_q$
//!   the query-time work it reads, each execution once, plus its fixed
//!   cost per request; the freshness wait is not bounded);
//! - per group $G$ with bound $L$ (Graham's list-scheduling bound):
//!   $CP_G + W_G / (P - B(x)) \le L$, the value the plan report gives:
//!   $W_G$ the query-time work of $G$'s queries in core-ms, an execution
//!   several of them read once; $CP_G$ the $E_q$ summed along a chain of
//!   [`QueryDependency`]; $P$ the deployment's cores
//!   (`DataPlaneExecution::cpu_cores`); $B(x)$ the plan's ingest and
//!   precompute cores. Without $P$: $CP_G \le L$;
//! - per round, for each clock and each set of clocks whose ticks
//!   coincide: $W + T \cdot B(x) \le T \cdot P$, $W$ their queries' work,
//!   $T$ the shortest of their intervals (only with $P$).
//!
//! A group's row is not linear: it divides by the free cores. It holds at
//! breakpoints $b$ of the background instead: a binary says whether
//! $B(x) \ge b$, and then $CP + W / (P - b) \le L$. Every plan the report
//! accepts meets these rows, as its own background is at least $b$. A plan
//! that meets them and not the report's bound adds a breakpoint just below
//! its background ([`missing_breakpoint`]), and the solve repeats.
//!
//! A target no plan meets, or none together with the others, is best
//! effort ([`solve_within_latency_targets`]); the rounds' rows always hold.
//!
//! The rows are worst-case: a dependent requested in a fraction of the
//! rounds counts in full, and of an exclusive choice's alternatives (at
//! most one requested per round) the work and critical path are each
//! scenario's (one alternative per choice), every scenario bounded.
//! Before the MILP, a query-time execution whose least query-time latency
//! is over the bound of every query that may read it is left out
//! ([`over_every_readers_bound`]).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashSet};

use good_lp::{constraint, variable, Constraint, Expression, ProblemVariables, Variable};

use asap_cost::{
    dependency_chains, ingest_decode_cpu_core_seconds_per_second, request_fixed_cost,
    round_scenarios, CostInputs, LatencyTarget,
};
use asap_types::ir::properties::ExecutionTiming;
use asap_types::stages::PhysicalCandidateId;
use asap_types::workload::{
    greatest_common_divisor, DataWorkload, GroupLatencyBound, QueryDependency, QueryRecurrence,
    RepeatedDemand,
};

use super::{
    at_ingestion, once_per_request, solve_selection, solve_selection_for, SelectionInputs,
    SelectionMilpError, SelectionVariables, SolvedSelection,
};
use crate::cost::ExecutionCosts;
use crate::selectable::QueryId;

/// The most distinct clocks whose coinciding sets are enumerated; with
/// more, only the set of the clocks that coincide with every other one is
/// bounded beside each clock alone.
const MOST_ENUMERATED_CLOCKS: usize = 12;

/// The least limit a target's row is scaled by, ms (a target may be 0).
const LEAST_LIMIT_MS: f64 = 1e-6;

/// The relative tolerance on a target, the report's: a plan within it meets
/// the target.
const TOLERANCE: f64 = asap_cost::LATENCY_TARGET_TOLERANCE;

/// What a target's rows are scaled to: its limit is this much. The solver
/// holds a row to 1e-6 (HiGHS's `mip_feasibility_tolerance`), so to 1e-8 of
/// the limit, well within [`TOLERANCE`].
const LIMIT_IN_ROWS: f64 = 100.0;

/// The least distance from a plan's background to a breakpoint below it,
/// relative to the cores: twenty times what the solver's least feasibility
/// tolerance, 1e-10, can hide.
const LEAST_BREAKPOINT_STEP: f64 = 2e-9;

/// The relative gap a [`Goal::Completion`] solve stops at. Its plan shows
/// only that a least latency fits the rounds: the latency is held by a row,
/// so no gap changes it, and no such plan is returned.
const COMPLETION_GAP: f64 = 0.5;

/// Half of how far above its least a target's value, or a sum of excesses,
/// may be, relative ([`asap_cost::LEAST_LATENCY_TOLERANCE`]). One half is
/// how exactly the breakpoints find the least: each further digit costs
/// about as many solves again. The other is left to the cheapest plan, whose
/// cost would otherwise depend on which of the nearly equal least plans a
/// solve happened to return. A limit that can be met holds to [`TOLERANCE`].
const HALF_LEAST_TOLERANCE: f64 = 0.5 * asap_cost::LEAST_LATENCY_TOLERANCE;

/// What the latency rows read beside the selection's inputs.
pub(crate) struct LatencyBoundInputs<'a> {
    /// The time one run of each execution and edge takes at query time, ms
    /// (`Quantity::QueryMsPerRun`): $E_q$'s.
    pub(crate) query_ms: &'a ExecutionCosts,
    /// The CPU time of that run, ms (`Quantity::QueryCpuMsPerRun`): $W$'s.
    pub(crate) query_cpu_ms: &'a ExecutionCosts,
    /// CPU core-seconds per second of each execution and edge
    /// (`Quantity::CpuCoreSecondsPerSecond`): the background of the
    /// ingestion-time ones.
    pub(crate) cpu: &'a ExecutionCosts,
    pub(crate) group_latency_bounds: &'a [GroupLatencyBound],
    pub(crate) query_dependencies: &'a [QueryDependency],
    pub(crate) cost_inputs: &'a CostInputs,
    pub(crate) data: &'a DataWorkload,
}

/// One latency target in a solve: its limit, and whether the solve may
/// exceed it.
#[derive(Debug, Clone, Copy)]
struct TargetLimit {
    target: LatencyTarget,
    limit_ms: f64,
    /// `None`: a hard row. `Some`: the plan may be over it, the relative
    /// excess counted in this sum.
    excess: Option<Excess>,
}

/// Which sum a target's relative excess counts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Excess {
    /// Targets some plan meets.
    Meetable,
    /// Targets no plan meets, over their least achievable latency.
    Unmeetable,
}

/// What a solve with latency rows minimizes.
#[derive(Debug, Clone, Copy)]
enum Goal {
    /// The plan's cost per second.
    Cost,
    /// The plan's cost per second, to within [`COMPLETION_GAP`]: some cheap
    /// plan of those the rows allow.
    Completion,
    /// The sum of relative excesses.
    LeastExcess(Excess),
    /// A target's value, known to be at most `most_ms`; whether it is within
    /// `stated_ms` is decided to [`TOLERANCE`].
    LeastValue {
        target: LatencyTarget,
        most_ms: f64,
        stated_ms: f64,
    },
}

/// What one solve with latency rows reads: the inputs, each answered
/// query's reach, the executions left out before the MILP, the targets'
/// limits, the most each excess sum may be, and the goal.
#[derive(Clone, Copy)]
pub(crate) struct LatencyModel<'a> {
    bounds: &'a LatencyBoundInputs<'a>,
    readers: &'a [Reader],
    pub(super) excluded: &'a [bool],
    /// Some plan the rows allow, when one is known: the solve starts from it
    /// and leaves out the executions dearer than it.
    pub(super) feasible: Option<&'a SolvedSelection>,
    /// The background cores the group rows hold at, ascending: what every
    /// plan uses, then the breakpoints.
    background_breakpoints: &'a [f64],
    /// [`least_query_ms`].
    least_ms: &'a [f64],
    limits: &'a [TargetLimit],
    /// The rounds that must fit, of [`coinciding_clocks`].
    rounds: &'a [Round],
    /// `(Meetable, Unmeetable)`; `None`: no bound.
    most_excess: (Option<f64>, Option<f64>),
    goal: Goal,
    /// Solve at the solver's least feasibility tolerance: its default let a
    /// plan pass a breakpoint its background reaches.
    pub(super) at_least_tolerance: bool,
}

impl LatencyModel<'_> {
    /// Whether the solve minimizes cost, so its optimum is a plan cost.
    pub(super) fn minimizes_cost(&self) -> bool {
        matches!(self.goal, Goal::Cost | Goal::Completion)
    }

    /// The cost per second, less the request overhead, of `feasible` when the
    /// solve minimizes cost: another goal's optimum may cost more.
    pub(super) fn feasible_cost_per_second(&self) -> Option<f64> {
        self.feasible
            .filter(|_| self.minimizes_cost())
            .map(|plan| plan.cost_per_second_without_request_overhead)
    }

    /// The most `limit`'s target may exceed it by, relative; `None`: no
    /// bound.
    fn most_excess_of(&self, limit: &TargetLimit) -> Option<f64> {
        match limit.excess {
            None => Some(0.0),
            Some(Excess::Meetable) => self.most_excess.0,
            Some(Excess::Unmeetable) => self.most_excess.1,
        }
    }

    /// The target the solve minimizes, if one.
    fn goal_target(&self) -> Option<LatencyTarget> {
        match self.goal {
            Goal::LeastValue { target, .. } => Some(target),
            Goal::Cost | Goal::Completion | Goal::LeastExcess(_) => None,
        }
    }

    /// Whether a row or the goal reads a group's latency.
    fn reads_a_group(&self) -> bool {
        self.limits
            .iter()
            .map(|limit| limit.target)
            .chain(self.goal_target())
            .any(|target| matches!(target, LatencyTarget::Group(_)))
    }

    /// The queries some row or the goal reads.
    pub(super) fn queries_in_rows(&self, selection: &SelectionInputs<'_>) -> BTreeSet<usize> {
        self.limits
            .iter()
            .map(|limit| limit.target)
            .chain(self.goal_target())
            .flat_map(|target| match target {
                LatencyTarget::Query(query) => vec![query],
                LatencyTarget::Group(group) => {
                    answered(selection, &self.bounds.group_latency_bounds[group])
                }
            })
            .chain(self.rounds.iter().flat_map(|round| round.queries.clone()))
            .collect()
    }

    /// How far above the optimum, relative to it, the solve may stop.
    pub(super) fn relative_gap(&self) -> f64 {
        match self.goal {
            Goal::Completion => COMPLETION_GAP,
            Goal::Cost | Goal::LeastExcess(_) | Goal::LeastValue { .. } => 0.0,
        }
    }
}

/// Queries issued at one instant, which must finish within `interval_ms`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Round {
    interval_ms: u64,
    queries: Vec<usize>,
}

/// One answered query as the latency rows read it.
#[derive(Debug, Clone)]
struct Reader {
    query: QueryId,
    answering: Vec<usize>,
    /// Executions it may read, from its answering ones down the selectable
    /// edges, stopping at ingestion time; ascending.
    reach: BTreeSet<usize>,
    /// Edges between them, by position.
    edges: Vec<usize>,
    /// Its fixed latency per request, ms.
    request_ms: f64,
    /// Its fixed CPU per request (every step's), ms.
    request_cpu_ms: f64,
    /// Steps per request, each its CPU.
    steps: f64,
    /// Rounds of steps per request over the query threads, each its time.
    step_rounds: f64,
    /// Its clock: (interval, phase within the interval), ms; `None` for a
    /// query that does not repeat on a fixed interval.
    clock: Option<(u64, u64)>,
}

/// Whether any latency row applies: a query with a bound, a group bound,
/// or the deployment's cores (the rounds).
pub(crate) fn any_latency_bound(
    entries: &[asap_types::workload::QueryWorkloadEntry],
    group_latency_bounds: &[GroupLatencyBound],
    cost_inputs: &CostInputs,
) -> bool {
    entries
        .iter()
        .any(|entry| entry.requirements.max_latency_ms.is_some())
        || !group_latency_bounds.is_empty()
        || cost_inputs.data_plane_execution.cpu_cores.is_some()
}

/// Each answered query's reach, fixed costs and clock; a query with a
/// scalar root (`42`) reads nothing and takes its fixed costs.
fn readers(selection: &SelectionInputs<'_>, cost_inputs: &CostInputs) -> Vec<Reader> {
    let selectable = selection.selectable;
    let mut by_query: BTreeMap<QueryId, Vec<usize>> = (0..selection.entries.len())
        .map(|query| (QueryId(query), Vec::new()))
        .collect();
    for (query, answering) in selectable.answering() {
        by_query
            .entry(*query)
            .or_default()
            .extend(answering.iter().copied());
    }
    by_query
        .into_iter()
        .map(|(query, answering)| {
            let entry = selection.entries.get(query.0);
            let fixed = request_fixed_cost(entry, cost_inputs);
            let mut reach = BTreeSet::new();
            let mut edges = Vec::new();
            let mut stack = answering.clone();
            while let Some(execution) = stack.pop() {
                if !reach.insert(execution) || at_ingestion(selection, execution) {
                    continue;
                }
                for input in 0..selectable.input_count(execution) {
                    for &position in selectable.edges_into(execution, input) {
                        edges.push(position);
                        stack.push(selectable.edges()[position].producer);
                    }
                }
            }
            edges.sort_unstable();
            edges.dedup();
            let clock = match entry.map(|entry| &entry.recurrence) {
                Some(QueryRecurrence::Repeated(RepeatedDemand::FixedIntervalAt {
                    interval,
                    evaluation_phase,
                    ..
                })) if interval.0 > 0 => {
                    let interval = u64::from(interval.0);
                    Some((interval, evaluation_phase.0 % interval))
                }
                _ => None,
            };
            Reader {
                query,
                answering,
                reach,
                edges,
                request_ms: fixed.latency_ms,
                request_cpu_ms: fixed.cpu_ms,
                steps: fixed.steps,
                step_rounds: fixed.step_rounds,
                clock,
            }
        })
        .collect()
}

/// Execution `index`'s query-time work per run at the largest retention
/// its readers may need, ms (0 when it could not be costed).
fn work_ms(costs: &ExecutionCosts, index: usize) -> f64 {
    costs.per_execution_at_largest_retention[index]
        .as_ref()
        .copied()
        .unwrap_or(0.0)
        .max(0.0)
}

/// Edge `position`'s producer-dependent share of `costs`, ms: its
/// consumer's time reading that producer less its time reading the one
/// the consumer's own share assumes, so it may be negative.
fn edge_work_ms(costs: &ExecutionCosts, position: usize) -> f64 {
    costs.per_edge[position].unwrap_or(0.0)
}

/// Per input of execution `index`, the least any edge into it takes off
/// the execution's time, at most 0, ms.
fn least_edge_share_ms(
    selection: &SelectionInputs<'_>,
    query_ms: &ExecutionCosts,
    index: usize,
) -> Vec<f64> {
    let selectable = selection.selectable;
    (0..selectable.input_count(index))
        .map(|input| {
            selectable
                .edges_into(index, input)
                .iter()
                .map(|&position| edge_work_ms(query_ms, position))
                .fold(0.0, f64::min)
        })
        .collect()
}

/// Per execution, its least query-time latency, ms: its own time and, per
/// input, the cheapest producer beneath it; the inputs' largest, a lower
/// bound whatever they share. 0 at ingestion time.
fn least_query_ms(selection: &SelectionInputs<'_>, query_ms: &ExecutionCosts) -> Vec<f64> {
    // Depth-first, in post-order; an execution on a cycle of selectable
    // edges counts what is below it once (0 for the edge closing the cycle).
    fn least_of(
        index: usize,
        selection: &SelectionInputs<'_>,
        query_ms: &ExecutionCosts,
        least: &mut Vec<Option<f64>>,
        open: &mut BTreeSet<usize>,
    ) -> f64 {
        if let Some(known) = least[index] {
            return known;
        }
        if at_ingestion(selection, index) || !open.insert(index) {
            return 0.0;
        }
        let selectable = selection.selectable;
        let shares = least_edge_share_ms(selection, query_ms, index);
        let all_shares: f64 = shares.iter().sum();
        // The inputs' largest, each with the most the others may take off.
        let mut largest_input = all_shares;
        for (input, share) in shares.iter().enumerate() {
            let cheapest = selectable
                .edges_into(index, input)
                .iter()
                .filter(|&&position| query_ms.per_edge[position].is_some())
                .map(|&position| {
                    let producer = selectable.edges()[position].producer;
                    edge_work_ms(query_ms, position)
                        + least_of(producer, selection, query_ms, least, open)
                })
                .fold(f64::INFINITY, f64::min);
            if cheapest.is_finite() {
                largest_input = largest_input.max(cheapest + all_shares - share);
            }
        }
        open.remove(&index);
        let value = (work_ms(query_ms, index) + largest_input).max(0.0);
        least[index] = Some(value);
        value
    }
    let count = selection.selectable.executions().len();
    let mut least = vec![None; count];
    let mut open = BTreeSet::new();
    (0..count)
        .map(|index| least_of(index, selection, query_ms, &mut least, &mut open))
        .collect()
}

/// Per execution, whether it is a query-time execution whose least
/// query-time latency, plus a reader's fixed cost per request, is over the
/// hard limit in `limits` of every query that may read it. Compared in f64,
/// away from the solver's tolerances.
fn over_every_readers_bound(
    selection: &SelectionInputs<'_>,
    bounds: &LatencyBoundInputs<'_>,
    readers: &[Reader],
    least_ms: &[f64],
    limits: &[TargetLimit],
) -> Vec<bool> {
    let hard_limit: BTreeMap<usize, f64> = limits
        .iter()
        .filter_map(|limit| match (limit.target, limit.excess) {
            (LatencyTarget::Query(query), None) => Some((query, limit.limit_ms)),
            _ => None,
        })
        .collect();
    let execution = &bounds.cost_inputs.data_plane_execution;
    (0..least_ms.len())
        .map(|index| {
            let mut readers_of = readers
                .iter()
                .filter(|reader| reader.reach.contains(&index))
                .peekable();
            !at_ingestion(selection, index)
                && readers_of.peek().is_some()
                && readers_of.all(|reader| {
                    let least = (reader.request_ms + least_ms[index])
                        .max(execution.request_latency_floor_ms);
                    hard_limit
                        .get(&reader.query.0)
                        .is_some_and(|bound| least > bound * (1.0 + 1e-9))
                })
        })
        .collect()
}

/// What each query may take at most in a solve of `model`, ms.
#[derive(Default)]
struct MostQueryMs {
    /// Its latency: its own limit.
    latency: BTreeMap<usize, f64>,
    /// Its latency and, over the deployment's cores, its CPU time: the limit
    /// of each group it is in, less the least latencies of the queries
    /// before and after it on its longest chain (the group's latency is at
    /// least $CP + W / P$).
    latency_and_cpu: BTreeMap<usize, f64>,
}

/// Each limit with the most excess its sum allows and, under a goal to
/// lower a target's value, that value so far. A query without one is
/// absent. Example: a group of least 2,694 ms whose third query takes at
/// least 2,077 ms leaves 617 ms to the first.
fn most_query_ms(selection: &SelectionInputs<'_>, model: &LatencyModel<'_>) -> MostQueryMs {
    let bounds = model.bounds;
    let least_latency: BTreeMap<usize, f64> = model
        .readers
        .iter()
        .map(|reader| {
            let least = reader
                .answering
                .iter()
                .map(|&index| model.least_ms[index])
                .fold(f64::INFINITY, f64::min);
            (reader.query.0, reader.request_ms + least)
        })
        .collect();
    let mut most = MostQueryMs::default();
    let mut limit_target = |target: LatencyTarget, limit_ms: f64| {
        let group = match target {
            LatencyTarget::Query(query) => {
                let known = most.latency.entry(query).or_insert(f64::INFINITY);
                *known = known.min(limit_ms);
                return;
            }
            LatencyTarget::Group(group) => &bounds.group_latency_bounds[group],
        };
        for scenario in round_scenarios(&answered(selection, group), selection.entries) {
            for chain in dependency_chains(&scenario, bounds.query_dependencies) {
                let least: f64 = chain.iter().map(|query| least_latency[query]).sum();
                for query in chain {
                    let left = limit_ms - (least - least_latency[&query]);
                    let known = most.latency_and_cpu.entry(query).or_insert(f64::INFINITY);
                    *known = known.min(left);
                }
            }
        }
    };
    for limit in model.limits {
        if let Some(excess) = model.most_excess_of(limit) {
            let limit_ms = limit.limit_ms.max(LEAST_LIMIT_MS) * (1.0 + excess + 10.0 * TOLERANCE);
            limit_target(limit.target, limit_ms);
        }
    }
    if let Goal::LeastValue {
        target, most_ms, ..
    } = model.goal
    {
        limit_target(target, most_ms * (1.0 + 10.0 * TOLERANCE));
    }
    most
}

/// The executions and edges no plan has `reader` read within `most_ms` of
/// its latency and `per_cpu_ms` times its CPU time: the cheapest path down to
/// each, and the least latency beneath it, is over it.
fn unreadable_within(
    selection: &SelectionInputs<'_>,
    bounds: &LatencyBoundInputs<'_>,
    reader: &Reader,
    least_ms: &[f64],
    most_ms: f64,
    per_cpu_ms: f64,
) -> (BTreeSet<usize>, BTreeSet<usize>) {
    let selectable = selection.selectable;
    let most_ms = most_ms - reader.request_ms - per_cpu_ms * reader.request_cpu_ms;
    // The cheapest path above each execution, by relaxation to a fixed
    // point (times are not negative).
    let mut above: BTreeMap<usize, f64> = reader.answering.iter().map(|&e| (e, 0.0)).collect();
    let mut open: Vec<usize> = reader.answering.clone();
    let through = |above: &BTreeMap<usize, f64>, position: usize| -> Option<f64> {
        let edge = selectable.edges()[position];
        let consumer = edge.consumer;
        let input = selection.physical.edge(edge.edge).input_index_of_consumer;
        // The consumer's time with this producer, the other inputs taking
        // off the most they may.
        let taken_by = |costs| {
            let shares = least_edge_share_ms(selection, costs, consumer);
            let others = shares.iter().sum::<f64>() - shares[input];
            (work_ms(costs, consumer) + others + edge_work_ms(costs, position)).max(0.0)
        };
        let cpu = per_cpu_ms * taken_by(bounds.query_cpu_ms);
        Some(above.get(&consumer)? + taken_by(bounds.query_ms) + cpu)
    };
    while let Some(consumer) = open.pop() {
        if at_ingestion(selection, consumer) {
            continue;
        }
        for input in 0..selectable.input_count(consumer) {
            for &position in selectable.edges_into(consumer, input) {
                let producer = selectable.edges()[position].producer;
                let Some(ms) = through(&above, position) else {
                    continue;
                };
                if above.get(&producer).is_none_or(|&known| ms < known) {
                    above.insert(producer, ms);
                    open.push(producer);
                }
            }
        }
    }
    let executions = reader
        .reach
        .iter()
        .copied()
        .filter(|index| {
            above
                .get(index)
                .is_none_or(|ms| ms + least_ms[*index] > most_ms)
        })
        .collect();
    let edges = reader
        .edges
        .iter()
        .copied()
        .filter(|&position| {
            let producer = selectable.edges()[position].producer;
            through(&above, position).is_none_or(|ms| ms + least_ms[producer] > most_ms)
        })
        .collect();
    (executions, edges)
}

/// One reader's variables: its reads of executions and of edges.
struct ReadVariables {
    executions: BTreeMap<usize, Variable>,
    edges: BTreeMap<usize, Variable>,
    /// $E_q$, ms.
    latency: Expression,
}

/// The latency rows of `model` over the selection's `variables` and the
/// executions `kept`, their variables added to `problem`, and the goal's
/// expression (empty when the goal is the cost), and per breakpoint after the
/// first whether the background reaches it (empty when no group is read).
pub(crate) fn latency_bound_rows(
    selection: &SelectionInputs<'_>,
    model: &LatencyModel<'_>,
    variables: &SelectionVariables,
    kept: &[bool],
    problem: &mut ProblemVariables,
) -> (Vec<Constraint>, Expression, Vec<Variable>) {
    let bounds = model.bounds;
    let selectable = selection.selectable;
    let mut rows = Vec::new();
    // The readers some row or the goal reads.
    let needed = model.queries_in_rows(selection);
    let readers: Vec<&Reader> = model
        .readers
        .iter()
        .filter(|reader| needed.contains(&reader.query.0))
        .collect();
    // Per reader: reads as a flow down its selected path (what it reads of
    // a consumer flows into exactly one selected producer per input, at
    // most the edge's y; a producer is read at least as much as any edge
    // into it), and E_q.
    let most_query_ms = most_query_ms(selection, model);
    // Per execution, whether only one query may read it: a query-time
    // execution is selected only when some query reads it ((F)), so then its
    // x and y are that query's reads.
    let mut reader_count = vec![0_usize; selectable.executions().len()];
    for reader in model.readers {
        for &index in &reader.reach {
            reader_count[index] += 1;
        }
    }
    let has_one_reader: Vec<bool> = reader_count
        .iter()
        .enumerate()
        .map(|(index, &count)| count == 1 && !at_ingestion(selection, index))
        .collect();
    let cores = bounds.cost_inputs.data_plane_execution.cpu_cores;
    let per_cpu_ms = cores.map_or(0.0, |cores| 1.0 / f64::from(cores));
    let reads: Vec<ReadVariables> = readers
        .iter()
        .map(|reader| {
            let (mut unread, mut unread_edges) = (BTreeSet::new(), BTreeSet::new());
            for (most, per_cpu_ms) in [
                (&most_query_ms.latency, 0.0),
                (&most_query_ms.latency_and_cpu, per_cpu_ms),
            ] {
                if let Some(&most) = most.get(&reader.query.0) {
                    let least_ms = model.least_ms;
                    let (executions, edges) =
                        unreadable_within(selection, bounds, reader, least_ms, most, per_cpu_ms);
                    unread.extend(executions);
                    unread_edges.extend(edges);
                }
            }
            let executions: BTreeMap<usize, Variable> = reader
                .reach
                .iter()
                .filter(|&&index| kept[index] && !unread.contains(&index))
                .map(|&index| match has_one_reader[index] {
                    true => (index, variables.x[index]),
                    false => (index, problem.add(variable().min(0).max(1))),
                })
                .collect();
            for &index in unread.iter().filter(|&&index| has_one_reader[index]) {
                rows.push(constraint!(variables.x[index] <= 0.0));
            }
            for &index in &reader.answering {
                if let (Some(&z), Some(&read)) = (
                    variables.z.get(&(reader.query, index)),
                    executions.get(&index),
                ) {
                    rows.push(constraint!(read >= z));
                } else if let (true, Some(&z)) = (
                    unread.contains(&index),
                    variables.z.get(&(reader.query, index)),
                ) {
                    rows.push(constraint!(z <= 0.0));
                }
            }
            let runs = |index: usize| match once_per_request(selection, index) {
                true => 1.0,
                false => reader.step_rounds,
            };
            let mut latency = Expression::from(reader.request_ms);
            let mut edges = BTreeMap::new();
            let mut flows: BTreeMap<(usize, usize), Expression> = BTreeMap::new();
            for &position in &reader.edges {
                let Some(&y) = variables.y.get(&position) else {
                    continue;
                };
                let edge = selectable.edges()[position];
                if !executions.contains_key(&edge.consumer) {
                    continue;
                }
                let input = selection.physical.edge(edge.edge).input_index_of_consumer;
                // An input all of whose producers are out of reach is not
                // read, nor is its consumer.
                let flow = flows.entry((edge.consumer, input)).or_default();
                let only_reader = has_one_reader[edge.consumer];
                if only_reader && unread_edges.contains(&position) {
                    rows.push(constraint!(y <= 0.0));
                }
                let producer = match executions.get(&edge.producer) {
                    Some(&producer) if !unread_edges.contains(&position) => producer,
                    _ => continue,
                };
                let read = match only_reader {
                    true => y,
                    false => {
                        let read = problem.add(variable().min(0).max(1));
                        rows.push(constraint!(read <= y));
                        read
                    }
                };
                // Between an only reader's executions (F) says it already.
                if !has_one_reader[edge.producer] {
                    rows.push(constraint!(producer >= read));
                }
                *flow += read;
                let d = edge_work_ms(bounds.query_ms, position);
                latency += d * runs(edge.consumer) * read;
                edges.insert(position, read);
            }
            // Those of an only reader are the structure's rows.
            for ((consumer, _), flow) in flows {
                if !has_one_reader[consumer] {
                    rows.push(constraint!(flow == executions[&consumer]));
                }
            }
            for (&index, &read) in &executions {
                if !at_ingestion(selection, index) {
                    latency += work_ms(bounds.query_ms, index) * runs(index) * read;
                }
            }
            // The deployment's least request latency (a constant beside the
            // work, so `max(floor, work) <= bound` is `work <= bound` once
            // the floor is within it, which `over_every_readers_bound`
            // checks; CP takes the larger of the two in a variable).
            let floor_ms = bounds
                .cost_inputs
                .data_plane_execution
                .request_latency_floor_ms;
            if floor_ms > 0.0 {
                let floored = problem.add(variable().min(floor_ms));
                // To 1e-9 of the floor.
                let scale = 1e3 / floor_ms;
                rows.push(constraint!(scale * floored >= scale * latency));
                latency = Expression::from(floored);
            }
            ReadVariables {
                executions,
                edges,
                latency,
            }
        })
        .collect();
    let position_of: BTreeMap<usize, usize> = readers
        .iter()
        .enumerate()
        .map(|(position, reader)| (reader.query.0, position))
        .collect();
    let cores = cores.map(f64::from);
    let background = background_cores(selection, bounds, variables, kept, problem, &mut rows);
    // The query-time work of the readers at `members` (positions in
    // `readers`), every step's, an execution or edge several of them read
    // once, for the most steps any of them runs it: where their steps differ
    // (`steps`, ascending), a variable per number of steps, each the steps
    // above the one before. Also the most the work can be.
    let work_of = |members: &[usize], problem: &mut ProblemVariables, rows: &mut Vec<_>| {
        let (mut work, mut most) = (Expression::default(), 0.0);
        let mut steps: Vec<f64> = members.iter().map(|&m| readers[m].steps).collect();
        steps.sort_by(f64::total_cmp);
        steps.dedup();
        let mut once: BTreeMap<(bool, usize, usize), Variable> = BTreeMap::new();
        // The reads of a share that takes work off: it counts only where it
        // is read.
        let mut reads_of_shares: BTreeMap<(bool, usize, usize), Expression> = BTreeMap::new();
        for &member in members {
            let reader = readers[member];
            work += reader.request_cpu_ms;
            most += reader.request_cpu_ms;
            let mut use_once = |key: (bool, usize), index: usize, cpu_ms: f64, read: Variable| {
                let runs = match once_per_request(selection, index) {
                    true => &[1.0][..],
                    false => &steps[..],
                };
                let mut before = 0.0;
                for (level, &run) in runs.iter().enumerate() {
                    if level > 0 && run > reader.steps {
                        break;
                    }
                    let key = (key.0, key.1, level);
                    let used = *once.entry(key).or_insert_with(|| {
                        let used = problem.add(variable().min(0).max(1));
                        work += cpu_ms * (run - before) * used;
                        most += f64::max(cpu_ms * (run - before), 0.0);
                        used
                    });
                    match cpu_ms < 0.0 {
                        true => *reads_of_shares.entry(key).or_insert(-1.0 * used) += read,
                        false => rows.push(constraint!(used >= read)),
                    }
                    before = run;
                }
            };
            for (&index, &read) in &reads[member].executions {
                if !at_ingestion(selection, index) {
                    let cpu_ms = work_ms(bounds.query_cpu_ms, index);
                    use_once((false, index), index, cpu_ms, read);
                }
            }
            for (&position, &read) in &reads[member].edges {
                let consumer = selectable.edges()[position].consumer;
                let cpu_ms = edge_work_ms(bounds.query_cpu_ms, position);
                use_once((true, position), consumer, cpu_ms, read);
            }
        }
        for (_, reads_less_used) in reads_of_shares {
            rows.push(constraint!(reads_less_used >= 0.0));
        }
        (work, most)
    };
    let positions = |queries: &[usize]| -> Vec<usize> {
        queries.iter().map(|query| position_of[query]).collect()
    };
    // Per breakpoint after the first, whether the background reaches it.
    let reaches: Vec<Variable> = match cores {
        // Only a group's latency depends on the free cores.
        Some(p) if model.reads_a_group() => {
            rows.push(constraint!(background.clone() <= p * (1.0 - TOLERANCE)));
            model.background_breakpoints[1..]
                .iter()
                .map(|&b| {
                    let reached = problem.add(variable().binary());
                    rows.push(constraint!(background.clone() <= b + (p - b) * reached));
                    reached
                })
                .collect()
        }
        _ => Vec::new(),
    };
    for pair in reaches.windows(2) {
        rows.push(constraint!(pair[1] <= pair[0]));
    }
    // What each target's value is at least, in units of `unit_ms`: a query's
    // $E_q$, a group's $CP + W / (P - b)$ per scenario and chain at every
    // breakpoint reached. `most_ms`: the most the value may be, when the
    // solve bounds it.
    let parts_of = |target: LatencyTarget,
                    unit_ms: f64,
                    most_ms: Option<f64>,
                    problem: &mut ProblemVariables,
                    rows: &mut Vec<Constraint>|
     -> Vec<Expression> {
        let group = match target {
            LatencyTarget::Query(query) => {
                return vec![(1.0 / unit_ms) * reads[position_of[&query]].latency.clone()]
            }
            LatencyTarget::Group(group) => &bounds.group_latency_bounds[group],
        };
        let mut parts = Vec::new();
        for scenario in round_scenarios(&answered(selection, group), selection.entries) {
            let paths = dependency_chains(&scenario, bounds.query_dependencies)
                .into_iter()
                .map(|chain| -> Expression {
                    chain
                        .iter()
                        .map(|query| (1.0 / unit_ms) * reads[position_of[query]].latency.clone())
                        .sum()
                });
            let Some(p) = cores else {
                parts.extend(paths);
                continue;
            };
            let (work, most_work) = work_of(&positions(&scenario), problem, rows);
            let per_core = |b: f64| 1.0 / (unit_ms * (p - b));
            let least = per_core(model.background_breakpoints[0]);
            let most_work = most_ms.map_or(most_work, |ms| most_work.min(ms / (unit_ms * least)));
            let spread = problem.add(variable().min(0));
            rows.push(constraint!(spread >= least * work.clone()));
            for (&b, &reached) in model.background_breakpoints[1..].iter().zip(&reaches) {
                let not_reached = (per_core(b) - least) * most_work * (1.0 - reached);
                rows.push(constraint!(
                    spread >= per_core(b) * work.clone() - not_reached
                ));
            }
            parts.extend(paths.map(|path| path + spread));
        }
        parts
    };
    // Rows relative to their limit, so one tolerance fits every target.
    let (mut meetable, mut unmeetable) = (Expression::default(), Expression::default());
    for limit in model.limits {
        let limit_ms = limit.limit_ms.max(LEAST_LIMIT_MS);
        let within = match limit.excess {
            None => Expression::from(1.0),
            Some(sum) => {
                let excess = problem.add(variable().min(0));
                match sum {
                    Excess::Meetable => meetable += excess,
                    Excess::Unmeetable => unmeetable += excess,
                }
                Expression::from(excess) + 1.0
            }
        };
        let most_ms = model
            .most_excess_of(limit)
            .map(|excess| limit_ms * (1.0 + excess + 10.0 * TOLERANCE));
        let unit_ms = limit_ms / LIMIT_IN_ROWS;
        for part in parts_of(limit.target, unit_ms, most_ms, problem, &mut rows) {
            rows.push(constraint!(part <= LIMIT_IN_ROWS * within.clone()));
        }
    }
    let (most_meetable, most_unmeetable) = model.most_excess;
    for (sum, most) in [(&meetable, most_meetable), (&unmeetable, most_unmeetable)] {
        if let Some(most) = most {
            rows.push(constraint!(
                LIMIT_IN_ROWS * sum.clone() <= LIMIT_IN_ROWS * most
            ));
        }
    }
    let goal = match model.goal {
        Goal::Cost | Goal::Completion => Expression::default(),
        Goal::LeastExcess(Excess::Meetable) => meetable,
        Goal::LeastExcess(Excess::Unmeetable) => unmeetable,
        Goal::LeastValue {
            target,
            most_ms,
            stated_ms,
        } => {
            let largest = problem.add(variable().min(0));
            let unit_ms = match most_ms.is_finite() {
                true => most_ms,
                false => stated_ms,
            }
            .max(LEAST_LIMIT_MS)
                / LIMIT_IN_ROWS;
            let most_ms = most_ms
                .is_finite()
                .then_some(most_ms * (1.0 + 10.0 * TOLERANCE));
            for part in parts_of(target, unit_ms, most_ms, problem, &mut rows) {
                rows.push(constraint!(largest >= part));
            }
            Expression::from(largest)
        }
    };
    // Rounds.
    if let Some(p) = cores {
        for round in model.rounds {
            let budget = round.interval_ms as f64;
            for scenario in round_scenarios(&round.queries, selection.entries) {
                let (work, _) = work_of(&positions(&scenario), problem, &mut rows);
                rows.push(constraint!(
                    work + budget * background.clone() <= budget * p
                ));
            }
        }
    }
    (rows, goal, reaches)
}

/// The queries of `group` the plan answers.
fn answered(selection: &SelectionInputs<'_>, group: &GroupLatencyBound) -> Vec<usize> {
    group
        .query_indices
        .iter()
        .copied()
        .filter(|&query| query < selection.entries.len())
        .collect()
}

/// Whether candidate `v` is kept at ingestion time.
fn kept_at_ingestion(selection: &SelectionInputs<'_>, v: PhysicalCandidateId) -> bool {
    selection.physical.physical_candidates[v.0]
        .physical_properties
        .timing()
        == ExecutionTiming::IngestionTime
}

/// $B(x)$: the plan's ingest and precompute CPU cores, those of its
/// ingestion-time executions at the retention $h_v$ their readers need and
/// of the edges into them, plus the decode of arriving samples every plan
/// pays. Where a store has no $h_v$, what its selected readers read
/// (`ExecutionCosts::reads_of_stores_without_bound`), a variable added to
/// `problem` with its rows.
fn background_cores(
    selection: &SelectionInputs<'_>,
    bounds: &LatencyBoundInputs<'_>,
    variables: &SelectionVariables,
    kept: &[bool],
    problem: &mut ProblemVariables,
    rows: &mut Vec<Constraint>,
) -> Expression {
    let selectable = selection.selectable;
    let mut background = Expression::from(ingest_decode_cpu_core_seconds_per_second(
        bounds.data,
        bounds.cost_inputs,
    ));
    // A store without h_v: the most of its selected reads.
    let mut stores: BTreeMap<usize, Variable> = BTreeMap::new();
    for read in &bounds.cpu.reads_of_stores_without_bound {
        let selected = read
            .reader
            .variable(read.execution, &variables.y, &variables.z);
        if let (Some(selected), true) = (selected, at_ingestion(selection, read.execution)) {
            let store = *stores
                .entry(read.execution)
                .or_insert_with(|| problem.add(variable().min(0)));
            rows.push(constraint!(store >= read.used * selected));
        }
    }
    for &store in stores.values() {
        background += store;
    }
    for (index, &kept) in kept.iter().enumerate() {
        if kept && at_ingestion(selection, index) && !stores.contains_key(&index) {
            let cores = bounds.cpu.per_execution[index]
                .as_ref()
                .copied()
                .unwrap_or(0.0);
            background += cores * variables.x[index];
        }
    }
    // What a store's CPU grows by with its retention.
    for (v, h) in &variables.h {
        let per_retained_second = bounds.cpu.retention_cost_per_retained_second.get(v);
        if let (Some(&cores), true) = (per_retained_second, kept_at_ingestion(selection, *v)) {
            background += cores * h.seconds();
        }
    }
    for (&position, &y) in &variables.y {
        if at_ingestion(selection, selectable.edges()[position].consumer) {
            background += edge_work_ms(bounds.cpu, position) * y;
        }
    }
    background
}

/// Each clock of the readers alone, and each largest set of clocks whose
/// ticks coincide (pairwise, their phases agree modulo the gcd of their
/// intervals, which by the generalized Chinese remainder theorem is when
/// all of them tick at one instant): the shortest interval among them and
/// the queries on them.
fn coinciding_clocks(readers: &[Reader]) -> Vec<Round> {
    let clocks: Vec<(u64, u64)> = readers
        .iter()
        .filter_map(|reader| reader.clock)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let on = |set: &[usize]| -> Round {
        let interval = set.iter().map(|&c| clocks[c].0).min().expect("a clock");
        let members = readers
            .iter()
            .filter(|reader| {
                reader
                    .clock
                    .is_some_and(|clock| set.iter().any(|&c| clocks[c] == clock))
            })
            .map(|reader| reader.query.0)
            .collect();
        Round {
            interval_ms: interval,
            queries: members,
        }
    };
    let coincide = |a: usize, b: usize| {
        let ((ta, pa), (tb, pb)) = (clocks[a], clocks[b]);
        let gcd = greatest_common_divisor(ta, tb).max(1);
        pa % gcd == pb % gcd
    };
    let mut sets: Vec<Vec<usize>> = (0..clocks.len()).map(|c| vec![c]).collect();
    if clocks.len() <= MOST_ENUMERATED_CLOCKS {
        let compatible: Vec<Vec<usize>> = (1u32..(1 << clocks.len()))
            .map(|mask| {
                (0..clocks.len())
                    .filter(|&c| mask & (1 << c) != 0)
                    .collect::<Vec<_>>()
            })
            .filter(|set| set.len() >= 2)
            .filter(|set| {
                set.iter()
                    .enumerate()
                    .all(|(i, &a)| set[i + 1..].iter().all(|&b| coincide(a, b)))
            })
            .collect();
        sets.extend(
            compatible
                .iter()
                .filter(|set| {
                    !compatible.iter().any(|other| {
                        other.len() > set.len() && set.iter().all(|c| other.contains(c))
                    })
                })
                .cloned(),
        );
    } else {
        let with_first: Vec<usize> = (0..clocks.len())
            .filter(|&c| (0..clocks.len()).all(|d| d == c || coincide(c, d)))
            .collect();
        if with_first.len() >= 2 {
            sets.push(with_first);
        }
    }
    sets.iter().map(|set| on(set)).collect()
}

/// Why no plan is selected under latency targets.
pub(crate) enum LatencySelectionError {
    /// No plan without the latency rows either, or a solver failure.
    Milp(SelectionMilpError),
    /// No plan's rounds fit their intervals.
    RoundsDoNotFit,
    /// Every plan's ingest, precompute and decoding keep all cores busy, so
    /// no group of queries ever finishes.
    NoFreeCore,
}

/// A plan selected under latency targets, and how many executions were
/// left out before its solve for being over every reader's limit.
pub(crate) struct SolvedWithinTargets {
    pub(crate) solved: SolvedSelection,
    pub(crate) values: LatencyValues,
    pub(crate) pruned: usize,
}

/// A selection's latencies and background cores as the rows count them,
/// checked against the report's.
#[derive(Debug, Default)]
pub(crate) struct LatencyValues {
    /// Each answered query's latency, ms, by query.
    pub(crate) query_ms: BTreeMap<usize, f64>,
    /// Each group's latency, ms, by group; infinite when no core is free.
    pub(crate) group_ms: Vec<f64>,
    /// The cores ingest and precompute keep busy.
    pub(crate) background_cores: f64,
}

/// What a selection's targets come to, read off the selection itself.
struct PlanLatency {
    /// $E_q$ per reader, ms.
    query_ms: BTreeMap<usize, f64>,
    /// Per group and scenario, its longest chain $CP$, ms, and its work $W$,
    /// core-ms.
    group_parts: Vec<Vec<(f64, f64)>>,
    /// $P$, when the deployment states it.
    cores: Option<f64>,
    /// $B$, cores.
    background: f64,
    /// Per round, the most work of a scenario, core-ms.
    round_work: Vec<f64>,
}

impl PlanLatency {
    /// `target`'s value, as the plan report gives it.
    fn value(&self, target: LatencyTarget) -> f64 {
        self.value_at(target, self.background)
    }

    /// `target`'s value were `background` cores busy.
    fn value_at(&self, target: LatencyTarget, background: f64) -> f64 {
        match target {
            LatencyTarget::Query(query) => self.query_ms[&query],
            LatencyTarget::Group(group) => self.group_value(group, background),
        }
    }

    /// The summed relative excess over the limits of `class` were
    /// `background` cores busy.
    fn excess_at(&self, limits: &[TargetLimit], class: Excess, background: f64) -> f64 {
        limits
            .iter()
            .filter(|limit| limit.excess == Some(class))
            .map(|limit| {
                let limit_ms = limit.limit_ms.max(LEAST_LIMIT_MS);
                (self.value_at(limit.target, background) / limit_ms - 1.0).max(0.0)
            })
            .sum()
    }

    /// Whether the background is clearly above more of the `known`
    /// breakpoints after the first than the `counted` ones.
    fn reaches_more_than(&self, counted: usize, known: &[f64]) -> bool {
        let clearly = self.cores.unwrap_or(0.0) * 0.5 * LEAST_BREAKPOINT_STEP;
        let reached = known[1..]
            .iter()
            .filter(|&&b| b + clearly < self.background);
        reached.count() > counted
    }

    /// The last of `breakpoints` (ascending) the background reaches.
    fn last_reached(&self, breakpoints: &[f64]) -> f64 {
        breakpoints
            .iter()
            .copied()
            .filter(|&b| b <= self.background)
            .fold(breakpoints[0], f64::max)
    }

    /// `group`'s value were `background` cores busy: $CP + W / (P - B)$ of
    /// its slowest scenario, $CP$ without $P$.
    fn group_value(&self, group: usize, background: f64) -> f64 {
        self.group_parts[group]
            .iter()
            .map(|&(path, work)| match self.cores {
                None => path,
                // No core is left for queries: they never finish.
                Some(p) if p <= background => f64::INFINITY,
                Some(p) => path + work / (p - background),
            })
            .fold(0.0, f64::max)
    }

    fn into_values(self) -> LatencyValues {
        LatencyValues {
            group_ms: (0..self.group_parts.len())
                .map(|group| self.group_value(group, self.background))
                .collect(),
            background_cores: self.background,
            query_ms: self.query_ms,
        }
    }

    /// Whether `rounds[round]` fits its interval.
    fn fits(&self, rounds: &[Round], round: usize) -> bool {
        let interval_ms = rounds[round].interval_ms as f64;
        let free_cores = self.cores.map_or(1.0, |cores| cores - self.background);
        self.round_work[round] <= interval_ms * free_cores * (1.0 + TOLERANCE)
    }
}

/// The breakpoints after which the group rows no longer count `plan` too
/// low; empty when they count it well enough. `known` are the breakpoints of
/// the solve that returned it.
///
/// The rows count a plan's groups at the last breakpoint its background
/// reaches, the report at the background itself, and every measure below
/// grows with it. So a measure the rows have too low gets a breakpoint at the
/// least background where it reaches a threshold between the two
/// ([`least_background`]): the rows then count this plan, and every other one
/// with the same paths and work above that background, at the threshold.
///
/// - A limit that must hold: the threshold is just over it. Example: 2,500 ms
///   of path and 9,000 core-ms over 56 cores within 2,670 ms: 3.1 cores.
/// - A bounded sum of excesses: over the bound.
/// - A least value or sum: half of [`HALF_LEAST_TOLERANCE`] below the plan's;
///   a least value also just over the stated limit, so that a target counts
///   as one no plan meets only when none does.
fn missing_breakpoints(
    plan: &PlanLatency,
    limits: &[TargetLimit],
    most_excess: (Option<f64>, Option<f64>),
    goal: Goal,
    known: &[f64],
) -> Vec<f64> {
    let Some(cores) = plan.cores else {
        return Vec::new();
    };
    if plan.background >= cores {
        return Vec::new();
    }
    let reached = plan.last_reached(known);
    let highest = plan.background - LEAST_BREAKPOINT_STEP * cores;
    if reached >= highest {
        return Vec::new();
    }
    let mut breakpoints = Vec::new();
    let mut at_least = |measure: &dyn Fn(f64) -> f64, threshold: f64| {
        breakpoints.extend(least_background((reached, highest), measure, threshold));
    };
    let broken = 1.0 + TOLERANCE;
    for limit in limits.iter().filter(|limit| limit.excess.is_none()) {
        let limit_ms = limit.limit_ms.max(LEAST_LIMIT_MS);
        if plan.value(limit.target) > limit_ms * broken {
            let value = |background| plan.value_at(limit.target, background);
            at_least(&value, limit_ms * (1.0 + 0.5 * TOLERANCE));
        }
    }
    for (class, most) in [
        (Excess::Meetable, most_excess.0),
        (Excess::Unmeetable, most_excess.1),
    ] {
        let sum = |background| plan.excess_at(limits, class, background);
        let of_plan = sum(plan.background);
        if let Some(most) = most.filter(|most| of_plan > most + TOLERANCE * (1.0 + most)) {
            at_least(&sum, most + 0.5 * (of_plan - most));
        }
    }
    match goal {
        Goal::Cost | Goal::Completion => {}
        Goal::LeastExcess(class) => {
            let sum = |background| plan.excess_at(limits, class, background);
            let of_plan = sum(plan.background);
            let tolerance = HALF_LEAST_TOLERANCE * (1.0 + of_plan);
            if of_plan - sum(reached) > tolerance {
                at_least(&sum, of_plan - 0.5 * tolerance);
            }
        }
        Goal::LeastValue {
            target, stated_ms, ..
        } => {
            let value = |background| plan.value_at(target, background);
            let (counted, of_plan) = (value(reached), value(plan.background));
            let stated_ms = stated_ms.max(LEAST_LIMIT_MS);
            if of_plan > stated_ms * broken {
                if counted <= stated_ms * broken {
                    at_least(
                        &value,
                        (stated_ms * (broken + 0.5 * TOLERANCE)).min(of_plan),
                    );
                } else if of_plan > counted * (1.0 + HALF_LEAST_TOLERANCE) {
                    at_least(&value, of_plan * (1.0 - 0.5 * HALF_LEAST_TOLERANCE));
                }
            }
        }
    }
    breakpoints
}

/// The least background in `(low, high]` at which `measure`, which grows with
/// it, is at least `threshold`, or `high` when it is nowhere; `None` when it
/// is at `low` already: the rows have it.
fn least_background(
    (mut low, mut high): (f64, f64),
    measure: &dyn Fn(f64) -> f64,
    threshold: f64,
) -> Option<f64> {
    if measure(low) >= threshold {
        return None;
    }
    if measure(high) < threshold {
        return Some(high);
    }
    for _ in 0..100 {
        let middle = 0.5 * (low + high);
        match measure(middle) >= threshold {
            true => high = middle,
            false => low = middle,
        }
    }
    Some(high)
}

/// What one query reads at query time: per execution (`false`) or edge
/// (`true`) position, its time and its CPU time in a request, ms.
type WorkRead = BTreeMap<(bool, usize), (f64, f64)>;

/// [`PlanLatency`] of `solved`.
fn plan_latency(
    selection: &SelectionInputs<'_>,
    bounds: &LatencyBoundInputs<'_>,
    readers: &[Reader],
    rounds: &[Round],
    solved: &SolvedSelection,
) -> PlanLatency {
    let selectable = selection.selectable;
    let mut edges_into: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &position in &solved.edge_positions {
        let consumer = selectable.edges()[position].consumer;
        edges_into.entry(consumer).or_default().push(position);
    }
    let (time, cpu) = (bounds.query_ms, bounds.query_cpu_ms);
    // Per reader, the query-time executions and edges it reads, each with
    // its time and CPU time in the request, ms.
    let read: BTreeMap<usize, WorkRead> = readers
        .iter()
        .map(|reader| {
            // How often an execution runs: in rounds one after another, and
            // in all.
            let runs = |index: usize| match once_per_request(selection, index) {
                true => (1.0, 1.0),
                false => (reader.step_rounds, reader.steps),
            };
            let mut work = WorkRead::new();
            let mut stack: Vec<usize> = solved
                .answering_positions
                .iter()
                .filter(|(query, _)| *query == reader.query)
                .map(|&(_, index)| index)
                .collect();
            while let Some(index) = stack.pop() {
                if at_ingestion(selection, index) || work.contains_key(&(false, index)) {
                    continue;
                }
                let (rounds, steps) = runs(index);
                work.insert(
                    (false, index),
                    (work_ms(time, index) * rounds, work_ms(cpu, index) * steps),
                );
                for &position in edges_into.get(&index).into_iter().flatten() {
                    work.insert(
                        (true, position),
                        (
                            edge_work_ms(time, position) * rounds,
                            edge_work_ms(cpu, position) * steps,
                        ),
                    );
                    stack.push(selectable.edges()[position].producer);
                }
            }
            (reader.query.0, work)
        })
        .collect();
    let execution = &bounds.cost_inputs.data_plane_execution;
    let query_ms: BTreeMap<usize, f64> = readers
        .iter()
        .map(|reader| {
            let work: f64 = read[&reader.query.0].values().map(|(time, _)| time).sum();
            let latency = (reader.request_ms + work).max(execution.request_latency_floor_ms);
            (reader.query.0, latency)
        })
        .collect();
    let request_cpu_ms: BTreeMap<usize, f64> = readers
        .iter()
        .map(|reader| (reader.query.0, reader.request_cpu_ms))
        .collect();
    let cores = execution.cpu_cores.map(f64::from);
    // The CPU of `scenario`'s queries, what several of them read once.
    let work = |scenario: &[usize]| -> f64 {
        let mut once: BTreeMap<(bool, usize), f64> = BTreeMap::new();
        for (&key, &(_, cpu)) in scenario.iter().flat_map(|query| &read[query]) {
            let most = once.entry(key).or_insert(cpu);
            // The most steps of any query that reads it.
            if cpu.abs() > most.abs() {
                *most = cpu;
            }
        }
        let requests: f64 = scenario.iter().map(|query| request_cpu_ms[query]).sum();
        once.values().sum::<f64>() + requests
    };
    let group_parts = bounds
        .group_latency_bounds
        .iter()
        .map(|group| {
            round_scenarios(&answered(selection, group), selection.entries)
                .iter()
                .map(|scenario| {
                    let critical_path = dependency_chains(scenario, bounds.query_dependencies)
                        .iter()
                        .map(|chain| chain.iter().map(|query| query_ms[query]).sum::<f64>())
                        .fold(0.0, f64::max);
                    (critical_path, work(scenario))
                })
                .collect()
        })
        .collect();
    let edges: HashSet<usize> = solved.edge_positions.iter().copied().collect();
    let outputs: HashSet<(QueryId, usize)> = solved.answering_positions.iter().copied().collect();
    let mut stores: BTreeMap<usize, f64> = BTreeMap::new();
    for read in &bounds.cpu.reads_of_stores_without_bound {
        if read.reader.is_selected(read.execution, &edges, &outputs) {
            let most = stores.entry(read.execution).or_default();
            *most = most.max(read.used);
        }
    }
    let background: f64 = solved
        .execution_positions
        .iter()
        .filter(|&&index| at_ingestion(selection, index) && !stores.contains_key(&index))
        .filter_map(|&index| bounds.cpu.per_execution[index].as_ref().ok())
        .sum::<f64>()
        + solved
            .retention_ms
            .iter()
            .filter(|(&v, _)| kept_at_ingestion(selection, v))
            .map(|(&v, &ms)| bounds.cpu.retention_cost_per_second(v, ms))
            .sum::<f64>()
        + solved
            .edge_positions
            .iter()
            .filter(|&&position| at_ingestion(selection, selectable.edges()[position].consumer))
            .map(|&position| edge_work_ms(bounds.cpu, position))
            .sum::<f64>()
        + stores
            .iter()
            .filter(|(&index, _)| at_ingestion(selection, index))
            .map(|(_, &cores)| cores)
            .sum::<f64>()
        + ingest_decode_cpu_core_seconds_per_second(bounds.data, bounds.cost_inputs);
    PlanLatency {
        query_ms,
        group_parts,
        cores,
        background,
        round_work: rounds
            .iter()
            .map(|round| {
                round_scenarios(&round.queries, selection.entries)
                    .iter()
                    .map(|scenario| work(scenario))
                    .fold(0.0, f64::max)
            })
            .collect(),
    }
}

/// Select under the workload's latency targets (each answered query's
/// `max_latency_ms`, each group bound), among the plans whose rounds fit:
///
/// 1. when some plan meets every target, the cheapest such plan;
/// 2. else each target no plan meets alone is relaxed to its least
///    achievable latency, and the cheapest plan within the limits is
///    selected;
/// 3. when no plan is within them together: the plan of the least summed
///    relative excess over the targets that can be met, then the least over
///    the relaxed ones, then the least cost. The targets that can be met
///    come first, so one that cannot never costs another.
///
/// The least latencies and the sums are over sets of targets, so the order
/// of the queries does not matter.
pub(crate) fn solve_within_latency_targets(
    selection: &SelectionInputs<'_>,
    bounds: &LatencyBoundInputs<'_>,
    report_lp_bound: bool,
) -> Result<SolvedWithinTargets, LatencySelectionError> {
    let readers = readers(selection, bounds.cost_inputs);
    let least_ms = least_query_ms(selection, bounds.query_ms);
    let queries = selection
        .entries
        .iter()
        .enumerate()
        .filter(|(query, _)| readers.iter().any(|reader| reader.query.0 == *query))
        .filter_map(|(query, entry)| {
            let target = LatencyTarget::Query(query);
            Some((target, entry.requirements.max_latency_ms?))
        });
    let groups = bounds
        .group_latency_bounds
        .iter()
        .enumerate()
        .filter(|(_, group)| {
            let answered = answered(selection, group);
            !answered.is_empty()
                && answered
                    .iter()
                    .all(|query| readers.iter().any(|reader| reader.query.0 == *query))
        })
        .map(|(group, bound)| (LatencyTarget::Group(group), bound.max_latency_ms));
    let targets: Vec<(LatencyTarget, f64)> = queries.chain(groups).collect();
    let none_excluded = vec![false; selection.selectable.executions().len()];
    let unbounded = (None, None);
    let rounds: Vec<Round> = match bounds.cost_inputs.data_plane_execution.cpu_cores {
        Some(_) => coinciding_clocks(&readers),
        None => Vec::new(),
    };
    let (solve_ms, solve_count) = (Cell::new(0), Cell::new(0));
    let decode = ingest_decode_cpu_core_seconds_per_second(bounds.data, bounds.cost_inputs);
    if let Some(cores) = bounds.cost_inputs.data_plane_execution.cpu_cores {
        if decode >= f64::from(cores) * (1.0 - TOLERANCE) {
            if !rounds.is_empty() {
                return Err(LatencySelectionError::RoundsDoNotFit);
            }
            let any_group = targets
                .iter()
                .any(|(target, _)| matches!(target, LatencyTarget::Group(_)));
            if any_group {
                return Err(LatencySelectionError::NoFreeCore);
            }
        }
    }
    // [`LatencyModel::background_breakpoints`], every solve's so far.
    let breakpoints = RefCell::new(vec![decode]);
    let add_breakpoints = |missing: &[f64]| {
        let mut breakpoints = breakpoints.borrow_mut();
        breakpoints.extend(missing);
        breakpoints.sort_by(f64::total_cmp);
        breakpoints.dedup_by(|b, a| *b - *a <= 1e-12 * a.abs());
    };
    // One solve under the rows of `held` and `held_rounds`;
    // `feasible` is a plan known to meet them.
    let solve_once = |held: &[TargetLimit],
                      held_rounds: &BTreeSet<usize>,
                      most_excess: (Option<f64>, Option<f64>),
                      goal: Goal,
                      excluded: &[bool],
                      mut feasible: Option<&SolvedSelection>| {
        let held_rounds: Vec<Round> = held_rounds.iter().map(|&r| rounds[r].clone()).collect();
        let minimizes_cost = matches!(goal, Goal::Cost);
        // Without a row it is the selection without latency bounds.
        let no_rows = held.is_empty() && held_rounds.is_empty() && minimizes_cost;
        // What a solve for a least value or sum minimizes, as the report
        // gives it, and its best plan so far.
        let score = |plan: &PlanLatency| match goal {
            Goal::Cost | Goal::Completion => None,
            Goal::LeastExcess(class) => Some(plan.excess_at(held, class, plan.background)),
            Goal::LeastValue { target, .. } => Some(plan.value(target)),
        };
        let mut best: Option<(f64, SolvedSelection, PlanLatency)> = None;
        let mut at_least_tolerance = false;
        loop {
            let known = breakpoints.borrow().clone();
            let solved = solve_selection_for(
                selection,
                report_lp_bound && minimizes_cost,
                (!no_rows).then_some(LatencyModel {
                    bounds,
                    readers: &readers,
                    excluded,
                    feasible,
                    background_breakpoints: &known,
                    least_ms: &least_ms,
                    limits: held,
                    rounds: &held_rounds,
                    most_excess,
                    goal,
                    at_least_tolerance,
                }),
            )?;
            solve_ms.set(solve_ms.get() + solved.solve_ms);
            solve_count.set(solve_count.get() + solved.solve_count);
            let plan = plan_latency(selection, bounds, &readers, &rounds, &solved);
            // The solver may take a plan just above a breakpoint for one
            // below it, and then counts its groups too low.
            if solved
                .breakpoints_reached
                .is_some_and(|counted| plan.reaches_more_than(counted, &known))
            {
                if at_least_tolerance {
                    return Err(SelectionMilpError::Solver(format!(
                        "a background of {} cores is not told from the breakpoints {known:?}",
                        plan.background
                    )));
                }
                at_least_tolerance = true;
                continue;
            }
            let missing = missing_breakpoints(&plan, held, most_excess, goal, &known);
            // A plan that breaks a limit in the report's values is none.
            let holds =
                missing_breakpoints(&plan, held, most_excess, Goal::Cost, &known).is_empty();
            let Some(score) = score(&plan) else {
                if missing.is_empty() {
                    return Ok::<_, SelectionMilpError>((solved, plan));
                }
                add_breakpoints(&missing);
                // The known plan may break the new breakpoints' rows.
                feasible = None;
                continue;
            };
            if holds && best.as_ref().is_none_or(|(least, _, _)| score < *least) {
                best = Some((score, solved, plan));
            }
            if missing.is_empty() {
                let (_, solved, plan) = best.expect("the last plan holds");
                return Ok((solved, plan));
            }
            add_breakpoints(&missing);
            feasible = None;
        }
    };
    // As `solve_once`, the cheapest plan in two solves: a completion's cost
    // leaves out the executions dearer than it, which also keeps them from
    // scaling the other costs under the solver's tolerances.
    let solve_under = |held: &[TargetLimit],
                       held_rounds: &BTreeSet<usize>,
                       most_excess: (Option<f64>, Option<f64>),
                       goal: Goal,
                       excluded: &[bool],
                       feasible: Option<&SolvedSelection>| {
        let solve = |goal, feasible: Option<&SolvedSelection>| {
            solve_once(held, held_rounds, most_excess, goal, excluded, feasible)
        };
        let has_rows = !held.is_empty() || !held_rounds.is_empty();
        match goal {
            Goal::Cost if has_rows => {
                let (completed, _) = solve(Goal::Completion, feasible)?;
                solve(Goal::Cost, Some(&completed))
            }
            _ => solve(goal, feasible),
        }
    };
    let broken_rounds = |plan: &PlanLatency| -> Vec<usize> {
        (0..rounds.len())
            .filter(|&round| !plan.fits(&rounds, round))
            .collect()
    };
    // The targets and rounds whose rows a solve needed so far.
    let mut needed_targets: Vec<LatencyTarget> = Vec::new();
    let mut needed_rounds: BTreeSet<usize> = BTreeSet::new();
    // One optimum, its rows added as plans break them: a plan optimal under
    // some of the rows that meets the others is optimal under all, and no
    // plan under some is no plan under all. Few rows bind in practice.
    let mut solve = |limits: &[TargetLimit],
                     most_excess: (Option<f64>, Option<f64>),
                     goal: Goal,
                     excluded: &[bool]| {
        loop {
            let held: Vec<TargetLimit> = limits
                .iter()
                .copied()
                .filter(|limit| needed_targets.contains(&limit.target))
                .collect();
            let (solved, plan) =
                solve_under(&held, &needed_rounds, most_excess, goal, excluded, None)?;
            let before = (needed_targets.len(), needed_rounds.len());
            for limit in limits {
                let most = limit.limit_ms.max(LEAST_LIMIT_MS) * (1.0 + TOLERANCE);
                if plan.value(limit.target) > most && !needed_targets.contains(&limit.target) {
                    needed_targets.push(limit.target);
                }
            }
            needed_rounds.extend(broken_rounds(&plan));
            if before == (needed_targets.len(), needed_rounds.len()) {
                return Ok::<_, SelectionMilpError>(solved);
            }
        }
    };
    // The plan of `target`'s least value, at most `most_ms`, or one within
    // `stated_ms`. The goal leaves the other queries' plans open, so a plan
    // breaking a round is first completed at the least cost with the value
    // kept; only when that breaks one too do the rounds' rows join, for the
    // targets after it as well.
    let rounds_of_least = RefCell::new(BTreeSet::new());
    let least_value = |target: LatencyTarget, most_ms: f64, stated_ms: f64| {
        let goal = Goal::LeastValue {
            target,
            most_ms,
            stated_ms,
        };
        loop {
            let held_rounds: BTreeSet<usize> = rounds_of_least.borrow().clone();
            let (_, plan) = solve_under(&[], &held_rounds, unbounded, goal, &none_excluded, None)?;
            let broken = broken_rounds(&plan);
            if broken.is_empty() || broken.iter().all(|round| held_rounds.contains(round)) {
                return Ok::<_, SelectionMilpError>(plan);
            }
            let value = plan.value(target);
            if value.is_finite() {
                let kept = TargetLimit {
                    target,
                    limit_ms: value * (1.0 + TOLERANCE),
                    excess: None,
                };
                let completed = solve_under(
                    &[kept],
                    &held_rounds,
                    unbounded,
                    Goal::Completion,
                    &none_excluded,
                    None,
                );
                if let Ok((_, completed)) = completed {
                    if broken_rounds(&completed).is_empty() {
                        return Ok(completed);
                    }
                }
            }
            rounds_of_least.borrow_mut().extend(broken);
        }
    };
    // The cheapest plan within `limits`, all hard; `None` without one.
    let cheapest = |limits: &[TargetLimit], solve: &mut dyn FnMut(&[bool]) -> _| {
        let excluded = over_every_readers_bound(selection, bounds, &readers, &least_ms, limits);
        // A query none of whose plans is within its limit: no solve needed.
        if readers.iter().any(|reader| {
            !reader.answering.is_empty() && reader.answering.iter().all(|&index| excluded[index])
        }) {
            return Ok(None);
        }
        match solve(&excluded) {
            Ok(solved) => {
                let mut solved: SolvedSelection = solved;
                solved.solve_ms = solve_ms.get();
                solved.solve_count = solve_count.get();
                let pruned = excluded.iter().filter(|&&excluded| excluded).count();
                let plan = plan_latency(selection, bounds, &readers, &rounds, &solved);
                Ok(Some(SolvedWithinTargets {
                    solved,
                    values: plan.into_values(),
                    pruned,
                }))
            }
            Err(SelectionMilpError::Infeasible) => Ok(None),
            Err(error) => Err(LatencySelectionError::Milp(error)),
        }
    };
    let limits_at = |limit_of: &dyn Fn(usize) -> (f64, Option<Excess>)| -> Vec<TargetLimit> {
        targets
            .iter()
            .enumerate()
            .map(|(i, &(target, _))| {
                let (limit_ms, excess) = limit_of(i);
                TargetLimit {
                    target,
                    limit_ms,
                    excess,
                }
            })
            .collect()
    };
    let hard = limits_at(&|i| (targets[i].1, None));
    let met_all = cheapest(&hard, &mut |excluded| {
        solve(&hard, unbounded, Goal::Cost, excluded)
    })?;
    if let Some(met_all) = met_all {
        return Ok(met_all);
    }
    // The cheapest plan whose rounds fit, whatever its latency: no plan
    // means the rounds do not fit (or there is no plan at all).
    let unconstrained = match solve(&[], unbounded, Goal::Cost, &none_excluded) {
        Ok(unconstrained) => unconstrained,
        Err(SelectionMilpError::Infeasible) => {
            return Err(match solve_selection(selection) {
                Ok(_) => LatencySelectionError::RoundsDoNotFit,
                Err(error) => LatencySelectionError::Milp(error),
            })
        }
        Err(error) => return Err(LatencySelectionError::Milp(error)),
    };
    let milp = LatencySelectionError::Milp;
    // A target some plan found so far meets can be met; any other is
    // solved for its least.
    let mut found = vec![plan_latency(
        selection,
        bounds,
        &readers,
        &rounds,
        &unconstrained,
    )];
    // Per target, its least achievable latency when it cannot be met.
    let mut least_achievable: Vec<Option<f64>> = Vec::new();
    for &(target, stated) in &targets {
        let mut least = found
            .iter()
            .map(|plan| plan.value(target))
            .fold(f64::INFINITY, f64::min);
        if least > stated.max(LEAST_LIMIT_MS) * (1.0 + TOLERANCE) {
            let plan = least_value(target, least, stated).map_err(|error| match error {
                // Some plan's rounds fit, so only the free cores are missing.
                SelectionMilpError::Infeasible => LatencySelectionError::NoFreeCore,
                error => milp(error),
            })?;
            least = least.min(plan.value(target));
            found.push(plan);
        }
        let met = least <= stated.max(LEAST_LIMIT_MS) * (1.0 + TOLERANCE);
        least_achievable.push((!met).then_some(least * (1.0 + HALF_LEAST_TOLERANCE)));
    }
    let any_unmeetable = least_achievable.iter().any(Option::is_some);
    let limit_of = |i: usize| least_achievable[i].unwrap_or(targets[i].1);
    if any_unmeetable {
        let relaxed = limits_at(&|i| (limit_of(i), None));
        let within = cheapest(&relaxed, &mut |excluded| {
            solve(&relaxed, unbounded, Goal::Cost, excluded)
        })?;
        if let Some(within) = within {
            return Ok(within);
        }
    }
    // No plan is within the limits together. The targets that can be met
    // stay hard while some plan meets them together; only where none does do
    // they conflict and get a summed excess too.
    let limits = |meetable: Option<Excess>| {
        limits_at(&|i| {
            let excess = match least_achievable[i] {
                Some(_) => Some(Excess::Unmeetable),
                None => meetable,
            };
            (limit_of(i), excess)
        })
    };
    let met_together = limits(None);
    let in_conflict = limits(Some(Excess::Meetable));
    let few: Vec<TargetLimit> = in_conflict
        .iter()
        .copied()
        .filter(|limit| needed_targets.contains(&limit.target))
        .collect();
    // The most a sum may be given the plan of its least.
    let most = |plan: &PlanLatency, held: &[TargetLimit], of: Excess| {
        let least = plan.excess_at(held, of, plan.background);
        Some(least + HALF_LEAST_TOLERANCE * (1.0 + least))
    };
    let mut conflict = !any_unmeetable;
    let mut few_first = few.len() < in_conflict.len();
    loop {
        let under =
            |held: &[TargetLimit], most_excess, goal, feasible: Option<&SolvedSelection>| {
                solve_under(
                    held,
                    &needed_rounds,
                    most_excess,
                    goal,
                    &none_excluded,
                    feasible,
                )
            };
        // The optima in order, with every target's row: a group's least
        // excess asks for the fewest background cores, so each other query
        // moves towards its own target and its row is needed. The rounds'
        // rows join when the plan breaks one.
        let least_excess = |held: &[TargetLimit], meetable_too: bool| {
            let (mut met, mut sums) = (None, (None, None));
            if meetable_too {
                let goal = Goal::LeastExcess(Excess::Meetable);
                let (plan_met, closest) = under(held, unbounded, goal, None)?;
                sums.0 = most(&closest, held, Excess::Meetable);
                met = Some(plan_met);
            }
            if any_unmeetable {
                let goal = Goal::LeastExcess(Excess::Unmeetable);
                let (plan_met, closest) = under(held, sums, goal, met.as_ref())?;
                sums.1 = most(&closest, held, Excess::Unmeetable);
                met = Some(plan_met);
            }
            Ok::<_, SelectionMilpError>((met, sums))
        };
        let cheapest = match (conflict, few_first) {
            (false, _) => least_excess(&met_together, false)
                .and_then(|(met, sums)| under(&met_together, sums, Goal::Cost, met.as_ref())),
            // The least excess over the targets some plan broke so far
            // bounds the least over all of them from below: when a plan
            // reaches it and meets every other target, the excess solves
            // over all of them, the slowest, are not needed.
            (true, true) => least_excess(&few, true)
                .and_then(|(_, sums)| under(&in_conflict, sums, Goal::Cost, None)),
            (true, false) => least_excess(&in_conflict, true)
                .and_then(|(met, sums)| under(&in_conflict, sums, Goal::Cost, met.as_ref())),
        };
        let (mut solved, plan) = match cheapest {
            Ok(cheapest) => cheapest,
            Err(SelectionMilpError::Infeasible) if !conflict => {
                conflict = true;
                continue;
            }
            Err(SelectionMilpError::Infeasible) if few_first => {
                few_first = false;
                continue;
            }
            Err(error) => return Err(milp(error)),
        };
        let rounds_before = needed_rounds.len();
        needed_rounds.extend(broken_rounds(&plan));
        if needed_rounds.len() == rounds_before {
            solved.solve_ms = solve_ms.get();
            solved.solve_count = solve_count.get();
            return Ok(SolvedWithinTargets {
                solved,
                values: plan.into_values(),
                pruned: 0,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Query `query` on clock `clock`.
    fn reader(query: usize, clock: Option<(u64, u64)>) -> Reader {
        Reader {
            query: QueryId(query),
            answering: Vec::new(),
            reach: BTreeSet::new(),
            edges: Vec::new(),
            request_ms: 0.0,
            request_cpu_ms: 0.0,
            steps: 1.0,
            step_rounds: 1.0,
            clock,
        }
    }

    /// Clocks of 10 s and 20 s at phase 0 tick together every 20 s; a 10 s
    /// clock at phase 5 s never ticks with them. Each clock is a round, and
    /// the two that coincide are one more, at the shorter interval.
    #[test]
    fn coinciding_clocks_add_up_at_the_shorter_interval() {
        let readers = vec![
            reader(0, Some((10_000, 0))),
            reader(1, Some((20_000, 0))),
            reader(2, Some((10_000, 5_000))),
            reader(3, None),
        ];
        let mut rounds: Vec<(u64, Vec<usize>)> = coinciding_clocks(&readers)
            .into_iter()
            .map(|round| (round.interval_ms, round.queries))
            .collect();
        rounds.sort();
        assert_eq!(
            rounds,
            vec![
                (10_000, vec![0]),
                (10_000, vec![0, 1]),
                (10_000, vec![2]),
                (20_000, vec![1]),
            ]
        );
    }

    /// A group of 2,500 ms of path and 9,000 core-ms over 56 cores, 4.4 of
    /// them busy, takes 2,674.4 ms: over a limit of 2,670 ms. The breakpoint
    /// is where the same path and work break the limit, 3.06 cores, not just
    /// below 4.4: a plan of 4.3 busy cores breaks it too, and no further
    /// breakpoint is needed for it. For a least value it is where the rows
    /// count a quarter of the tolerance less, and over a stated limit the
    /// plan misses.
    #[test]
    fn a_breakpoint_lies_where_the_plan_breaks_its_limit() {
        let plan = |background: f64| PlanLatency {
            query_ms: BTreeMap::new(),
            group_parts: vec![vec![(2_500.0, 9_000.0)]],
            cores: Some(56.0),
            background,
            round_work: Vec::new(),
        };
        let target = LatencyTarget::Group(0);
        let limited = [TargetLimit {
            target,
            limit_ms: 2_670.0,
            excess: None,
        }];
        let none = (None, None);
        let missing = |background: f64, goal: Goal, limits: &[TargetLimit]| {
            missing_breakpoints(&plan(background), limits, none, goal, &[0.2])
        };
        let b = missing(4.4, Goal::Cost, &limited)[0];
        assert!((b - (56.0 - 9_000.0 / 170.0)).abs() < 1e-3, "{b}");
        // The rows at `b` count either plan over the limit.
        assert!(plan(4.3).group_value(0, b) > 2_670.0);
        assert!(missing(3.0, Goal::Cost, &limited).is_empty());
        let least = |stated_ms: f64| Goal::LeastValue {
            target,
            most_ms: f64::INFINITY,
            stated_ms,
        };
        let value = plan(4.4).group_value(0, 4.4);
        let b = missing(4.4, least(1_000.0), &[])[0];
        let counted = plan(4.4).group_value(0, b);
        assert!((1.0 - counted / value - 2.5e-4).abs() < 1e-6, "{b}");
        // Counted at 4.39 cores the rows are within the tolerance of the
        // least, but not over a stated limit the plan misses.
        let counted_at = [4.39];
        let stated_ms = value * (1.0 - 3.0 * TOLERANCE);
        assert!(plan(4.4).group_value(0, counted_at[0]) < stated_ms);
        let b = missing_breakpoints(&plan(4.4), &[], none, least(stated_ms), &counted_at);
        assert!(plan(4.4).group_value(0, b[0]) > stated_ms, "{b:?}");
    }
}
