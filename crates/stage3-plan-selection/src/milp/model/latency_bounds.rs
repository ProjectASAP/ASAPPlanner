//! Cost model 1's latency bounds: rows of the selection MILP that keep the
//! plan within each query's `max_latency_ms`, each group latency bound and
//! each round's interval. A round's queries are all issued at its clock's
//! tick, so the bounds are those of a deterministic schedule (no queueing):
//!
//! - per query: its query-time latency $E_q \le$ `max_latency_ms` ($E_q$
//!   the query-time work it reads, each execution once, plus its fixed
//!   cost per request; the freshness wait is not bounded);
//! - per group $G$ with bound $L$ (Graham's list-scheduling bound):
//!   $W_G + L \cdot B(x) + P \cdot CP_G \le P \cdot L$, the linear form of
//!   $CP_G + W_G / (P - B) \le L$ (sufficient, exact when $B = 0$):
//!   $W_G$ the query-time work of $G$'s queries in core-ms, an execution
//!   several of them read once; $CP_G$ the $E_q$ summed along a chain of
//!   [`QueryDependency`]; $P$ the deployment's cores
//!   (`DataPlaneExecution::cpu_cores`); $B(x)$ the plan's ingest and
//!   precompute cores. Without $P$: $CP_G \le L$;
//! - per round, for each clock and each set of clocks whose ticks
//!   coincide: $W + T \cdot B(x) \le T \cdot P$, $W$ their queries' work,
//!   $T$ the shortest of their intervals (only with $P$).
//!
//! The rows are worst-case: a dependent requested in a fraction of the
//! rounds counts in full, and of an exclusive choice's alternatives (at
//! most one requested per round) the work and critical path are each
//! scenario's (one alternative per choice), every scenario bounded.
//! Before the MILP, a query-time execution whose least query-time latency
//! is over the bound of every query that may read it is left out
//! ([`over_every_readers_bound`]).

use std::collections::{BTreeMap, BTreeSet};

use good_lp::{constraint, variable, Constraint, Expression, ProblemVariables, Variable};

use asap_cost::{ingest_decode_cpu_core_seconds_per_second, request_fixed_cost, CostInputs};
use asap_types::workload::{
    greatest_common_divisor, DataWorkload, GroupLatencyBound, QueryDependency, QueryRecurrence,
    RepeatedDemand,
};

use super::{at_ingestion, once_per_request, SelectionInputs, SelectionVariables};
use crate::cost::ExecutionCosts;
use crate::selectable::QueryId;

/// The most scenarios (one alternative per exclusive choice) a group or a
/// round is bounded over; with more, every alternative counts together
/// (an over-estimate of the work, still a valid bound).
const MOST_SCENARIOS: usize = 256;

/// The most distinct clocks whose coinciding sets are enumerated; with
/// more, only the set of the clocks that coincide with every other one is
/// bounded beside each clock alone.
const MOST_ENUMERATED_CLOCKS: usize = 12;

/// What the latency rows read beside the selection's inputs.
pub(crate) struct LatencyBoundInputs<'a> {
    /// Query-time work of one run of each execution and edge, in ms
    /// (`Quantity::QueryMsPerRun`).
    pub(crate) query_ms: &'a ExecutionCosts,
    /// CPU core-seconds per second of each execution and edge
    /// (`Quantity::CpuCoreSecondsPerSecond`): the background of the
    /// ingestion-time ones.
    pub(crate) cpu: &'a ExecutionCosts,
    pub(crate) group_latency_bounds: &'a [GroupLatencyBound],
    pub(crate) query_dependencies: &'a [QueryDependency],
    pub(crate) cost_inputs: &'a CostInputs,
    pub(crate) data: &'a DataWorkload,
}

/// Which latency rows a solve holds: all, or all but the rounds' (to tell
/// which bound leaves no plan).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LatencyRows {
    All,
    QueriesAndGroups,
}

/// What one solve with latency rows reads: the inputs, each answered
/// query's reach, the executions left out before the MILP, and which rows.
#[derive(Clone, Copy)]
pub(crate) struct LatencyModel<'a> {
    pub(crate) bounds: &'a LatencyBoundInputs<'a>,
    pub(crate) readers: &'a [Reader],
    pub(crate) excluded: &'a [bool],
    pub(crate) rows: LatencyRows,
}

