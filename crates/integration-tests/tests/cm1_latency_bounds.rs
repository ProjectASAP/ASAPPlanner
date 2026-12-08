//! Latency bounds under cost model 1 (`UsageOverTime`): the plan respects
//! each query's `max_latency_ms`, each group's `GROUP LATENCY` bound and
//! each round's interval, by the deterministic schedule of a round whose
//! queries are all issued at its tick (test plan
//! `cm1-latency-bounds.md`):
//!
//! - per query: its predicted query-time latency `l_q` (the report's
//!   `query_execution_ms`, the freshness wait excluded) is within
//!   `max_latency_ms`;
//! - per group (Graham's bound): `CP_G + W_G / P_eff <= L_G`, `W_G` the
//!   group's query-time work (a node shared by its queries once), `CP_G`
//!   the longest dependency chain of `l_q` (a dependent after its
//!   binder), `P_eff` the deployment's cores less the plan's ingest and
//!   precompute cores;
//! - per round: `W_round / P_eff <= interval`.
//!
//! Expected plans come from a brute-force oracle, not the selection MILP:
//! each combination of the queries' plans (query-time scan or
//! ingestion-time chain, as in `group_latency.rs`) is planned alone with
//! the others excluded, the oracle reads its predicted latencies, work and
//! cost from the report, and keeps the cheapest combination within every
//! bound. Every input is JSON: a field this work adds (`cpu_cores`,
//! `query_dependencies`) is refused when loaded, so those tests fail before
//! the implementation; the per-query tests compile and run today and fail
//! on their assertions, as cost model 1 enforces no bound.

use std::collections::{BTreeMap, BTreeSet};

use asap_planner::{
    run_planning, CostInputs, DeploymentCapabilities, PlanSearchSettings, PlanningModels,
};
use asap_planner_cli::planning_stages::{lower_promql_roots, run_planning_stages_over};
use serde_json::{json, Value};

use crate::lowest_mean_latency_common::{
    cost_inputs, every, max_min_table, over_m, planned_with, usage_over_time, Planned,
};

/// Relative tolerance of every bound comparison (the solver's).
const TOLERANCE: f64 = 1e-6;

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

/// `max_over_time(m[5m])` (q0) and `min_over_time(m[5m])` (q1) every 10 s.
const MAX: &str = "max_over_time(m[5m])";
const MIN: &str = "min_over_time(m[5m])";

/// The A4 table of `lowest_mean_latency.rs` made dear at ingestion: a scan
/// reads 300,000 samples at `scan_ns` each (100 ns: 30 ms per run); a chain
/// refreshes 1,000 states per 10 s window at `state_ns` each, so it costs
/// more per second than the scan but its query-time read is short; a
/// scanned `min` folds each row `min_ns` slower than `max`.
fn table(scan_ns: f64, state_ns: f64, min_ns: f64) -> Vec<Value> {
    max_min_table(scan_ns, state_ns, min_ns)
}

/// Cost model 1 with `table` and `data_plane_execution` (JSON, `{}` for
/// the default).
fn cost_model_1(table: Vec<Value>, data_plane_execution: Value) -> Value {
    cost_inputs(usage_over_time(), table, json!({}), data_plane_execution)
}

/// [`cost_model_1`] with the deployment's `cpu_cores` (the input this work
/// adds), or without the field.
fn with_cores(table: Vec<Value>, cpu_cores: Option<u32>) -> Value {
    cost_model_1(
        table,
        match cpu_cores {
            Some(cores) => json!({"cpu_cores": cores}),
            None => json!({}),
        },
    )
}

/// A workload of `entries` over `m` (1,000 series) with `groups` as its
/// group latency bounds, `dependencies` as `(upstream, dependent)` pairs
/// (the field this work adds; omitted when empty) and the last
/// `optional_query_count` entries optional.
fn workload(
    entries: Vec<Value>,
    groups: Value,
    dependencies: &[(usize, usize)],
    optional_query_count: usize,
) -> Result<asap_planner::PlanningWorkload, String> {
    let mut workload = serde_json::to_value(over_m(entries, 1000)).unwrap();
    workload["query_workload"]["group_latency_bounds"] = groups;
    if !dependencies.is_empty() {
        workload["query_workload"]["query_dependencies"] = Value::Array(
            dependencies
                .iter()
                .map(|&(upstream, dependent)| json!({"upstream": upstream, "dependent": dependent}))
                .collect(),
        );
    }
    if optional_query_count > 0 {
        workload["query_workload"]["optional_query_count"] = json!(optional_query_count);
    }
    serde_json::from_value(workload).map_err(|error| format!("workload does not load: {error}"))
}

/// One alternative of the exclusive choice `choice` every 10 s, requested
/// at `fraction` of the rounds.
fn alternative(query: &str, choice: &str, fraction: f64, max_latency_ms: Option<f64>) -> Value {
    let mut entry = every(query, 10_000, max_latency_ms);
    entry["demand"]["fixed_interval_at"]["requested_fraction"] = json!(fraction);
    entry["demand"]["fixed_interval_at"]["exclusive_group"] = json!(choice);
    entry
}

/// No wider window levels or covers: each query then has one chain plan,
/// so the combinations are every plan's latencies, the least included.
fn single_level() -> Vec<Value> {
    vec![
        json!({"operator": "SummaryMergeWindows"}),
        json!({"operator": "TimeRangeCover"}),
    ]
}

/// Plan `workload` free to choose a scan or a chain per query.
async fn planned(
    workload: &asap_planner::PlanningWorkload,
    cost_inputs: &Value,
) -> Result<Planned, String> {
    let capabilities = DeploymentCapabilities {
        raw_data_retained: true,
        excluded_candidates: serde_json::from_value(Value::Array(single_level())).unwrap(),
        ..Default::default()
    };
    planned_with(workload, cost_inputs, &capabilities).await
}

/// The exclusions forcing each query (`MAX` or `MIN`, by `measures`) onto a
/// chain (`true`) or a query-time scan (`false`), as `group_latency.rs`.
fn forcing(measures: &[&str], on_chain: &[bool]) -> DeploymentCapabilities {
    let mut excluded = single_level();
    for (&measure, &chain) in measures.iter().zip(on_chain) {
        let exact = if measure == "max" { "Max" } else { "Min" };
        if chain {
            excluded.push(json!({"aggregate_measure": measure, "timing": "query_time"}));
            excluded.push(json!({"summary_family": {"exact": exact}, "timing": "query_time"}));
        } else {
            excluded.push(json!({"summary_family": {"exact": exact}, "timing": "ingestion_time"}));
        }
    }
    DeploymentCapabilities {
        raw_data_retained: true,
        excluded_candidates: serde_json::from_value(Value::Array(excluded)).unwrap(),
        ..Default::default()
    }
}

/// The measure of a query text (`max` or `min`).
fn measure_of(query: &str) -> &'static str {
    if query.starts_with("max") {
        "max"
    } else {
        "min"
    }
}

// ---------------------------------------------------------------------------
// The oracle
// ---------------------------------------------------------------------------

/// One combination of the queries' plans, planned alone, with what the
/// oracle reads from its report.
#[derive(Debug, Clone)]
struct Combination {
    on_chain: Vec<bool>,
    /// Per query, `l_q`: the report's `query_execution_ms`.
    latency_ms: Vec<f64>,
    cost_per_second: f64,
    /// Ingest plus precompute busy thread-seconds per second (the tables
    /// have no refresh I/O wait, so they are CPU cores).
    background_cores: f64,
    /// Per query-time node of the plan: its work per step (ms) and the
    /// queries that reach it (instant queries: one step each).
    node_work_ms: BTreeMap<u64, (f64, BTreeSet<usize>)>,
    /// Per query, its latency less the work of the nodes it reaches: the
    /// fixed cost per request.
    request_ms: Vec<f64>,
}

impl Combination {
    fn of(planned: &Planned, on_chain: Vec<bool>, query_count: usize) -> Self {
        let dag = serde_json::to_value(&planned.plan.dag).unwrap();
        let query_time: BTreeSet<u64> = dag["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|node| node["output_state"]["timing"] == "query_time")
            .map(|node| node["id"].as_u64().unwrap())
            .collect();
        let mut inputs: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for edge in dag["edges"].as_array().unwrap() {
            inputs
                .entry(edge["consumer"].as_u64().unwrap())
                .or_default()
                .push(edge["producer"].as_u64().unwrap());
        }
        let per_node: BTreeMap<u64, f64> = planned.report["predicted_usage"]["per_node"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| {
                (
                    node["node_id"].as_u64().unwrap(),
                    node["query_ms_per_step"].as_f64().unwrap_or(0.0),
                )
            })
            .collect();
        let mut node_work_ms: BTreeMap<u64, (f64, BTreeSet<usize>)> = BTreeMap::new();
        let mut request_ms = Vec::new();
        let mut latency_ms = Vec::new();
        for q in 0..query_count {
            let root = dag["roots"][q].as_u64().unwrap();
            let mut seen = BTreeSet::new();
            let mut stack = vec![root];
            // Query-time nodes only, stopping at ingestion time, as the
            // report's latency does.
            while let Some(node) = stack.pop() {
                if !query_time.contains(&node) || !seen.insert(node) {
                    continue;
                }
                stack.extend(inputs.get(&node).into_iter().flatten().copied());
            }
            let reached: f64 = seen.iter().map(|node| per_node[node]).sum();
            for &node in &seen {
                node_work_ms
                    .entry(node)
                    .or_insert((per_node[&node], BTreeSet::new()))
                    .1
                    .insert(q);
            }
            let latency = planned.query_ms(q, "query_execution_ms");
            latency_ms.push(latency);
            request_ms.push((latency - reached).max(0.0));
        }
        let configuration = &planned.report["predicted_usage"]["recommended_configuration"];
        let busy = |role: &str| {
            configuration[role]["predicted_busy_thread_seconds_per_second"]
                .as_f64()
                .unwrap_or(0.0)
        };
        Combination {
            on_chain,
            latency_ms,
            cost_per_second: planned.report["cost_per_second"].as_f64().unwrap(),
            background_cores: busy("ingest") + busy("precompute"),
            node_work_ms,
            request_ms,
        }
    }

    /// `W` over `queries`: the work of each node any of them reads, once,
    /// plus each query's fixed cost per request.
    fn work_ms(&self, queries: &[usize]) -> f64 {
        let nodes: f64 = self
            .node_work_ms
            .values()
            .filter(|(_, readers)| readers.iter().any(|q| queries.contains(q)))
            .map(|(work, _)| work)
            .sum();
        nodes + queries.iter().map(|&q| self.request_ms[q]).sum::<f64>()
    }

    /// `CP` over `queries`: the longest chain of `l_q` along `dependencies`
    /// (both ends in `queries`).
    fn critical_path_ms(&self, queries: &[usize], dependencies: &[(usize, usize)]) -> f64 {
        fn longest(
            q: usize,
            latency: &[f64],
            queries: &[usize],
            dependencies: &[(usize, usize)],
        ) -> f64 {
            latency[q]
                + dependencies
                    .iter()
                    .filter(|(upstream, dependent)| *upstream == q && queries.contains(dependent))
                    .map(|&(_, dependent)| longest(dependent, latency, queries, dependencies))
                    .fold(0.0, f64::max)
        }
        queries
            .iter()
            .map(|&q| longest(q, &self.latency_ms, queries, dependencies))
            .fold(0.0, f64::max)
    }

    /// `P_eff`: `cores` less the background; `None` cores: unbounded.
    fn effective_cores(&self, cores: Option<u32>) -> Option<f64> {
        cores.map(|cores| f64::from(cores) - self.background_cores)
    }

    /// Graham's bound of a group: `CP + W / P_eff` (`CP` alone without a
    /// core count; infinite when `P_eff <= 0`).
    fn graham_ms(
        &self,
        queries: &[usize],
        dependencies: &[(usize, usize)],
        cores: Option<u32>,
    ) -> f64 {
        let cp = self.critical_path_ms(queries, dependencies);
        match self.effective_cores(cores) {
            None => cp,
            Some(p) if p <= 0.0 => f64::INFINITY,
            Some(p) => cp + self.work_ms(queries) / p,
        }
    }
}

/// A latency target: query `q`'s or group `g`'s.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Target {
    Query(usize),
    Group(usize),
}