/// One answered query as the latency rows read it.
#[derive(Debug, Clone)]
pub(crate) struct Reader {
    pub(crate) query: QueryId,
    pub(crate) answering: Vec<usize>,
    /// Executions it may read, from its answering ones down the selectable
    /// edges, stopping at ingestion time; ascending.
    pub(crate) reach: BTreeSet<usize>,
    /// Edges between them, by position.
    edges: Vec<usize>,
    /// Its fixed latency per request, ms.
    request_ms: f64,
    /// Its fixed CPU per request (every step's), ms.
    request_cpu_ms: f64,
    /// Rounds of steps per request over the query threads.
    step_rounds: f64,
    max_latency_ms: Option<f64>,
    /// Its clock: (interval, phase within the interval), ms; `None` for a
    /// query that does not repeat on a fixed interval.
    clock: Option<(u64, u64)>,
    /// The exclusive choice it is an alternative of.
    exclusive_group: Option<String>,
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

/// Each answered query's reach, fixed costs, bound, clock and choice.
pub(crate) fn readers(selection: &SelectionInputs<'_>, cost_inputs: &CostInputs) -> Vec<Reader> {
    let selectable = selection.selectable;
    let mut by_query: BTreeMap<QueryId, Vec<usize>> = BTreeMap::new();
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
            let (clock, exclusive_group) = match entry.map(|entry| &entry.recurrence) {
                Some(QueryRecurrence::Repeated(RepeatedDemand::FixedIntervalAt {
                    interval,
                    evaluation_phase,
                    exclusive_group,
                    ..
                })) if interval.0 > 0 => {
                    let interval = u64::from(interval.0);
                    (
                        Some((interval, evaluation_phase.0 % interval)),
                        exclusive_group.clone(),
                    )
                }
                _ => (None, None),
            };
            Reader {
                query,
                answering,
                reach,
                edges,
                request_ms: fixed.latency_ms,
                request_cpu_ms: fixed.cpu_ms,
                step_rounds: fixed.step_rounds,
                max_latency_ms: entry.and_then(|entry| entry.requirements.max_latency_ms),
                clock,
                exclusive_group,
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

/// Per execution, whether it is a query-time execution whose least
/// query-time latency (its own work and, per input, the cheapest producer
/// beneath it; the inputs' largest, a lower bound whatever they share),
/// plus a reader's fixed cost per request, is over the `max_latency_ms`
/// of every query that may read it. Compared in f64, away from the
/// solver's tolerances.
pub(crate) fn over_every_readers_bound(
    selection: &SelectionInputs<'_>,
    bounds: &LatencyBoundInputs<'_>,
    readers: &[Reader],
) -> Vec<bool> {
    let selectable = selection.selectable;
    let count = selectable.executions().len();
    let mut least: Vec<Option<f64>> = vec![None; count];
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
        let mut largest_input = 0.0_f64;
        for input in 0..selectable.input_count(index) {
            let cheapest = selectable
                .edges_into(index, input)
                .iter()
                .filter(|&&position| query_ms.per_edge[position].is_some())
                .map(|&position| {
                    query_ms.per_edge[position].unwrap_or(0.0).max(0.0)
                        + least_of(
                            selectable.edges()[position].producer,
                            selection,
                            query_ms,
                            least,
                            open,
                        )
                })
                .fold(f64::INFINITY, f64::min);
            if cheapest.is_finite() {
                largest_input = largest_input.max(cheapest);
            }
        }
        open.remove(&index);
        let value = work_ms(query_ms, index) + largest_input;
        least[index] = Some(value);
        value
    }
    let mut open = BTreeSet::new();
    (0..count)
        .map(|index| {
            if at_ingestion(selection, index) {
                return false;
            }
            let readers_of: Vec<&Reader> = readers
                .iter()
                .filter(|reader| reader.reach.contains(&index))
                .collect();
            if readers_of.is_empty() {
                return false;
            }
            let least = least_of(index, selection, bounds.query_ms, &mut least, &mut open);
            let floor_ms = bounds
                .cost_inputs
                .data_plane_execution
                .request_latency_floor_ms;
            readers_of.iter().all(|reader| {
                reader.max_latency_ms.is_some_and(|bound| {
                    (reader.request_ms + least).max(floor_ms) > bound * (1.0 + 1e-9)
                })
            })
        })
        .collect()
}

/// One reader's variables: its reads of executions and of edges.
struct ReadVariables {
    executions: BTreeMap<usize, Variable>,
    edges: BTreeMap<usize, Variable>,
    /// $E_q$, ms.
    latency: Expression,
}

/// The latency rows of `model` over the selection's `variables` and the
/// executions `kept`, their variables added to `problem`.
pub(crate) fn latency_bound_rows(
    selection: &SelectionInputs<'_>,
    model: &LatencyModel<'_>,
    variables: &SelectionVariables,
    kept: &[bool],
    problem: &mut ProblemVariables,
) -> Vec<Constraint> {
    let bounds = model.bounds;
    let selectable = selection.selectable;
    let mut rows = Vec::new();
    // Per reader: reads as a flow down its selected path (what it reads of
    // a consumer flows into exactly one selected producer per input, at
    // most the edge's y; a producer is read at least as much as any edge
    // into it), and E_q.
    let reads: Vec<ReadVariables> = model
        .readers
        .iter()
        .map(|reader| {
            let executions: BTreeMap<usize, Variable> = reader
                .reach
                .iter()
                .filter(|&&index| kept[index])
                .map(|&index| (index, problem.add(variable().min(0).max(1))))
                .collect();
            for &index in &reader.answering {
                if let (Some(&z), Some(&read)) = (
                    variables.z.get(&(reader.query, index)),
                    executions.get(&index),
                ) {
                    rows.push(constraint!(read >= z));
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
                let (Some(_), Some(&producer)) = (
                    executions.get(&edge.consumer),
                    executions.get(&edge.producer),
                ) else {
                    continue;
                };
                let read = problem.add(variable().min(0).max(1));
                rows.push(constraint!(read <= y));
                rows.push(constraint!(producer >= read));
                let input = selection.physical.edge(edge.edge).input_index_of_consumer;
                *flows.entry((edge.consumer, input)).or_default() += read;
                let d = bounds.query_ms.per_edge[position].unwrap_or(0.0).max(0.0);
                latency += d * runs(edge.consumer) * read;
                edges.insert(position, read);
            }
            for ((consumer, _), flow) in flows {
                rows.push(constraint!(flow == executions[&consumer]));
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
                rows.push(constraint!(floored >= latency));
                latency = Expression::from(floored);
            }
            if let Some(bound) = reader.max_latency_ms {
                rows.push(constraint!(latency.clone() <= bound));
            }
            ReadVariables {
                executions,
                edges,
                latency,
            }
        })
        .collect();
    let position_of: BTreeMap<usize, usize> = model
        .readers
        .iter()
        .enumerate()
        .map(|(position, reader)| (reader.query.0, position))
        .collect();
    let cores = bounds
        .cost_inputs
        .data_plane_execution
        .cpu_cores
        .map(f64::from);
    let background = background_cores(selection, bounds, variables, kept);
    // The query-time work of the readers at `members` (positions in
    // `model.readers`), an execution or edge several of them read once.
    let work_of = |members: &[usize], problem: &mut ProblemVariables, rows: &mut Vec<_>| {
        let mut work = Expression::default();
        let mut once: BTreeMap<(bool, usize), Variable> = BTreeMap::new();
        for &member in members {
            let reader = &model.readers[member];
            work += reader.request_cpu_ms;
            let runs = |index: usize| match once_per_request(selection, index) {
                true => 1.0,
                false => reader.step_rounds,
            };
            for (&index, &read) in &reads[member].executions {
                if at_ingestion(selection, index) {
                    continue;
                }
                let coefficient = work_ms(bounds.query_ms, index) * runs(index);
                let used = *once.entry((false, index)).or_insert_with(|| {
                    let used = problem.add(variable().min(0).max(1));
                    work += coefficient * used;
                    used
                });
                rows.push(constraint!(used >= read));
            }
            for (&position, &read) in &reads[member].edges {
                let consumer = selectable.edges()[position].consumer;
                let coefficient =
                    bounds.query_ms.per_edge[position].unwrap_or(0.0).max(0.0) * runs(consumer);
                let used = *once.entry((true, position)).or_insert_with(|| {
                    let used = problem.add(variable().min(0).max(1));
                    work += coefficient * used;
                    used
                });
                rows.push(constraint!(used >= read));
            }
        }
        work
    };
    // Groups.
    for bound in bounds.group_latency_bounds {
        let members: Vec<usize> = bound
            .query_indices
            .iter()
            .filter_map(|query| position_of.get(query).copied())
            .collect();
        let limit = bound.max_latency_ms;
        let chains = chains(model.readers, &members, bounds.query_dependencies);
        let chain_latency = |chain: &[usize]| -> Expression {
            chain
                .iter()
                .map(|&member| reads[member].latency.clone())
                .sum()
        };
        match cores {
            None => {
                for chain in &chains {
                    rows.push(constraint!(chain_latency(chain) <= limit));
                }
            }
            Some(p) => {
                for scenario in scenarios(model.readers, &members) {
                    let work = work_of(&scenario, problem, &mut rows);
                    for chain in chains
                        .iter()
                        .filter(|chain| chain.iter().all(|member| scenario.contains(member)))
                    {
                        rows.push(constraint!(
                            work.clone() + limit * background.clone() + p * chain_latency(chain)
                                <= p * limit
                        ));
                    }
                }
            }
        }
    }
    // Rounds.
    if let (Some(p), LatencyRows::All) = (cores, model.rows) {
        for (interval, members) in coinciding_clocks(model.readers) {
            let budget = interval as f64;
            for scenario in scenarios(model.readers, &members) {
                let work = work_of(&scenario, problem, &mut rows);
                rows.push(constraint!(
                    work + budget * background.clone() <= budget * p
                ));
            }
        }
    }
    rows
}

/// $B(x)$: the plan's ingest and precompute CPU cores, those of its
/// ingestion-time executions and of the edges into them, plus the decode of
/// arriving samples every plan pays.
fn background_cores(
    selection: &SelectionInputs<'_>,
    bounds: &LatencyBoundInputs<'_>,
    variables: &SelectionVariables,
    kept: &[bool],
) -> Expression {
    let selectable = selection.selectable;
    let mut background = Expression::from(ingest_decode_cpu_core_seconds_per_second(
        bounds.data,
        bounds.cost_inputs,
    ));
    for (index, &kept) in kept.iter().enumerate() {
        if kept && at_ingestion(selection, index) {
            let cores = bounds.cpu.per_execution[index]
                .as_ref()
                .copied()
                .unwrap_or(0.0)
                .max(0.0);
            background += cores * variables.x[index];
        }
    }
    for (&position, &y) in &variables.y {
        if at_ingestion(selection, selectable.edges()[position].consumer) {
            background += bounds.cpu.per_edge[position].unwrap_or(0.0).max(0.0) * y;
        }
    }
    background
}

/// The maximal chains of [`QueryDependency`] among `members` (positions in
/// `readers`): each from a member no other member precedes to one no other
/// member follows; a member alone when it has no dependency among them.
fn chains(
    readers: &[Reader],
    members: &[usize],
    dependencies: &[QueryDependency],
) -> Vec<Vec<usize>> {
    let query = |member: usize| readers[member].query.0;
    let member_of = |q: usize| members.iter().copied().find(|&member| query(member) == q);
    let follows = |member: usize| -> Vec<usize> {
        dependencies
            .iter()
            .filter(|d| d.upstream == query(member))
            .filter_map(|d| member_of(d.dependent))
            .collect()
    };
    let starts: Vec<usize> = members
        .iter()
        .copied()
        .filter(|&member| {
            !dependencies
                .iter()
                .any(|d| d.dependent == query(member) && member_of(d.upstream).is_some())
        })
        .collect();
    let mut chains = Vec::new();
    let mut stack: Vec<Vec<usize>> = starts.into_iter().map(|start| vec![start]).collect();
    while let Some(chain) = stack.pop() {
        let next = follows(*chain.last().expect("a chain has a member"));
        if next.is_empty() {
            chains.push(chain);
        } else {
            for member in next {
                let mut longer = chain.clone();
                longer.push(member);
                stack.push(longer);
            }
        }
    }
    chains
}

/// The scenarios of `members` (positions in `readers`) in one round: every
/// member that is no alternative, with one alternative of each exclusive
/// choice among them; every member together beyond [`MOST_SCENARIOS`].
fn scenarios(readers: &[Reader], members: &[usize]) -> Vec<Vec<usize>> {
    let mut fixed = Vec::new();
    let mut choices: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for &member in members {
        match &readers[member].exclusive_group {
            Some(choice) => choices.entry(choice.as_str()).or_default().push(member),
            None => fixed.push(member),
        }
    }
    let count = choices.values().try_fold(1usize, |count, alternatives| {
        count.checked_mul(alternatives.len())
    });
    if count.is_none_or(|count| count > MOST_SCENARIOS) {
        return vec![members.to_vec()];
    }
    let mut scenarios = vec![fixed];
    for alternatives in choices.values() {
        scenarios = scenarios
            .into_iter()
            .flat_map(|scenario| {
                alternatives.iter().map(move |&alternative| {
                    let mut with = scenario.clone();
                    with.push(alternative);
                    with
                })
            })
            .collect();
    }
    scenarios
}

/// Each clock of the readers alone, and each largest set of clocks whose
/// ticks coincide (pairwise, their phases agree modulo the gcd of their
/// intervals, which by the generalized Chinese remainder theorem is when
/// all of them tick at one instant): the shortest interval among them and
/// the readers on them (positions in `readers`).
fn coinciding_clocks(readers: &[Reader]) -> Vec<(u64, Vec<usize>)> {
    let clocks: Vec<(u64, u64)> = readers
        .iter()
        .filter_map(|reader| reader.clock)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let on = |set: &[usize]| -> (u64, Vec<usize>) {
        let interval = set.iter().map(|&c| clocks[c].0).min().expect("a clock");
        let members = readers
            .iter()
            .enumerate()
            .filter(|(_, reader)| {
                reader
                    .clock
                    .is_some_and(|clock| set.iter().any(|&c| clocks[c] == clock))
            })
            .map(|(position, _)| position)
            .collect();
        (interval, members)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Query `query` on clock `clock`, an alternative of `choice` if given.
    fn reader(query: usize, clock: Option<(u64, u64)>, choice: Option<&str>) -> Reader {
        Reader {
            query: QueryId(query),
            answering: Vec::new(),
            reach: BTreeSet::new(),
            edges: Vec::new(),
            request_ms: 0.0,
            request_cpu_ms: 0.0,
            step_rounds: 1.0,
            max_latency_ms: None,
            clock,
            exclusive_group: choice.map(str::to_string),
        }
    }

    fn sorted(mut sets: Vec<Vec<usize>>) -> Vec<Vec<usize>> {
        for set in &mut sets {
            set.sort_unstable();
        }
        sets.sort();
        sets
    }

    /// A binder q0 with dependents q1 and q2, q2 binding q3: the maximal
    /// chains are q0 q1 and q0 q2 q3; a member with no dependency among
    /// the members is a chain alone; a dependency on a non-member is not
    /// followed.
    #[test]
    fn chains_follow_the_dependencies_among_the_members() {
        let readers: Vec<Reader> = (0..5).map(|q| reader(q, None, None)).collect();
        let dependencies = [
            QueryDependency {
                upstream: 0,
                dependent: 1,
            },
            QueryDependency {
                upstream: 0,
                dependent: 2,
            },
            QueryDependency {
                upstream: 2,
                dependent: 3,
            },
        ];
        assert_eq!(
            sorted(chains(&readers, &[0, 1, 2, 3, 4], &dependencies)),
            vec![vec![0, 1], vec![0, 2, 3], vec![4]]
        );
        // Without q0, q1 and q2 start their own chains.
        assert_eq!(
            sorted(chains(&readers, &[1, 2, 3], &dependencies)),
            vec![vec![1], vec![2, 3]]
        );
    }

    /// One alternative of each choice per scenario, beside every query that
    /// is no alternative: choices of 2 and 3 alternatives give 6 scenarios.
    #[test]
    fn scenarios_take_one_alternative_per_choice() {
        let readers = vec![
            reader(0, None, None),
            reader(1, None, Some("a")),
            reader(2, None, Some("a")),
            reader(3, None, Some("b")),
            reader(4, None, Some("b")),
            reader(5, None, Some("b")),
        ];
        let all = scenarios(&readers, &[0, 1, 2, 3, 4, 5]);
        assert_eq!(all.len(), 6);
        assert!(all.iter().all(|s| s.len() == 3 && s.contains(&0)));
        assert_eq!(
            sorted(scenarios(&readers, &[0, 1, 2])),
            vec![vec![0, 1], vec![0, 2]]
        );
    }

    /// Clocks of 10 s and 20 s at phase 0 tick together every 20 s; a 10 s
    /// clock at phase 5 s never ticks with them. Each clock is a round, and
    /// the two that coincide are one more, at the shorter interval.
    #[test]
    fn coinciding_clocks_add_up_at_the_shorter_interval() {
        let readers = vec![
            reader(0, Some((10_000, 0)), None),
            reader(1, Some((20_000, 0)), None),
            reader(2, Some((10_000, 5_000)), None),
            reader(3, None, None),
        ];
        let mut rounds = coinciding_clocks(&readers);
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
}