/// The bounds a workload states, as the oracle checks them. Worst-case:
/// a group or a round is checked in each scenario of its queries (every
/// query that is no alternative, with one alternative of each exclusive
/// choice), as at most one alternative of a choice runs per round.
#[derive(Debug, Clone, Default)]
struct Bounds {
    /// Per answered query, its `max_latency_ms`.
    max_latency_ms: Vec<Option<f64>>,
    /// Per group: its queries and `L_G`.
    groups: Vec<(Vec<usize>, f64)>,
    dependencies: Vec<(usize, usize)>,
    /// Per answered query, the exclusive choice it is an alternative of.
    choice: Vec<Option<usize>>,
    cpu_cores: Option<u32>,
    /// Every query's interval, ms, unless `intervals_ms` lists them.
    interval_ms: f64,
    /// Per query, its interval, ms (all at phase 0, so every clock
    /// coincides with every other); empty: `interval_ms` for each.
    intervals_ms: Vec<f64>,
}

impl Bounds {
    fn within(value: f64, bound: f64) -> bool {
        value <= bound * (1.0 + TOLERANCE)
    }

    /// The scenarios of `queries`.
    fn scenarios(&self, queries: &[usize]) -> Vec<Vec<usize>> {
        let mut scenarios = vec![queries
            .iter()
            .copied()
            .filter(|&q| self.choice[q].is_none())
            .collect::<Vec<_>>()];
        let choices: BTreeSet<usize> = queries.iter().filter_map(|&q| self.choice[q]).collect();
        for choice in choices {
            let alternatives: Vec<usize> = queries
                .iter()
                .copied()
                .filter(|&q| self.choice[q] == Some(choice))
                .collect();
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

    /// The rounds to fit: each clock's queries with its interval, and all
    /// clocks together (they coincide at phase 0) with the shortest one.
    fn rounds(&self) -> Vec<(Vec<usize>, f64)> {
        let n = self.choice.len();
        let interval = |q: usize| {
            self.intervals_ms
                .get(q)
                .copied()
                .unwrap_or(self.interval_ms)
        };
        let mut clocks: Vec<f64> = (0..n).map(interval).collect();
        clocks.sort_by(f64::total_cmp);
        clocks.dedup();
        let mut rounds: Vec<(Vec<usize>, f64)> = clocks
            .iter()
            .map(|&t| ((0..n).filter(|&q| interval(q) == t).collect(), t))
            .collect();
        if clocks.len() > 1 {
            rounds.push(((0..n).collect(), clocks[0]));
        }
        rounds
    }

    /// Whether `c` meets every bound.
    fn feasible(&self, c: &Combination) -> bool {
        let per_query = self
            .max_latency_ms
            .iter()
            .zip(&c.latency_ms)
            .all(|(bound, &l)| bound.map_or(true, |bound| Self::within(l, bound)));
        let groups = self.groups.iter().all(|(queries, bound)| {
            self.scenarios(queries).iter().all(|scenario| {
                Self::within(
                    c.graham_ms(scenario, &self.dependencies, self.cpu_cores),
                    *bound,
                )
            })
        });
        let rounds = match c.effective_cores(self.cpu_cores) {
            None => true,
            Some(p) if p <= 0.0 => false,
            Some(p) => self.rounds().iter().all(|(queries, budget)| {
                self.scenarios(queries)
                    .iter()
                    .all(|scenario| Self::within(c.work_ms(scenario) / p, *budget))
            }),
        };
        per_query && groups && rounds
    }

    /// Each target: its identity, `b_i`, and whether it is a group.
    fn targets(&self) -> Vec<(Target, f64)> {
        let queries = self
            .max_latency_ms
            .iter()
            .enumerate()
            .filter_map(|(q, bound)| bound.map(|bound| (Target::Query(q), bound)));
        let groups = self
            .groups
            .iter()
            .enumerate()
            .map(|(g, (_, bound))| (Target::Group(g), *bound));
        queries.chain(groups).collect()
    }

    /// `v_i(c)`, as the plan report gives it: a query's latency; a group's
    /// Graham bound, the largest of its scenarios'.
    fn value(&self, target: Target, c: &Combination) -> f64 {
        match target {
            Target::Query(q) => c.latency_ms[q],
            Target::Group(g) => self
                .scenarios(&self.groups[g].0)
                .iter()
                .map(|s| c.graham_ms(s, &self.dependencies, self.cpu_cores))
                .fold(0.0, f64::max),
        }
    }

    /// `e_i(c)`: how far `c` is over `limit`, relative to it.
    fn excess(&self, target: Target, limit: f64, c: &Combination) -> f64 {
        (self.value(target, c) / limit - 1.0).max(0.0)
    }

    /// The targets `c` is over, with each target and predicted latency.
    fn exceeded(&self, c: &Combination) -> Vec<(Target, f64, f64)> {
        self.targets()
            .into_iter()
            .map(|(target, bound)| (target, bound, self.value(target, c)))
            .filter(|&(_, bound, predicted)| !Self::within(predicted, bound))
            .collect()
    }

    /// The oracle of best effort (test plan, section 11.2), by
    /// enumeration; `None` when no combination fits the rounds.
    fn best_effort<'c>(&self, all: &'c [Combination]) -> Option<&'c Combination> {
        let rounds_only = Bounds {
            max_latency_ms: Vec::new(),
            groups: Vec::new(),
            ..self.clone()
        };
        let fitting: Vec<&Combination> = all.iter().filter(|c| rounds_only.feasible(c)).collect();
        // (target, L_i, unmeetable)
        let limits: Vec<(Target, f64, bool)> = self
            .targets()
            .into_iter()
            .map(|(target, bound)| {
                let least = fitting
                    .iter()
                    .map(|c| self.value(target, c))
                    .fold(f64::INFINITY, f64::min);
                let unmeetable = !Self::within(least, bound);
                (target, if unmeetable { least } else { bound }, unmeetable)
            })
            .collect();
        let total = |c: &Combination, of_unmeetable: bool| -> f64 {
            let sum: f64 = limits
                .iter()
                .filter(|(_, _, unmeetable)| *unmeetable == of_unmeetable)
                .map(|&(target, limit, _)| self.excess(target, limit, c))
                .sum();
            // Within the solver's tolerance: no excess.
            if sum <= 10.0 * TOLERANCE {
                0.0
            } else {
                sum
            }
        };
        fitting.into_iter().min_by(|a, b| {
            total(a, false)
                .total_cmp(&total(b, false))
                .then(total(a, true).total_cmp(&total(b, true)))
                .then(a.cost_per_second.total_cmp(&b.cost_per_second))
        })
    }

    /// The oracle: the cheapest combination meeting every bound.
    fn cheapest<'c>(&self, all: &'c [Combination]) -> Option<&'c Combination> {
        all.iter()
            .filter(|c| self.feasible(c))
            .min_by(|a, b| a.cost_per_second.total_cmp(&b.cost_per_second))
    }
}

/// Every combination of `queries`' plans (scan or chain each), each query
/// every 10 s without a bound, planned alone under `cost_inputs` (without
/// the new fields, so this runs today).
async fn combinations(queries: &[&str], cost_inputs: &Value) -> Vec<Combination> {
    let entries: Vec<Value> = queries.iter().map(|q| every(q, 10_000, None)).collect();
    combinations_of(entries, queries, cost_inputs).await
}

/// [`combinations`] of the workload `entries` (their texts `queries`), any
/// bound in them removed.
async fn combinations_of(
    mut entries: Vec<Value>,
    queries: &[&str],
    cost_inputs: &Value,
) -> Vec<Combination> {
    for entry in &mut entries {
        entry["requirements"]["max_latency_ms"] = Value::Null;
    }
    let workload = workload(entries, json!([]), &[], 0).unwrap();
    let measures: Vec<&str> = queries.iter().map(|q| measure_of(q)).collect();
    let mut all = Vec::new();
    for mask in 0..(1usize << queries.len()) {
        let on_chain: Vec<bool> = (0..queries.len()).map(|q| mask & (1 << q) != 0).collect();
        let forced = planned_with(&workload, cost_inputs, &forcing(&measures, &on_chain))
            .await
            .unwrap_or_else(|error| panic!("{on_chain:?}: {error}"));
        let reads: Vec<bool> = (0..queries.len())
            .map(|q| forced.query_reads_a_view(q))
            .collect();
        assert_eq!(reads, on_chain, "the exclusions force the combination");
        all.push(Combination::of(&forced, on_chain, queries.len()));
    }
    let mut costs: Vec<f64> = all.iter().map(|c| c.cost_per_second).collect();
    costs.sort_by(f64::total_cmp);
    assert!(
        costs
            .windows(2)
            .all(|pair| pair[1] > pair[0] * (1.0 + 1e-3)),
        "instance: combination costs are distinct ({all:?})"
    );
    all
}

/// The queries of `planned` that read a chain.
fn on_chain_of(planned: &Planned, query_count: usize) -> Vec<bool> {
    (0..query_count)
        .map(|q| planned.query_reads_a_view(q))
        .collect()
}

/// Bounds strictly between the distinct `values` (and one above, one
/// below them all): each one a different set of feasible combinations.
fn sweep(values: &[f64]) -> Vec<f64> {
    let mut sorted: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    sorted.sort_by(f64::total_cmp);
    sorted.dedup_by(|a, b| (*a - *b).abs() <= 1e-3 * b.abs().max(1e-9));
    let mut bounds = vec![sorted[0] * 0.5];
    for pair in sorted.windows(2) {
        bounds.push((pair[0] + pair[1]) / 2.0);
    }
    bounds.push(sorted[sorted.len() - 1] * 2.0);
    bounds
}

/// The report's exceeded latency targets.
fn exceeded_of(planned: &Planned) -> Vec<(Target, f64, f64)> {
    planned.report["exceeded_latency_targets"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            let index = |kind: &str| entry["target"][kind].as_u64().map(|i| i as usize);
            let target = match (index("query"), index("group")) {
                (Some(q), None) => Target::Query(q),
                (None, Some(g)) => Target::Group(g),
                _ => panic!("a target names a query or a group: {entry}"),
            };
            (
                target,
                entry["max_latency_ms"].as_f64().unwrap(),
                entry["predicted_latency_ms"].as_f64().unwrap(),
            )
        })
        .collect()
}

/// Check one planner result against the oracle: the oracle's combination
/// is selected and the report marks exactly the targets it is over, or,
/// when no combination fits the rounds, planning fails naming
/// `LatencyOverRepeatInterval`.
fn assert_matches_oracle(
    label: &str,
    selected: Result<Planned, String>,
    bounds: &Bounds,
    all: &[Combination],
) {
    let query_count = bounds.choice.len();
    let Some(expected) = bounds.best_effort(all) else {
        let error = selected.err().unwrap_or_else(|| {
            panic!("{label}: no combination fits the rounds, the planner returned a plan")
        });
        assert!(
            error.contains("LatencyOverRepeatInterval"),
            "{label}: {error}"
        );
        return;
    };
    let selected = selected.unwrap_or_else(|error| panic!("{label}: {error}"));
    assert_eq!(
        on_chain_of(&selected, query_count),
        expected.on_chain,
        "{label}: oracle {expected:?}"
    );
    // The hard rule and best effort agree whenever every bound can be met.
    if let Some(cheapest) = bounds.cheapest(all) {
        if bounds
            .targets()
            .iter()
            .all(|&(t, b)| Bounds::within(bounds.value(t, cheapest), b))
        {
            assert_eq!(cheapest.on_chain, expected.on_chain, "{label}");
        }
    }
    let (marked, over) = (exceeded_of(&selected), bounds.exceeded(expected));
    assert_eq!(marked.len(), over.len(), "{label}: {marked:?} vs {over:?}");
    for (m, o) in marked.iter().zip(&over) {
        assert_eq!((m.0, m.1), (o.0, o.1), "{label}");
        assert!(
            (m.2 - o.2).abs() <= 1e-3 * o.2,
            "{label}: {marked:?} vs {over:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// The oracle itself (no planner)
// ---------------------------------------------------------------------------

/// O1. The oracle's arithmetic on a hand-built combination: two queries
/// sharing one node of 30 ms, each with 2 ms of its own and 1 ms per
/// request, 0.5 cores of background. W = 30 + 2 + 2 + 1 + 1 = 36 ms;
/// independent CP = max(33, 33) = 33; with q0 -> q1 CP = 66; on 2 cores
/// P_eff = 1.5, so Graham = 33 + 24 = 57 (independent), 90 (dependent).
/// As alternatives of one choice, each scenario holds one query: W = 33,
/// Graham = 33 + 22 = 55, so 55 is within and 54 is not.
#[test]
fn o1_oracle_arithmetic() {
    let c = Combination {
        on_chain: vec![false, false],
        latency_ms: vec![33.0, 33.0],
        cost_per_second: 1.0,
        background_cores: 0.5,
        node_work_ms: BTreeMap::from([
            (0, (30.0, BTreeSet::from([0, 1]))),
            (1, (2.0, BTreeSet::from([0]))),
            (2, (2.0, BTreeSet::from([1]))),
        ]),
        request_ms: vec![1.0, 1.0],
    };
    let both = [0, 1];
    assert_eq!(c.work_ms(&both), 36.0);
    assert_eq!(c.critical_path_ms(&both, &[]), 33.0);
    assert_eq!(c.critical_path_ms(&both, &[(0, 1)]), 66.0);
    assert_eq!(c.graham_ms(&both, &[], Some(2)), 57.0);
    assert_eq!(c.graham_ms(&both, &[(0, 1)], Some(2)), 90.0);
    assert_eq!(c.graham_ms(&both, &[], None), 33.0);
    assert_eq!(c.work_ms(&[0]), 33.0);
    // No core left after the background: no plan.
    assert_eq!(c.graham_ms(&both, &[], Some(0)), f64::INFINITY);
    let bounds = Bounds {
        max_latency_ms: vec![None, None],
        groups: vec![(both.to_vec(), 57.0)],
        choice: vec![None, None],
        cpu_cores: Some(2),
        interval_ms: 10_000.0,
        ..Bounds::default()
    };
    assert!(bounds.feasible(&c));
    let tighter = Bounds {
        groups: vec![(both.to_vec(), 56.0)],
        ..bounds.clone()
    };
    assert!(!tighter.feasible(&c));
    let short_round = Bounds {
        groups: vec![],
        interval_ms: 23.0,
        ..bounds
    };
    // W / P_eff = 36 / 1.5 = 24 > 23.
    assert!(!short_round.feasible(&c));
    let alternatives = Bounds {
        max_latency_ms: vec![None, None],
        groups: vec![(both.to_vec(), 55.0)],
        choice: vec![Some(0), Some(0)],
        cpu_cores: Some(2),
        interval_ms: 10_000.0,
        ..Bounds::default()
    };
    assert_eq!(alternatives.scenarios(&both), vec![vec![0], vec![1]]);
    assert!(alternatives.feasible(&c));
    assert!(!Bounds {
        groups: vec![(both.to_vec(), 54.0)],
        ..alternatives
    }
    .feasible(&c));
    // Two clocks at phase 0, 10 s and 20 s: each alone, and both at the
    // 10 s budget where their ticks coincide.
    let clocks = Bounds {
        choice: vec![None, None],
        cpu_cores: Some(2),
        intervals_ms: vec![10_000.0, 20_000.0],
        ..Bounds::default()
    };
    assert_eq!(
        clocks.rounds(),
        vec![
            (vec![0], 10_000.0),
            (vec![1], 20_000.0),
            (vec![0, 1], 10_000.0)
        ]
    );
}

// ---------------------------------------------------------------------------
// Per query
// ---------------------------------------------------------------------------

/// The per-query instance: q0 alone, scanned (about 30 ms of query time,
/// the cheaper plan) or on a chain (dearer, under 1 ms of query time).
async fn single_max() -> (Value, Vec<Combination>) {
    let settings = cost_model_1(table(100.0, 1_000_000.0, 0.0), json!({}));
    let all = combinations(&[MAX], &settings).await;
    (settings, all)
}

/// L1. Cost model 1 keeps each query's query-time latency within its
/// `max_latency_ms`: for a bound above both plans, between them and below
/// both, the plan is the oracle's cheapest within the bound, and the
/// least-latency plan, marked, when no plan is.
#[tokio::test]
async fn l1_cost_model_1_respects_max_latency_ms() {
    let (settings, all) = single_max().await;
    let scan = &all[0];
    let chain = &all[1];
    assert!(
        scan.cost_per_second < chain.cost_per_second && scan.latency_ms[0] > chain.latency_ms[0],
        "instance: the cheaper scan is slower ({all:?})"
    );
    for bound in sweep(&[scan.latency_ms[0], chain.latency_ms[0]]) {
        let workload = workload(vec![every(MAX, 10_000, Some(bound))], json!([]), &[], 0).unwrap();
        let bounds = Bounds {
            max_latency_ms: vec![Some(bound)],
            choice: vec![None],
            interval_ms: 10_000.0,
            ..Bounds::default()
        };
        assert_matches_oracle(
            &format!("max_latency_ms {bound}"),
            planned(&workload, &settings).await,
            &bounds,
            &all,
        );
    }
}

/// L2. A bound no plan meets is best effort: the least-latency plan, not
/// the cheapest, and the report marks the query's target with the
/// predicted latency.
#[tokio::test]
async fn l2_an_unmeetable_bound_gets_the_least_latency_and_is_marked() {
    let (settings, all) = single_max().await;
    let least = all[1].latency_ms[0];
    let bound = least * 0.5;
    let workload = workload(vec![every(MAX, 10_000, Some(bound))], json!([]), &[], 0).unwrap();
    let selected = planned(&workload, &settings)
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(selected.query_reads_a_view(0), "the faster chain");
    let marked = exceeded_of(&selected);
    assert_eq!(marked.len(), 1, "{marked:?}");
    assert_eq!((marked[0].0, marked[0].1), (Target::Query(0), bound));
    assert!((marked[0].2 - least).abs() <= 1e-6 * least, "{marked:?}");
}

/// L3. A bound every plan meets changes nothing: the plan and its cost are
/// those without the bound (no over-constraint, e.g. by counting the
/// freshness wait).
#[tokio::test]
async fn l3_a_loose_bound_changes_nothing() {
    let (settings, all) = single_max().await;
    let most = all.iter().map(|c| c.latency_ms[0]).fold(0.0, f64::max);
    let free = planned(
        &workload(vec![every(MAX, 10_000, None)], json!([]), &[], 0).unwrap(),
        &settings,
    )
    .await
    .unwrap();
    let loose = planned(
        &workload(
            vec![every(MAX, 10_000, Some(most * 2.0))],
            json!([]),
            &[],
            0,
        )
        .unwrap(),
        &settings,
    )
    .await
    .unwrap();
    assert_eq!(free.plan.dag, loose.plan.dag);
    assert_eq!(
        free.report["cost_per_second"],
        loose.report["cost_per_second"]
    );
}

/// L4. The bound is on query-time latency only: the chain's freshness wait
/// (its 1 s refresh, in the report's `latency_ms`) is over the bound but
/// its `query_execution_ms` is within it, so the chain is selected rather
/// than no plan.
#[tokio::test]
async fn l4_the_freshness_wait_is_not_bounded() {
    let (settings, all) = single_max().await;
    let chain = &all[1];
    let scan = &all[0];
    let bound = (chain.latency_ms[0] + scan.latency_ms[0]) / 2.0;
    let workload = workload(vec![every(MAX, 10_000, Some(bound))], json!([]), &[], 0).unwrap();
    let selected = planned(&workload, &settings)
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(
        selected.query_ms(0, "latency_ms") > bound,
        "instance: the chain's whole latency (freshness included) is over the bound"
    );
    assert!(selected.query_reads_a_view(0), "the chain");
    assert!(selected.query_ms(0, "query_execution_ms") <= bound * (1.0 + TOLERANCE));
}

/// L5. As under cost model 3 (A18), an execution whose least query-time
/// latency is over every reader's bound is left out before the MILP and
/// counted in the selection's `executions_pruned_by_latency_bound`.
#[tokio::test]
async fn l5_executions_over_every_readers_bound_are_pruned() {
    let (settings, all) = single_max().await;
    let bound = (all[0].latency_ms[0] + all[1].latency_ms[0]) / 2.0;
    let workload = workload(vec![every(MAX, 10_000, Some(bound))], json!([]), &[], 0).unwrap();
    let settings: CostInputs = serde_json::from_value(settings).unwrap();
    let capabilities = DeploymentCapabilities {
        raw_data_retained: true,
        ..Default::default()
    };
    let models = PlanningModels::builtin()
        .with_cost_inputs(&settings)
        .with_deployment_capabilities(&capabilities);
    let entries: Vec<_> = workload.query_workload.entries().collect();
    let data = workload.data_workload.clone().unwrap();
    let run = run_planning_stages_over(
        lower_promql_roots(&workload).unwrap(),
        &entries,
        &data,
        models,
    )
    .unwrap();
    let (_, selection) = run.run.selection.as_ref().expect("a plan is selected");
    assert!(
        selection.executions_pruned_by_latency_bound > 0,
        "the scan's executions are left out"
    );
}

/// L6. An optional query (a lightcone, never issued) needs no latency
/// bound: its own bound, tighter than any plan, does not make planning
/// fail, and the plan is the one without that bound.
#[tokio::test]
async fn l6_an_optional_query_has_no_latency_bound() {
    let settings = cost_model_1(table(100.0, 1_000_000.0, 0.0), json!({}));
    let with_bound = |bound| {
        workload(
            vec![every(MAX, 10_000, None), every(MIN, 10_000, bound)],
            json!([]),
            &[],
            1,
        )
        .unwrap()
    };
    let free = planned(&with_bound(None), &settings).await.unwrap();
    let bounded = planned(&with_bound(Some(1e-6)), &settings)
        .await
        .unwrap_or_else(|error| panic!("the optional query's bound is not enforced: {error}"));
    assert_eq!(free.plan.dag, bounded.plan.dag);
}

/// L7. An exclusive alternative's bound holds whenever it is requested,
/// whatever its fraction: q0 and q1 are the alternatives of one choice at
/// 0.5 each, q0 bounded between its chain and scan latencies, so q0 reads
/// its chain.
#[tokio::test]
async fn l7_an_alternatives_bound_ignores_its_fraction() {
    let settings = cost_model_1(table(100.0, 1_000_000.0, 3_333.0), json!({}));
    let alternatives = |bound| {
        vec![
            alternative(MAX, "c", 0.5, bound),
            alternative(MIN, "c", 0.5, None),
        ]
    };
    let all = combinations_of(alternatives(None), &[MAX, MIN], &settings).await;
    let scanned = all.iter().find(|c| !c.on_chain[0]).unwrap().latency_ms[0];
    let chained = all.iter().find(|c| c.on_chain[0]).unwrap().latency_ms[0];
    assert!(chained < scanned, "instance ({all:?})");
    let bound = (scanned + chained) / 2.0;
    let workload = workload(alternatives(Some(bound)), json!([]), &[], 0).unwrap();
    let selected = planned(&workload, &settings)
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(selected.query_reads_a_view(0), "q0 on its chain");
    assert!(selected.query_ms(0, "query_execution_ms") <= bound * (1.0 + TOLERANCE));
}

// ---------------------------------------------------------------------------
// Per group (Graham's bound)
// ---------------------------------------------------------------------------

/// The group instance: q0 (`max`) and q1 (`min`), each scanned or chained;
/// both scanned share one scan; chains refresh at `state_ns` per state.
async fn max_and_min(state_ns: f64, min_ns: f64) -> (Vec<Value>, Vec<Combination>) {
    let table = table(100.0, state_ns, min_ns);
    let all = combinations(&[MAX, MIN], &cost_model_1(table.clone(), json!({}))).await;
    (table, all)
}

/// Plan q0 and q1 under one group bound `bound_ms` with `dependencies`
/// and `cpu_cores`, against the oracle.
async fn check_group(
    label: &str,
    table: &[Value],
    all: &[Combination],
    bound_ms: f64,
    dependencies: &[(usize, usize)],
    cpu_cores: Option<u32>,
) {
    let selected = match workload(
        vec![every(MAX, 10_000, None), every(MIN, 10_000, None)],
        json!([{"query_indices": [0, 1], "max_latency_ms": bound_ms}]),
        dependencies,
        0,
    ) {
        Ok(workload) => planned(&workload, &with_cores(table.to_vec(), cpu_cores)).await,
        Err(error) => Err(error),
    };
    let bounds = Bounds {
        max_latency_ms: vec![None, None],
        groups: vec![(vec![0, 1], bound_ms)],
        dependencies: dependencies.to_vec(),
        choice: vec![None, None],
        cpu_cores,
        interval_ms: 10_000.0,
        intervals_ms: Vec::new(),
    };
    assert_matches_oracle(
        &format!("{label}: group bound {bound_ms} ms"),
        selected,
        &bounds,
        all,
    );
}

/// G1. Independent queries on 2 cores: for bounds between every
/// combination's Graham value, the plan is the oracle's.
#[tokio::test]
async fn g1_group_bound_matches_the_oracle() {
    let (table, all) = max_and_min(1_000_000.0, 3_333.0).await;
    let values: Vec<f64> = all
        .iter()
        .map(|c| c.graham_ms(&[0, 1], &[], Some(2)))
        .collect();
    let unconstrained = Bounds {
        max_latency_ms: vec![None, None],
        choice: vec![None, None],
        interval_ms: 10_000.0,
        ..Bounds::default()
    }
    .cheapest(&all)
    .unwrap()
    .clone();
    let least = values.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        unconstrained.graham_ms(&[0, 1], &[], Some(2)) > least * (1.0 + 1e-3),
        "instance: the bound must bind ({all:?})"
    );
    for bound in sweep(&values) {
        check_group("independent", &table, &all, bound, &[], Some(2)).await;
    }
}

/// G2. A dependency lengthens the critical path: with q0 -> q1, CP is
/// l0 + l1, so some bound that admits a plan of independent queries
/// admits a dearer one or none; the plan is the oracle's for each bound.
#[tokio::test]
async fn g2_a_dependent_runs_after_its_binder() {
    let (table, all) = max_and_min(1_000_000.0, 3_333.0).await;
    let dependencies = [(0, 1)];
    let independent: Vec<f64> = all
        .iter()
        .map(|c| c.graham_ms(&[0, 1], &[], Some(2)))
        .collect();
    let dependent: Vec<f64> = all
        .iter()
        .map(|c| c.graham_ms(&[0, 1], &dependencies, Some(2)))
        .collect();
    let mut values = independent.clone();
    values.extend(&dependent);
    let bounds = sweep(&values);
    let differs = bounds.iter().any(|&bound| {
        let oracle = |deps: &[(usize, usize)]| {
            Bounds {
                max_latency_ms: vec![None, None],
                groups: vec![(vec![0, 1], bound)],
                dependencies: deps.to_vec(),
                choice: vec![None, None],
                cpu_cores: Some(2),
                interval_ms: 10_000.0,
                ..Bounds::default()
            }
            .cheapest(&all)
            .map(|c| c.on_chain.clone())
        };
        oracle(&[]) != oracle(&dependencies)
    });
    assert!(
        differs,
        "instance: the dependency must change the oracle ({all:?})"
    );
    for bound in bounds {
        check_group("q0 -> q1", &table, &all, bound, &dependencies, Some(2)).await;
    }
}

/// G3. A node the group's queries share counts once in W_G: both scanned,
/// q0 and q1 read one scan; on 1 core, a bound between Graham's value with
/// the scan once and with it twice admits the shared plan, the cheapest.
#[tokio::test]
async fn g3_a_shared_node_counts_once_in_the_groups_work() {
    let (table, all) = max_and_min(1_000_000.0, 3_333.0).await;
    let scans = &all[0];
    assert_eq!(scans.on_chain, [false, false]);
    let shared = scans
        .node_work_ms
        .values()
        .filter(|(_, readers)| readers.len() == 2)
        .map(|(work, _)| work)
        .sum::<f64>();
    assert!(shared > 1.0, "instance: the scans share a node ({scans:?})");
    let once = scans.graham_ms(&[0, 1], &[], Some(1));
    let twice = once + shared;
    let bound = (once + twice) / 2.0;
    let cheapest = all
        .iter()
        .min_by(|a, b| a.cost_per_second.total_cmp(&b.cost_per_second))
        .unwrap();
    assert_eq!(
        cheapest.on_chain,
        [false, false],
        "instance: the scans are cheapest"
    );
    check_group("shared scan", &table, &all, bound, &[], Some(1)).await;
}

/// G4. The background takes cores from the queries: a chain's ingest and
/// precompute busy cores lower P_eff, so with the same bound the oracle's
/// plan changes with the deployment's cores; the plan follows it.
#[tokio::test]
async fn g4_background_cores_reduce_the_parallelism() {
    let (table, all) = max_and_min(5_000_000.0, 3_333.0).await;
    assert!(
        all.iter().any(|c| c.background_cores > 0.3),
        "instance: a chain plan keeps cores busy ({all:?})"
    );
    let mut values = Vec::new();
    for cores in [1, 2, 4] {
        values.extend(all.iter().map(|c| c.graham_ms(&[0, 1], &[], Some(cores))));
    }
    // Ignoring the background must change the oracle for some bound and
    // core count, or the test does not test it.
    let without_background: Vec<Combination> = all
        .iter()
        .cloned()
        .map(|mut c| {
            c.background_cores = 0.0;
            c
        })
        .collect();
    let bounds = sweep(&values);
    let matters = bounds.iter().any(|&bound| {
        [1, 2, 4].iter().any(|&cores| {
            let b = Bounds {
                max_latency_ms: vec![None, None],
                groups: vec![(vec![0, 1], bound)],
                choice: vec![None, None],
                cpu_cores: Some(cores),
                interval_ms: 10_000.0,
                ..Bounds::default()
            };
            b.cheapest(&all).map(|c| c.on_chain.clone())
                != b.cheapest(&without_background).map(|c| c.on_chain.clone())
        })
    });
    assert!(matters, "instance: the background must matter ({all:?})");
    for cores in [1, 2, 4] {
        for &bound in &bounds {
            check_group(
                &format!("{cores} cores"),
                &table,
                &all,
                bound,
                &[],
                Some(cores),
            )
            .await;
        }
    }
}

/// G5. Without the deployment's core count, a group bound still holds its
/// critical path (`CP_G <= L_G`, true on any number of cores): bounds
/// between the combinations' CP select the oracle's plan.
#[tokio::test]
async fn g5_without_a_core_count_the_critical_path_is_bounded() {
    let (table, all) = max_and_min(1_000_000.0, 3_333.0).await;
    let values: Vec<f64> = all
        .iter()
        .map(|c| c.critical_path_ms(&[0, 1], &[]))
        .collect();
    for bound in sweep(&values) {
        check_group("no cores", &table, &all, bound, &[], None).await;
    }
}

/// G6. Exclusive alternatives in a group: at most one is requested per
/// round, so the bound must hold whichever runs: W_G and CP_G are each
/// scenario's (one alternative), every scenario bounded (worst case, not
/// weighted by the fractions); the plan is the oracle's for bounds between
/// the combinations' values.
#[tokio::test]
async fn g6_alternatives_count_at_the_slowest_alternative() {
    let table = table(100.0, 1_000_000.0, 3_333.0);
    let alternatives = vec![
        alternative(MAX, "c", 0.5, None),
        alternative(MIN, "c", 0.5, None),
    ];
    let all = combinations_of(
        alternatives.clone(),
        &[MAX, MIN],
        &cost_model_1(table.clone(), json!({})),
    )
    .await;
    let bounds_for = |bound| Bounds {
        max_latency_ms: vec![None, None],
        groups: vec![(vec![0, 1], bound)],
        choice: vec![Some(0), Some(0)],
        cpu_cores: Some(1),
        interval_ms: 10_000.0,
        ..Bounds::default()
    };
    let values: Vec<f64> = all
        .iter()
        .map(|c| {
            bounds_for(0.0)
                .scenarios(&[0, 1])
                .iter()
                .map(|scenario| c.graham_ms(scenario, &[], Some(1)))
                .fold(0.0, f64::max)
        })
        .collect();
    for bound in sweep(&values) {
        let selected = match workload(
            alternatives.clone(),
            json!([{"query_indices": [0, 1], "max_latency_ms": bound}]),
            &[],
            0,
        ) {
            Ok(workload) => planned(&workload, &with_cores(table.clone(), Some(1))).await,
            Err(error) => Err(error),
        };
        assert_matches_oracle(
            &format!("alternatives: group bound {bound} ms"),
            selected,
            &bounds_for(bound),
            &all,
        );
    }
}

/// G7. A dependent requested in a fraction of the rounds counts in full:
/// q1 (`WITH RATE 0.3` in SIL) runs after q0 at a requested fraction of
/// 0.3, and the group bound must hold in the rounds where it runs, so the
/// oracle (which ignores the fraction) decides.
#[tokio::test]
async fn g7_a_dependent_counts_in_full_whatever_its_rate() {
    let table = table(100.0, 1_000_000.0, 3_333.0);
    let mut entries = vec![every(MAX, 10_000, None), every(MIN, 10_000, None)];
    entries[1]["demand"]["fixed_interval_at"]["requested_fraction"] = json!(0.3);
    let all = combinations_of(
        entries.clone(),
        &[MAX, MIN],
        &cost_model_1(table.clone(), json!({})),
    )
    .await;
    let dependencies = [(0, 1)];
    let values: Vec<f64> = all
        .iter()
        .map(|c| c.graham_ms(&[0, 1], &dependencies, Some(2)))
        .collect();
    for bound in sweep(&values) {
        let selected = match workload(
            entries.clone(),
            json!([{"query_indices": [0, 1], "max_latency_ms": bound}]),
            &dependencies,
            0,
        ) {
            Ok(workload) => planned(&workload, &with_cores(table.clone(), Some(2))).await,
            Err(error) => Err(error),
        };
        let bounds = Bounds {
            max_latency_ms: vec![None, None],
            groups: vec![(vec![0, 1], bound)],
            dependencies: dependencies.to_vec(),
            choice: vec![None, None],
            cpu_cores: Some(2),
            interval_ms: 10_000.0,
            ..Bounds::default()
        };
        assert_matches_oracle(
            &format!("rate 0.3 dependent: group bound {bound} ms"),
            selected,
            &bounds,
            &all,
        );
    }
}

// ---------------------------------------------------------------------------
// Per round
// ---------------------------------------------------------------------------

/// R1. Every round fits its interval: `W_round / P_eff <= interval`. With
/// scans of about 12 s of work per 10 s round, the plan for each core
/// count is the oracle's, and planning fails naming
/// `LatencyOverRepeatInterval` when no plan fits.
#[tokio::test]
async fn r1_every_round_fits_its_interval() {
    let table = table(40_000.0, 20_000_000.0, 3_333.0);
    let all = combinations(&[MAX, MIN], &cost_model_1(table.clone(), json!({}))).await;
    let core_counts = [1, 2, 3, 4, 8];
    let unconstrained = all
        .iter()
        .min_by(|a, b| a.cost_per_second.total_cmp(&b.cost_per_second))
        .unwrap();
    let bounds_for = |cores| Bounds {
        max_latency_ms: vec![None, None],
        choice: vec![None, None],
        cpu_cores: Some(cores),
        interval_ms: 10_000.0,
        ..Bounds::default()
    };
    assert!(
        core_counts.iter().any(|&cores| bounds_for(cores)
            .cheapest(&all)
            .map(|c| c.on_chain.clone())
            != Some(unconstrained.on_chain.clone())),
        "instance: the round bound must bind for some core count ({all:?})"
    );
    let workload = workload(
        vec![every(MAX, 10_000, None), every(MIN, 10_000, None)],
        json!([]),
        &[],
        0,
    )
    .unwrap();
    for cores in core_counts {
        assert_matches_oracle(
            &format!("{cores} cores"),
            planned(&workload, &with_cores(table.clone(), Some(cores))).await,
            &bounds_for(cores),
            &all,
        );
    }
}

/// R2. Clocks that tick together: q0 every 10 s and q1 every 20 s (both
/// at phase 0) each fit alone on 2 cores, but at the ticks where both run
/// (every 20 s) their work adds within the shorter interval, 10 s. The
/// plan for each core count is the oracle's (each clock, and both at
/// their coinciding tick), or an error naming `LatencyOverRepeatInterval`.
#[tokio::test]
async fn r2_coinciding_ticks_add_their_rounds_work() {
    let table = table(40_000.0, 20_000_000.0, 3_333.0);
    let entries = vec![every(MAX, 10_000, None), every(MIN, 20_000, None)];
    let all = combinations_of(
        entries.clone(),
        &[MAX, MIN],
        &cost_model_1(table.clone(), json!({})),
    )
    .await;
    let bounds_for = |cores| Bounds {
        max_latency_ms: vec![None, None],
        choice: vec![None, None],
        cpu_cores: Some(cores),
        intervals_ms: vec![10_000.0, 20_000.0],
        ..Bounds::default()
    };
    let separately = |cores: u32| {
        let b = bounds_for(cores);
        all.iter()
            .filter(|c| {
                c.effective_cores(Some(cores)).is_some_and(|p| {
                    p > 0.0
                        && Bounds::within(c.work_ms(&[0]) / p, 10_000.0)
                        && Bounds::within(c.work_ms(&[1]) / p, 20_000.0)
                })
            })
            .min_by(|a, b| a.cost_per_second.total_cmp(&b.cost_per_second))
            .map(|c| c.on_chain.clone())
            != b.cheapest(&all).map(|c| c.on_chain.clone())
    };
    assert!(
        [1, 2, 3, 4].iter().any(|&cores| separately(cores)),
        "instance: the coinciding tick must change the oracle for some core count ({all:?})"
    );
    let workload = workload(entries, json!([]), &[], 0).unwrap();
    for cores in [1, 2, 3, 4] {
        assert_matches_oracle(
            &format!("{cores} cores"),
            planned(&workload, &with_cores(table.clone(), Some(cores))).await,
            &bounds_for(cores),
            &all,
        );
    }
}

/// P1. An operator the data plane splits over threads finishes its
/// query-time work `speedup` times faster than its CPU time: the scan's
/// 30 ms read at speedup 4 takes 7.5 ms, so a 10 ms bound the scan missed
/// is met by it, at the same cost; its CPU still counts in full in a
/// group's work, CP + W = 7.8 + 30.3 ms on one core.
#[tokio::test]
async fn p1_a_parallel_operator_is_faster_not_cheaper() {
    let with_speedup = |cpu_cores: Option<u32>| {
        let mut settings = with_cores(table(100.0, 1_000_000.0, 0.0), cpu_cores);
        settings["measured_operation_costs"]["query_time_speedups"] =
            json!([{"operator": "TimeRange", "speedup": 4.0}]);
        settings
    };
    let (_, all) = single_max().await;
    let scan = &all[0];
    let workload_of = |max: Option<f64>, groups: Value| {
        workload(vec![every(MAX, 10_000, max)], groups, &[], 0).unwrap()
    };
    let selected = planned(&workload_of(Some(10.0), json!([])), &with_speedup(None))
        .await
        .unwrap();
    assert!(!selected.query_reads_a_view(0), "the scan meets 10 ms");
    assert!(exceeded_of(&selected).is_empty());
    let latency = scan.latency_ms[0] - 30.0 + 30.0 / 4.0;
    assert!((selected.query_ms(0, "query_execution_ms") - latency).abs() < 1e-6);
    let cost = selected.report["cost_per_second"].as_f64().unwrap();
    assert!((cost - scan.cost_per_second).abs() <= 1e-9 * cost);
    // The scan forced, over a group bound: its CPU is not divided.
    let group = json!([{"query_indices": [0], "max_latency_ms": 1.0}]);
    let forced = planned_with(
        &workload_of(None, group),
        &with_speedup(Some(1)),
        &forcing(&["max"], &[false]),
    )
    .await
    .unwrap();
    let marked = exceeded_of(&forced);
    assert_eq!(marked[0].0, Target::Group(0));
    let graham = latency + scan.latency_ms[0];
    assert!((marked[0].2 - graham).abs() < 1e-6, "{marked:?} {graham}");
}

// ---------------------------------------------------------------------------
// Best effort: targets that cannot all be met
// ---------------------------------------------------------------------------

/// The conflict instance: both scans share one 30 ms read, and a chain
/// answers in about 25 ms (each merged state dear), so a query is faster
/// on its chain but the two together are faster on the shared scan.
async fn conflict() -> (Vec<Value>, Vec<Combination>) {
    let mut table = table(100.0, 1_000_000.0, 0.0);
    for entry in &mut table {
        if entry["operator"] == "SummaryMerge" {
            entry["ns_per_unit"] = json!(720.0);
        }
        // Distinct costs for q0's and q1's chains.
        if entry["operator"] == "SummaryTumblingWindowChain"
            && entry["phase"] == "ingestion_time"
            && entry["exact"] == "Min"
        {
            entry["ns_per_state_emitted"] = json!(1_100_000.0);
        }
    }
    let all = combinations(&[MAX, MIN], &cost_model_1(table.clone(), json!({}))).await;
    (table, all)
}

/// Bounds of the conflict instance: q0's and the group's, on one core.
fn conflict_bounds(q0: Option<f64>, group: f64) -> Bounds {
    Bounds {
        max_latency_ms: vec![q0, None],
        groups: vec![(vec![0, 1], group)],
        choice: vec![None, None],
        cpu_cores: Some(1),
        interval_ms: 10_000.0,
        ..Bounds::default()
    }
}

async fn plan_conflict(table: &[Value], bounds: &Bounds) -> Result<Planned, String> {
    let workload = workload(
        vec![
            every(MAX, 10_000, bounds.max_latency_ms[0]),
            every(MIN, 10_000, None),
        ],
        json!([{"query_indices": [0, 1], "max_latency_ms": bounds.groups[0].1}]),
        &[],
        0,
    )
    .unwrap();
    planned(&workload, &with_cores(table.to_vec(), Some(1))).await
}

/// The least value of `target` over `all`.
fn least(bounds: &Bounds, target: Target, all: &[Combination]) -> f64 {
    all.iter()
        .map(|c| bounds.value(target, c))
        .fold(f64::INFINITY, f64::min)
}

/// B1. An unmeetable bound loosens no other: q0's is half its least, q1's
/// is met only on its chain; both read chains and only q0 is marked.
#[tokio::test]
async fn b1_an_unmeetable_bound_loosens_no_other() {
    let (table, all) = max_and_min(1_000_000.0, 3_333.0).await;
    let (scans, chains) = (&all[0], &all[3]);
    let bounds = Bounds {
        max_latency_ms: vec![
            Some(chains.latency_ms[0] * 0.5),
            Some((chains.latency_ms[1] + scans.latency_ms[1]) / 2.0),
        ],
        choice: vec![None, None],
        interval_ms: 10_000.0,
        ..Bounds::default()
    };
    let workload = workload(
        vec![
            every(MAX, 10_000, bounds.max_latency_ms[0]),
            every(MIN, 10_000, bounds.max_latency_ms[1]),
        ],
        json!([]),
        &[],
        0,
    )
    .unwrap();
    let selected = planned(&workload, &cost_model_1(table, json!({}))).await;
    assert_eq!(bounds.best_effort(&all).unwrap().on_chain, [true, true]);
    assert_eq!(bounds.exceeded(chains).len(), 1);
    assert_matches_oracle("one unmeetable", selected, &bounds, &all);
}

/// B2. Two targets each meetable alone, not together: q0's needs its
/// chain, the group's the shared scan. The plan has the least relative
/// excess, whichever side that falls on as q0's bound tightens.
#[tokio::test]
async fn b2_a_joint_conflict_takes_the_least_relative_excess() {
    let (table, all) = conflict().await;
    let (scan, chain) = (all[0].latency_ms[0], all[1].latency_ms[0]);
    let group = {
        let of = |c: &Combination| conflict_bounds(None, 1.0).value(Target::Group(0), c);
        let others = all[1..].iter().map(of).fold(f64::INFINITY, f64::min);
        assert!(of(&all[0]) < others, "instance: the shared scan ({all:?})");
        of(&all[0]) * 0.9 + others * 0.1
    };
    let mut chosen = BTreeSet::new();
    for share in [0.02, 0.98] {
        let q0 = chain + share * (scan - chain);
        let bounds = conflict_bounds(Some(q0), group);
        assert!(bounds.cheapest(&all).is_none(), "instance: a conflict");
        for (target, bound) in bounds.targets() {
            assert!(least(&bounds, target, &all) < bound, "instance: {target:?}");
        }
        chosen.insert(bounds.best_effort(&all).unwrap().on_chain.clone());
        let selected = plan_conflict(&table, &bounds).await;
        assert_matches_oracle(&format!("q0 within {q0} ms"), selected, &bounds, &all);
    }
    assert_eq!(chosen.len(), 2, "instance: both sides are taken ({all:?})");
}

/// B3. The order the queries are listed in does not matter: B2 with `min`
/// first selects the same plan and marks the same targets.
#[tokio::test]
async fn b3_the_query_order_does_not_matter() {
    let (table, all) = conflict().await;
    let (scan, chain) = (all[0].latency_ms[0], all[1].latency_ms[0]);
    let group = conflict_bounds(None, 1.0).value(Target::Group(0), &all[0]) * 1.01;
    for share in [0.02, 0.98] {
        let q0 = chain + share * (scan - chain);
        let bounds = conflict_bounds(Some(q0), group);
        let forward = plan_conflict(&table, &bounds).await.unwrap();
        let reversed = workload(
            vec![every(MIN, 10_000, None), every(MAX, 10_000, Some(q0))],
            json!([{"query_indices": [1, 0], "max_latency_ms": group}]),
            &[],
            0,
        )
        .unwrap();
        let backward = planned(&reversed, &with_cores(table.clone(), Some(1)))
            .await
            .unwrap();
        let mut reads = on_chain_of(&backward, 2);
        reads.reverse();
        assert_eq!(on_chain_of(&forward, 2), reads, "q0 within {q0} ms");
        let marks = |planned: &Planned, max: usize| -> Vec<(bool, f64)> {
            exceeded_of(planned)
                .into_iter()
                .map(|(target, bound, _)| (target == Target::Query(max), bound))
                .collect()
        };
        assert_eq!(marks(&forward, 0), marks(&backward, 1), "q0 within {q0} ms");
        assert!(!marks(&forward, 0).is_empty());
    }
}

/// B4. Rounds are not best effort: where no plan fits the interval, an
/// unmeetable latency bound beside them does not turn the error into a
/// plan.
#[tokio::test]
async fn b4_rounds_that_cannot_fit_stay_an_error() {
    let table = table(40_000.0, 20_000_000.0, 3_333.0);
    let workload = workload(
        vec![every(MAX, 10_000, Some(1e-3)), every(MIN, 10_000, None)],
        json!([]),
        &[],
        0,
    )
    .unwrap();
    let error = planned(&workload, &with_cores(table, Some(1)))
        .await
        .err()
        .expect("12 s of work does not fit 10 s on one core");
    assert!(error.contains("LatencyOverRepeatInterval"), "{error}");
}

/// B5. A meetable target holds even against an unmeetable one's relaxed
/// bound: the group's least is the shared scan, q0's bound needs its
/// chain, so q0 reads its chain and only the group is marked. One total of
/// excesses would take the shared scan and miss both.
#[tokio::test]
async fn b5_a_meetable_target_holds_against_an_unmeetable_one() {
    let (table, all) = conflict().await;
    let (scan, chain) = (all[0].latency_ms[0], all[1].latency_ms[0]);
    let least_group = conflict_bounds(None, 1.0).value(Target::Group(0), &all[0]);
    let q0 = chain + 0.98 * (scan - chain);
    let bounds = conflict_bounds(Some(q0), least_group * 0.5);
    let expected = bounds.best_effort(&all).unwrap();
    assert!(expected.on_chain[0], "instance: q0 on its chain");
    let total = |c: &Combination| {
        bounds.excess(Target::Query(0), q0, c) + bounds.excess(Target::Group(0), least_group, c)
    };
    assert!(
        total(&all[0]) < total(expected),
        "instance: one total would take the shared scan ({all:?})"
    );
    let selected = plan_conflict(&table, &bounds).await;
    assert_matches_oracle("group unmeetable", selected, &bounds, &all);
}

/// B6. The order when the limits conflict: the summed excess over the
/// meetable targets, then over the unmeetable ones, then cost. Over a grid
/// of q0's, q1's and the group's bounds every plan is the oracle's, at the
/// oracle's cost; the grid holds cases that would be planned otherwise with
/// the unmeetable targets first, and with the cost before them.
#[tokio::test]
async fn b6_excesses_come_before_cost_and_the_meetable_ones_first() {
    let (table, all) = conflict().await;
    let (scans, chains) = (&all[0], &all[3]);
    let between = |q: usize, share: f64| {
        chains.latency_ms[q] + share * (scans.latency_ms[q] - chains.latency_ms[q])
    };
    let least_group = least(&conflict_bounds(None, 1.0), Target::Group(0), &all);
    let (mut meetable_first, mut cost_last) = (0, 0);
    for q0 in [0.5 * chains.latency_ms[0], between(0, 0.1), between(0, 0.9)] {
        for q1 in [0.5 * chains.latency_ms[1], between(1, 0.1), between(1, 0.9)] {
            for group in [0.5 * least_group, 1.01 * least_group] {
                let bounds = Bounds {
                    max_latency_ms: vec![Some(q0), Some(q1)],
                    ..conflict_bounds(None, group)
                };
                // Per combination: its excess over the meetable targets and
                // over the unmeetable ones, and its cost.
                let sums: Vec<(f64, f64, f64)> = all
                    .iter()
                    .map(|c| {
                        let mut sums = (0.0, 0.0, c.cost_per_second);
                        for (target, bound) in bounds.targets() {
                            let least = least(&bounds, target, &all);
                            match Bounds::within(least, bound) {
                                true => sums.0 += bounds.excess(target, bound, c),
                                false => sums.1 += bounds.excess(target, least, c),
                            }
                        }
                        sums
                    })
                    .collect();
                let expected = bounds.best_effort(&all).unwrap();
                let at = all
                    .iter()
                    .position(|c| c.on_chain == expected.on_chain)
                    .unwrap();
                let (meetable, unmeetable, cost) = sums[at];
                if meetable.max(unmeetable) > 1e-3 {
                    meetable_first += usize::from(sums.iter().any(|s| s.1 < unmeetable - 1e-3));
                    cost_last += usize::from(sums.iter().any(|s| {
                        (s.0 - meetable).abs() < 1e-9 && s.1 > unmeetable + 1e-3 && s.2 < cost
                    }));
                }
                let workload = workload(
                    vec![every(MAX, 10_000, Some(q0)), every(MIN, 10_000, Some(q1))],
                    json!([{"query_indices": [0, 1], "max_latency_ms": group}]),
                    &[],
                    0,
                )
                .unwrap();
                let selected = planned(&workload, &with_cores(table.clone(), Some(1))).await;
                let planned_cost = selected
                    .as_ref()
                    .map(|planned| planned.report["cost_per_second"].as_f64().unwrap());
                let label = format!("q0 {q0}, q1 {q1}, group {group}: {sums:?}");
                assert!(
                    (planned_cost.unwrap() - cost).abs() <= 1e-9 * cost,
                    "{label}"
                );
                assert_matches_oracle(&label, selected, &bounds, &all);
            }
        }
    }
    assert!(meetable_first > 0, "instance: the meetable targets decide");
    assert!(cost_last > 0, "instance: the unmeetable targets decide");
}

// ---------------------------------------------------------------------------
// Memory and disk capacity
// ---------------------------------------------------------------------------

/// [`cost_model_1`] on a deployment of `memory` and `disk` bytes (the
/// inputs this work adds), or without a field.
fn within_capacity(table: Vec<Value>, memory: Option<u64>, disk: Option<u64>) -> Value {
    let mut execution = json!({});
    for (field, bytes) in [
        ("memory_capacity_bytes", memory),
        ("disk_capacity_bytes", disk),
    ] {
        if let Some(bytes) = bytes {
            execution[field] = json!(bytes);
        }
    }
    cost_model_1(table, execution)
}

/// The predicted peak memory of `planned`, bytes.
fn peak_of(planned: &Planned) -> u64 {
    planned.report["predicted_usage"]["peak_memory_bytes"]
        .as_u64()
        .unwrap()
}

fn cost_of(planned: &Planned) -> f64 {
    planned.report["cost_per_second"].as_f64().unwrap()
}

/// `max` and `min` every 10 s without a bound, chains dear.
fn max_min_workload() -> (Vec<Value>, asap_planner::PlanningWorkload) {
    let entries = vec![every(MAX, 10_000, None), every(MIN, 10_000, None)];
    (
        table(100.0, 1_000_000.0, 3_333.0),
        workload(entries, json!([]), &[], 0).unwrap(),
    )
}

/// M1. A capacity the plan is far below changes nothing: the plan and the
/// report of a deployment without one.
#[tokio::test]
async fn m1_a_capacity_no_plan_reaches_changes_nothing() {
    let (table, workload) = max_min_workload();
    let free = planned(&workload, &within_capacity(table.clone(), None, None))
        .await
        .unwrap();
    let ample = Some(1_000_000_000_000_000);
    let within = planned(&workload, &within_capacity(table, ample, ample))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        serde_json::to_value(&within.plan).unwrap(),
        serde_json::to_value(&free.plan).unwrap()
    );
    assert_eq!(within.report, free.report);
}

/// M2. The cheapest plan (both queries on one shared scan) peaks at
/// 9,657,032 bytes. It is selected with exactly that much memory as the
/// capacity. With one byte less, and again with one byte less than each plan
/// then selected, the plan fits, costs no less than the one before, and no
/// more than any combination of scans and chains that fits.
#[tokio::test]
async fn m2_the_cheapest_plan_that_fits_is_selected() {
    let (table, workload) = max_min_workload();
    let free = planned(&workload, &within_capacity(table.clone(), None, None))
        .await
        .unwrap();
    let just = within_capacity(table.clone(), Some(peak_of(&free)), None);
    let just_fits = planned(&workload, &just)
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(just_fits.report, free.report);
    let mut combinations = Vec::new();
    for on_chain in [[false, false], [true, false], [false, true], [true, true]] {
        let forced = planned_with(
            &workload,
            &within_capacity(table.clone(), None, None),
            &forcing(&["max", "min"], &on_chain),
        )
        .await
        .unwrap();
        combinations.push((peak_of(&forced), cost_of(&forced)));
    }
    let (mut peak, mut cost) = (peak_of(&free), cost_of(&free));
    for _ in 0..2 {
        let capacity = peak - 1;
        let over = within_capacity(table.clone(), Some(capacity), None);
        let smaller = planned(&workload, &over).await.unwrap();
        assert!(peak_of(&smaller) <= capacity, "{}", peak_of(&smaller));
        assert!(cost_of(&smaller) >= cost * (1.0 - 1e-9));
        for &(_, other) in combinations.iter().filter(|(peak, _)| *peak <= capacity) {
            assert!(
                cost_of(&smaller) <= other * (1.0 + 1e-9),
                "{} {combinations:?}",
                cost_of(&smaller)
            );
        }
        (peak, cost) = (peak_of(&smaller), cost_of(&smaller));
    }
}

/// M3. A target's least latency is that of the plans that fit. `max` within
/// 15 ms is met by its chain alone. With the chain's peak as the capacity it
/// is; with one byte less the scan is the fastest that fits, and the target
/// is marked at the scan's 30.3 ms.
#[tokio::test]
async fn m3_a_least_latency_is_one_a_plan_that_fits_reaches() {
    let table = table(100.0, 1_000_000.0, 3_333.0);
    let workload = workload(vec![every(MAX, 10_000, Some(15.0))], json!([]), &[], 0).unwrap();
    let chain = planned(&workload, &within_capacity(table.clone(), None, None))
        .await
        .unwrap();
    assert_eq!(on_chain_of(&chain, 1), [true], "instance");
    let peak = peak_of(&chain);
    let fits = planned(&workload, &within_capacity(table.clone(), Some(peak), None))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(on_chain_of(&fits, 1), [true]);
    assert!(exceeded_of(&fits).is_empty());
    let over = within_capacity(table, Some(peak - 1), None);
    let slower = planned(&workload, &over).await.unwrap();
    assert!(peak_of(&slower) < peak);
    assert_eq!(on_chain_of(&slower, 1), [false]);
    let marked = exceeded_of(&slower);
    assert_eq!(marked.len(), 1, "{marked:?}");
    assert!((marked[0].2 - 30.3).abs() < 0.01, "{marked:?}");
}

/// M4. Where no plan fits, planning fails and names the resource and the
/// capacity; an unmeetable latency target beside it does not turn the error
/// into a plan.
#[tokio::test]
async fn m4_no_plan_that_fits_is_an_error() {
    let table = table(100.0, 1_000_000.0, 3_333.0);
    for bound in [None, Some(1e-3)] {
        let workload = workload(vec![every(MAX, 10_000, bound)], json!([]), &[], 0).unwrap();
        let error = planned(&workload, &within_capacity(table.clone(), Some(1), None))
            .await
            .err()
            .expect("no plan fits one byte");
        assert!(error.contains("OverClusterCapacity"), "{error}");
        assert!(error.contains("memory capacity of 1 byte"), "{error}");
    }
}

/// M5. Disk is bounded alike: the scans read 9,600,000 bytes of raw rows
/// kept on disk, the two chains none. With one byte less than the rows take,
/// and raw rows not kept in memory either, both queries read chains, at
/// about twice the cost.
#[tokio::test]
async fn m5_disk_is_bounded_alike() {
    let (table, workload) = max_min_workload();
    let mut excluded = single_level();
    excluded.push(json!({"operator": "Scan", "timing": "ingestion_time",
                         "kept_across_evaluations": true}));
    let capabilities = DeploymentCapabilities {
        raw_data_retained: true,
        excluded_candidates: serde_json::from_value(Value::Array(excluded)).unwrap(),
        ..Default::default()
    };
    let disk_of = |planned: &Planned| {
        planned.report["predicted_usage"]["disk_bytes"]
            .as_u64()
            .unwrap()
    };
    let without = within_capacity(table.clone(), None, None);
    let free = planned_with(&workload, &without, &capabilities)
        .await
        .unwrap();
    let disk = disk_of(&free);
    assert!(disk > 0, "instance: the scans keep raw rows on disk");
    let just = within_capacity(table.clone(), None, Some(disk));
    let just_fits = planned_with(&workload, &just, &capabilities)
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(just_fits.report, free.report);
    let over = within_capacity(table, None, Some(disk - 1));
    let chains = planned_with(&workload, &over, &capabilities).await.unwrap();
    assert_eq!(on_chain_of(&chains, 2), [true, true]);
    assert_eq!(disk_of(&chains), 0);
}

// ---------------------------------------------------------------------------
// Regressions
// ---------------------------------------------------------------------------

/// X1. Without latency bounds and without the core count, cost model 1's
/// plan is the oracle's cheapest combination (the bounds' rows add
/// nothing when there are none).
#[tokio::test]
async fn x1_without_bounds_the_plan_is_the_cheapest() {
    let (table, all) = max_and_min(1_000_000.0, 3_333.0).await;
    let workload = workload(
        vec![every(MAX, 10_000, None), every(MIN, 10_000, None)],
        json!([]),
        &[],
        0,
    )
    .unwrap();
    let selected = planned(&workload, &cost_model_1(table, json!({})))
        .await
        .unwrap();
    let cheapest = all
        .iter()
        .min_by(|a, b| a.cost_per_second.total_cmp(&b.cost_per_second))
        .unwrap();
    assert_eq!(on_chain_of(&selected, 2), cheapest.on_chain);
}

/// X2. A dependency that names a query the workload does not have, or a
/// query depending on itself, is refused when the workload is validated.
#[tokio::test]
async fn x2_bad_dependencies_are_refused() {
    for dependencies in [vec![(0, 2)], vec![(1, 1)], vec![(0, 1), (1, 0)]] {
        let workload = workload(
            vec![every(MAX, 10_000, None), every(MIN, 10_000, None)],
            json!([]),
            &dependencies,
            0,
        )
        .expect("the field loads");
        assert!(
            workload.validate().is_err(),
            "{dependencies:?} must be refused"
        );
    }
}

/// X8. Equal queries share a plan only where their latency targets allow
/// it: the same query every 10 s without a bound and every 20 s in a group
/// within 15 ms. An exact aggregate takes 30 ms; a summary built at query
/// time costs 1.5 times as much and takes 11.3 ms. Only the second query
/// needs it: 5.25 cost/s, and 6.75 were both to read it.
#[tokio::test]
async fn x8_equal_queries_with_different_bounds_may_differ() {
    let mut excluded = single_level();
    excluded.push(json!({"operator": "SummaryTumblingWindowChain"}));
    excluded.push(json!({"operator": "Scan", "timing": "ingestion_time"}));
    let capabilities = DeploymentCapabilities {
        raw_data_retained: true,
        excluded_candidates: serde_json::from_value(Value::Array(excluded)).unwrap(),
        ..Default::default()
    };
    let mut table = table(0.0, 1.0, 0.0);
    for entry in &mut table {
        if entry["phase"] == "query_time" && entry["operator"] == "Aggregate" {
            entry["ns_per_unit"] = json!(100.0);
        }
        if entry["phase"] == "query_time" && entry["operator"] == "SummaryAgg" {
            entry["ns_per_unit"] = json!(150.0);
        }
    }
    let mut settings = cost_model_1(table, json!({}));
    settings["measured_operation_costs"]["query_time_speedups"] =
        json!([{"operator": "SummaryAgg", "speedup": 4.0}]);
    let plan = |q0: Option<f64>, q1: Option<f64>| {
        let groups: Vec<Value> = [q0, q1]
            .iter()
            .enumerate()
            .filter_map(|(q, &ms)| Some(json!({"query_indices": [q], "max_latency_ms": ms?})))
            .collect();
        let workload = workload(
            vec![every(MAX, 10_000, None), every(MAX, 20_000, None)],
            Value::Array(groups),
            &[],
            0,
        )
        .unwrap();
        let (settings, capabilities) = (settings.clone(), capabilities.clone());
        async move {
            let selected = planned_with(&workload, &settings, &capabilities)
                .await
                .unwrap();
            let cost = selected.report["cost_per_second"].as_f64().unwrap();
            let ms = [0, 1].map(|q| selected.query_ms(q, "query_execution_ms"));
            (cost, ms)
        }
    };
    let both = plan(Some(15.0), Some(15.0)).await;
    let one = plan(None, Some(15.0)).await;
    assert!(one.1[1] <= 15.0 && one.1[0] > 15.0, "{one:?}");
    assert!(one.0 < both.0, "{one:?} {both:?}");
}

/// X5. A store's background cores are those of the rows its selected
/// readers read back. `min` reads 5 minutes of raw rows kept at ingestion
/// time (0.3 cores); `max` an hour earlier could read them too (65 minutes,
/// 3.9 cores) but is cheaper on its chain. The plan fits one core; counted
/// at the 65 minutes the store may have to keep, no plan would.
#[tokio::test]
async fn x5_a_store_counts_the_cores_of_the_retention_it_needs() {
    let mut workload = workload(
        vec![
            every(MIN, 10_000, None),
            every("max_over_time(m[5m] offset 1h)", 10_000, None),
        ],
        json!([]),
        &[],
        0,
    )
    .unwrap();
    // The 65 minutes of rows a store read by both would keep.
    let data = workload.data_workload.as_mut().unwrap();
    data.sources.get_mut("m").unwrap().rows_held = Some(86_400_000);
    let mut excluded = single_level();
    excluded.push(json!({"operator": "Scan", "timing": "query_time"}));
    excluded.push(json!({"summary_family": {"exact": "Min"}}));
    // Shifted rows kept at ingestion time would read the store whole.
    excluded.push(json!({"operator": "TimeShift", "timing": "ingestion_time"}));
    let capabilities = DeploymentCapabilities {
        raw_data_retained: true,
        excluded_candidates: serde_json::from_value(Value::Array(excluded)).unwrap(),
        ..Default::default()
    };
    // Reading the rows back costs nothing, so only their upkeep differs.
    let mut table = table(0.0, 1_000.0, 0.0);
    for entry in &mut table {
        if entry["operator"] == "Scan" && entry["phase"] == "ingestion_time" {
            entry["ns_per_unit"] = json!(1_000.0);
        }
    }
    let settings = with_cores(table, Some(1));
    let selected = planned_with(&workload, &settings, &capabilities)
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    let nodes = selected.report["predicted_usage"]["per_node"]
        .as_array()
        .unwrap();
    let store_cores: Vec<f64> = nodes
        .iter()
        .filter(|node| node["operator"] == "Scan" && node["cost_per_second"] != 0.0)
        .map(|node| node["cpu_core_seconds_per_second"].as_f64().unwrap())
        .collect();
    assert!(
        store_cores.len() == 1 && (store_cores[0] - 0.3).abs() < 1e-9,
        "{store_cores:?}"
    );
}

/// X7. Background cores slow a group's work, not its critical path. `max`
/// within 15 ms needs its chain, 0.1 of the one core; `min` alone in a group
/// scans in 60.3 ms, so the group takes 60.3 + 60.3 / 0.9 = 127.3 ms. A bound
/// 2 % above that keeps the scan (106.3 cost/s). Dividing the critical path
/// by the free cores too would count 134.0 ms and move `min` to its chain
/// (200.5).
#[tokio::test]
async fn x7_background_cores_do_not_slow_the_critical_path() {
    let (table, all) = max_and_min(1_000_000.0, 100.0).await;
    let expected = &all[1];
    let group = expected.graham_ms(&[1], &[], Some(1));
    assert!((127.0..128.0).contains(&group), "instance: {group} ms");
    let workload = workload(
        vec![every(MAX, 10_000, Some(15.0)), every(MIN, 10_000, None)],
        json!([{"query_indices": [1], "max_latency_ms": group * 1.02}]),
        &[],
        0,
    )
    .unwrap();
    let selected = planned(&workload, &with_cores(table, Some(1)))
        .await
        .unwrap();
    assert_eq!(on_chain_of(&selected, 2), [true, false]);
    assert!(exceeded_of(&selected).is_empty());
}

/// X9. The same input gives the same plan and report, also where the limits
/// conflict and the least excess is found to a tolerance, which the report
/// states.
#[tokio::test]
async fn x9_the_same_input_gives_the_same_plan() {
    let (table, all) = conflict().await;
    let (scan, chain) = (all[0].latency_ms[0], all[1].latency_ms[0]);
    let least_group = least(&conflict_bounds(None, 1.0), Target::Group(0), &all);
    let bounds = conflict_bounds(Some(chain + 0.5 * (scan - chain)), least_group * 1.01);
    assert!(bounds.cheapest(&all).is_none(), "instance: a conflict");
    let first = plan_conflict(&table, &bounds).await.unwrap();
    assert_eq!(first.report["least_latency_tolerance"], json!(1e-3));
    for _ in 0..3 {
        let again = plan_conflict(&table, &bounds).await.unwrap();
        assert_eq!(
            serde_json::to_value(&again.plan).unwrap(),
            serde_json::to_value(&first.plan).unwrap()
        );
        assert_eq!(again.report, first.report);
    }
}

/// X4. Latency targets keep the selection small: eight queries over ranges
/// of their own, each within a bound only its chain meets, and a group over
/// them no plan meets. Executions only one query may read add no variable
/// for its reads, so the last solve has fewer variables than the model
/// without targets (166 and 198; 240 with a variable per read), and the
/// solves stay few (6).
#[tokio::test]
async fn x4_targets_no_plan_meets_keep_the_model_small() {
    let (table, all) = conflict().await;
    let chain = (all[0].latency_ms[0] + 9.0 * all[1].latency_ms[0]) / 10.0;
    let solved = |bound: Option<f64>, group: Option<f64>| {
        let entries = (0..8)
            .map(|q| {
                let query = format!("max_over_time(m[{}m])", 5 + q);
                every(&query, 10_000, bound.map(|ms| ms * (5 + q) as f64 / 5.0))
            })
            .collect();
        let groups = match group {
            Some(ms) => json!([{"query_indices": [0, 1, 2, 3, 4, 5, 6, 7], "max_latency_ms": ms}]),
            None => json!([]),
        };
        let workload = workload(entries, groups, &[], 0).unwrap();
        let settings: CostInputs =
            serde_json::from_value(with_cores(table.clone(), Some(1))).unwrap();
        let capabilities = DeploymentCapabilities {
            raw_data_retained: true,
            excluded_candidates: serde_json::from_value(Value::Array(single_level())).unwrap(),
            ..Default::default()
        };
        let models = PlanningModels::builtin()
            .with_cost_inputs(&settings)
            .with_deployment_capabilities(&capabilities);
        let entries: Vec<_> = workload.query_workload.entries().collect();
        let data = workload.data_workload.clone().unwrap();
        let roots = lower_promql_roots(&workload).unwrap();
        let groups = &workload.query_workload.group_latency_bounds;
        let search = PlanSearchSettings::default();
        let run = run_planning(roots, &entries, groups, &data, models, search).unwrap();
        let (_, selection) = run.selection.expect("a plan is selected");
        (selection.milp_solve_count, selection.milp_variable_count)
    };
    let without = solved(None, None);
    let bounded = solved(Some(chain), Some(1.0));
    assert!(
        bounded.1 < without.1,
        "variables with the targets and without: {bounded:?}, {without:?}"
    );
    assert!(bounded.0 <= 8, "solves: {bounded:?}");
}

/// X3. Raw rows kept at ingestion time, read back 5 minutes by one query
/// and 1 h 5 min by another (an offset), and which a reader the plan does
/// not select (the shifted rows, kept at ingestion too) could read without
/// a bound: the store retains what the selected readers read, so the plan
/// installs.
#[tokio::test]
async fn x3_a_raw_store_retains_what_its_selected_readers_read() {
    let mut workload = workload(
        vec![
            every(MAX, 10_000, None),
            every("max_over_time(m[5m] offset 1h)", 10_000, None),
        ],
        json!([]),
        &[],
        0,
    )
    .unwrap();
    // A day of rows, which a store read without a bound is costed at.
    let data = workload.data_workload.as_mut().unwrap();
    data.sources.get_mut("m").unwrap().rows_held = Some(86_400_000);
    // Only raw rows kept at ingestion time.
    let capabilities = DeploymentCapabilities {
        raw_data_retained: true,
        excluded_candidates: serde_json::from_value(json!([
            {"operator": "Scan", "timing": "query_time"},
            {"operator": "SummaryTumblingWindowChain"},
            {"operator": "SummaryAgg"}
        ]))
        .unwrap(),
        ..Default::default()
    };
    // A shifted copy of them at ingestion time is possible but dear.
    let mut table = table(1.0, 1_000_000.0, 0.0);
    table.push(json!({"operator": "TimeShift", "phase": "ingestion_time", "ns_per_unit": 1e9}));
    let settings = cost_model_1(table, json!({}));
    let selected = planned_with(&workload, &settings, &capabilities)
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    let dag = serde_json::to_value(&selected.plan.dag).unwrap();
    let retained: Vec<u64> = dag["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|node| !node["payload"]["NonASAP"]["Scan"].is_null())
        .map(|node| node["retention_ms"].as_u64().unwrap())
        .collect();
    assert_eq!(retained, [3_900_000]);
}
