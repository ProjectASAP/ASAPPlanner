//! Distinct counts kept at ingestion time with HLL (test plan
//! `hll-distinct-ingest`, §2.4–2.6): Pass 1 offers HLL at every precision
//! 12..=18, Pass 2 keeps the least one whose measured per-value error meets
//! the target (the measured table `crates/accuracy/measured/hll_distinct.json`,
//! read as the deployment's evidence) and adds its tumbling-window chain,
//! Stage 2 offers the chain at ingestion time, and Stage 3 keeps it where it
//! is the cheapest of exact raw, query-time HLL and the chain. Targets are
//! per value (`accuracy_scope: per_value`): the table records failure
//! probabilities down to 3 / trials, not the δ a whole-result target splits
//! over 10,000 hosts.
//!
//! The memo checks read the stages' text (`planning_stages_text`, the
//! output `asap_planner --format text` prints), one memo group's block at a
//! time, so each expectation reads as the plan does.
use asap_cost::{plan_cost, CostInputs};
use asap_planner::{DeploymentCapabilities, MeasuredSketchAccuracy, PlanningModels};
use asap_planner_cli::planning_stages::{
    lower_promql_roots, lower_sql_roots, run_stages_until, sql_catalog, RunUntil,
};
use asap_planner_cli::planning_stages_text::planning_stages_text;
use asap_types::workload::PlanningWorkload;
use serde_json::{json, Value};

/// `flows(ts, host, value)` and `auth(ts, host, user, value)`.
fn tables() -> Vec<String> {
    vec![
        json!({"name": "flows", "time_index": 0, "columns": [
            {"name": "ts", "type": "timestamp"},
            {"name": "host", "type": "utf8"},
            {"name": "value", "type": "float64"},
        ]})
        .to_string(),
        json!({"name": "auth", "time_index": 0, "columns": [
            {"name": "ts", "type": "timestamp"},
            {"name": "host", "type": "utf8"},
            {"name": "user", "type": "utf8"},
            {"name": "value", "type": "float64"},
        ]})
        .to_string(),
    ]
}

/// The E6 drill facts at x1 (`E6/configs/drill.x1/data.json`): `flows`
/// 20,000 rows/s over 10,000 hosts, `auth` 10,000 rows/s over 10,000 hosts
/// and 100,000 users, at most 100,000 distinct values per evaluation.
fn e6_x1_sources() -> Value {
    json!({
        "flows": {"series_count": 10000, "sample_interval": 500,
            "distinct_values_per_label": {"host": 10000}, "rows_held": 72000000,
            "column_signs": {"value": "non_negative"}, "max_distinct_per_evaluation": 100000},
        "auth": {"series_count": 100000, "sample_interval": 10000,
            "distinct_values_per_label": {"host": 10000, "user": 100000}, "rows_held": 6000000,
            "column_signs": {"value": "non_negative"}, "max_distinct_per_evaluation": 100000},
    })
}

/// HLL's measured per-value accuracy at precisions 12..=18.
fn measured_hll() -> &'static MeasuredSketchAccuracy {
    static TABLE: std::sync::LazyLock<MeasuredSketchAccuracy> = std::sync::LazyLock::new(|| {
        MeasuredSketchAccuracy::from_json(include_str!("../../accuracy/measured/hll_distinct.json"))
            .unwrap()
    });
    &TABLE
}

/// Each value within the error at the failure probability, separately.
const PER_VALUE: &str = "per_value";
/// The whole result within the error at the failure probability (the
/// default scope): the failure probability is split over the values.
const WHOLE_RESULT: &str = "whole_result";

/// A workload of `queries` (text, interval in ms) in `language`, each at
/// relative error `max_error` and failure probability `delta` over `scope`.
fn workload(
    language: Value,
    queries: &[(&str, u64)],
    (max_error, delta, scope): (f64, f64, &str),
    rows_per_second: f64,
    sources: Value,
) -> PlanningWorkload {
    let workload: PlanningWorkload = serde_json::from_value(json!({
        "query_workload": {
            "language": language,
            "repeating_queries": queries.iter().map(|(query, interval)| json!({
                "query": query,
                "demand": {"fixed_interval_at": {"interval": interval, "evaluation_phase": 0}},
                "requirements": {"accuracy": {"max_error": max_error, "failure_probability": delta,
                    "accuracy_scope": scope}},
                "predictability": {"predictable": {"known_at": null}},
            })).collect::<Vec<_>>(),
        },
        "data_workload": {
            "arrival": {"ingesting": {"rows_per_second": rows_per_second, "max_out_of_order_ms": 2000}},
            "sources": sources,
        },
    }))
    .unwrap();
    workload.validate().unwrap();
    workload
}

fn sql() -> Value {
    json!({"sql": "datafusion_sql"})
}

/// W1: the drill's q1 without its ranking, every 10 s, rel 0.05 δ 0.05 per
/// value, E6 x1.
const W1: &str = "SELECT host, count(DISTINCT value) AS c FROM flows \
                  WHERE ts > now() - INTERVAL '1 hour' GROUP BY host";

fn w1() -> PlanningWorkload {
    w1_over(PER_VALUE)
}

fn w1_over(scope: &str) -> PlanningWorkload {
    workload(
        sql(),
        &[(W1, 10_000)],
        (0.05, 0.05, scope),
        30_000.0,
        e6_x1_sources(),
    )
}

/// The stages' text for `workload` up to `until`, raw data retained, with
/// HLL's measured accuracy.
fn stages_text(workload: &PlanningWorkload, until: RunUntil) -> String {
    stages_text_with(
        workload,
        until,
        &DeploymentCapabilities::default(),
        measured_hll(),
    )
}

fn stages_text_with(
    workload: &PlanningWorkload,
    until: RunUntil,
    capabilities: &DeploymentCapabilities,
    evidence: &dyn asap_accuracy::AccuracyEvidence,
) -> String {
    let roots = match &workload.query_workload.language {
        language if serde_json::to_value(language).unwrap() == json!("promql") => {
            lower_promql_roots(workload).unwrap()
        }
        _ => lower_sql_roots(workload, &sql_catalog(&tables()).unwrap().0).unwrap(),
    };
    let entries: Vec<_> = workload.query_workload.entries().collect();
    let data = workload.data_workload.clone().unwrap_or_default();
    let models = PlanningModels::builtin()
        .with_evidence(evidence)
        .with_deployment_capabilities(capabilities);
    let run = run_stages_until(roots, &entries, &data, models, Default::default(), until).unwrap();
    planning_stages_text(&run, None, None, false)
}

/// The section of `text` whose title starts with `title`.
fn section<'a>(text: &'a str, title: &str) -> &'a str {
    let start = text
        .find(&format!("==================== {title}"))
        .unwrap_or_else(|| panic!("no section {title}:\n{text}"));
    let rest = &text[start + 1..];
    let end = rest
        .find("\n====================")
        .map_or(rest.len(), |end| end + 1);
    &rest[..end]
}

const PASS1: &str = "Stage 1 Pass 1 output";
const PASS2: &str = "Stage 1 Pass 2 output";
const STAGE2: &str = "Stage 2 output";

/// Each memo group block (`G<n>:` header line and its indented lines) of a
/// memo section whose header line contains `header`.
fn group_blocks<'a>(memo_section: &'a str, header: &str) -> Vec<&'a str> {
    let starts: Vec<usize> = memo_section
        .match_indices("\nG")
        .map(|(i, _)| i + 1)
        .filter(|&i| {
            memo_section[i + 1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
        })
        .collect();
    starts
        .iter()
        .enumerate()
        .map(|(n, &start)| {
            let end = starts.get(n + 1).copied().unwrap_or_else(|| {
                memo_section[start..]
                    .find("\nquery_roots")
                    .map_or(memo_section.len(), |e| start + e + 1)
            });
            &memo_section[start..end]
        })
        .filter(|block| {
            block
                .lines()
                .next()
                .is_some_and(|line| line.contains(header))
        })
        .collect()
}

/// The only memo group block of `memo_section` whose header contains `header`.
fn group_block<'a>(memo_section: &'a str, header: &str) -> &'a str {
    let blocks = group_blocks(memo_section, header);
    assert_eq!(blocks.len(), 1, "groups with {header:?}:\n{memo_section}");
    blocks[0]
}

/// `p*` for W1 (rel 0.05, δ 0.05 per value): the least listed precision
/// whose measured error at δ 0.05 is at most 0.05 in
/// `accuracy/measured/hll_distinct.json`.
const W1_PRECISION: u8 = 13;

fn hll_theta(precision: u8) -> String {
    format!("θ=Hll(precision={precision})")
}

// ---------------------------------------------------------------------------
// §2.4 Pass 1 / Pass 2 candidates
// ---------------------------------------------------------------------------

/// Pass 1 offers HLL for `count(DISTINCT value)` at every listed precision
/// 12..=18 (7 θ); KMV's θ are unchanged. Today: 4 θ {13, 15, 17, 18}.
#[test]
fn count_distinct_offers_hll_at_every_listed_precision() {
    let text = stages_text(&w1(), RunUntil::Pass1);
    let pass1 = section(&text, PASS1);
    let hll = group_block(pass1, "SummaryAgg HLL");
    assert!(
        hll.contains("θ: precision ∈ {12..18} (7 values)") && hll.contains("7 candidates"),
        "{hll}"
    );
    let kmv = group_block(pass1, "SummaryAgg KMV");
    assert!(kmv.contains("θ: k ∈ {1118, 4323, 26656, 106263}"), "{kmv}");
}

/// H5: in W1's `SummaryAgg HLL` group Pass 2 keeps exactly one Pass 1 θ,
/// p*, and prunes the others for accuracy or as above the reader's
/// threshold, never for want of a guarantee. Without the table: all pruned.
#[test]
fn pass2_keeps_least_measured_hll() {
    let text = stages_text(&w1(), RunUntil::Pass2);
    let pass2 = section(&text, PASS2);
    let hll = group_block(pass2, "SummaryAgg HLL");
    assert!(hll.contains("7 candidates: 6 pruned"), "{hll}");
    assert!(hll.contains("1 kept"), "{hll}");
    assert!(!hll.contains("NoGuarantee"), "{hll}");
    let kept_pass1: Vec<&str> = hll
        .lines()
        .filter(|line| line.contains("Pass1") && line.contains("SummaryAgg HLL <-"))
        .filter(|line| !line.contains("pruned") && line.contains("θ="))
        .collect();
    assert_eq!(kept_pass1.len(), 1, "{hll}");
    assert!(kept_pass1[0].contains(&hll_theta(W1_PRECISION)), "{hll}");
}

/// Without the measured table W1's HLL has no guarantee with a known
/// failure probability (no small distinct bound), so Pass 2 keeps none of
/// its θ.
#[test]
fn pass2_prunes_hll_without_a_measured_table() {
    let text = stages_text_with(
        &w1(),
        RunUntil::Pass2,
        &DeploymentCapabilities::default(),
        &asap_accuracy::NoMeasuredGuarantees,
    );
    let hll = group_block(section(&text, PASS2), "SummaryAgg HLL");
    assert!(hll.contains("7 candidates: 7 pruned"), "{hll}");
    assert!(hll.contains("0 kept"), "{hll}");
}

/// H1: Pass 2 adds W1's HLL pane chain at p*: the 10 s tumbling-window
/// chain, its 60 s / 300 s / 900 s levels and a 1 h `TimeRangeCover`, and the
/// `SummaryEstimate "Cardinality"` over HLL keeps a ✓ edge. Today: only KMV
/// chains.
#[test]
fn pass2_adds_hll_pane_chain() {
    let text = stages_text(&w1(), RunUntil::Pass2);
    let pass2 = section(&text, PASS2);
    let theta = hll_theta(W1_PRECISION);
    for width in [10_000, 60_000, 300_000, 900_000] {
        let chain = group_block(
            pass2,
            &format!("SummaryTumblingWindowChain HLL tumbling_window_width_ms={width}"),
        );
        assert!(chain.contains(&theta) && chain.contains('✓'), "{chain}");
    }
    let covers: Vec<&str> = group_blocks(pass2, "TimeRangeCover 3600s")
        .into_iter()
        .filter(|block| block.contains(&theta))
        .collect();
    assert!(!covers.is_empty(), "no HLL cover:\n{pass2}");
    let hll_group = group_block(pass2, "SummaryAgg HLL")
        .split(':')
        .next()
        .unwrap()
        .to_owned();
    let estimate = group_blocks(pass2, "SummaryEstimate \"Cardinality\"")
        .into_iter()
        .find(|block| {
            block.lines().next().is_some_and(|line| {
                line.trim_end().ends_with(&format!("<- {hll_group}"))
                    || line.contains(&format!("<- {hll_group} "))
            })
        })
        .unwrap_or_else(|| panic!("no estimate over {hll_group}:\n{pass2}"));
    assert!(
        !estimate.contains("pruned  SummaryEstimate") && estimate.contains('✓'),
        "{estimate}"
    );
}

/// The PromQL form `distinct_over_time(flows[1h])` (one series per host,
/// same facts) gets the same HLL θ as SQL in Pass 2.
#[test]
fn same_query_distinct_over_time_promql() {
    let promql = workload(
        json!("promql"),
        &[("distinct_over_time(flows[1h])", 10_000)],
        (0.05, 0.05, PER_VALUE),
        30_000.0,
        json!({"flows": {"series_count": 10000, "metric_type": "gauge", "sample_interval": 500,
            "column_signs": {"value": "non_negative"}, "max_distinct_per_evaluation": 100000}}),
    );
    let text = stages_text(&promql, RunUntil::Pass2);
    let pass2 = section(&text, PASS2);
    let kept: Vec<&str> = group_blocks(pass2, "SummaryAgg HLL")
        .into_iter()
        .flat_map(str::lines)
        .filter(|line| {
            line.contains("SummaryAgg HLL <-") && !line.contains("pruned") && line.contains("θ=")
        })
        .collect();
    assert!(
        !kept.is_empty()
            && kept
                .iter()
                .all(|line| line.contains(&hll_theta(W1_PRECISION))),
        "{pass2}"
    );
}

/// W2: the drill's q2 over a bound IN-list, and the lightcone query that
/// keeps per-(host, user) state for every binding (every 4e9 ms).
fn w2() -> PlanningWorkload {
    let hosts: Vec<String> = (0..10).map(|i| format!("'p{i}'")).collect();
    let q2 = format!(
        "SELECT user, count(DISTINCT value) AS c FROM auth WHERE host IN ({}) \
         AND ts > now() - INTERVAL '10 minutes' GROUP BY user",
        hosts.join(", ")
    );
    let lightcone = "SELECT host, user, count(DISTINCT value) AS c FROM auth \
                     WHERE ts > now() - INTERVAL '10 minutes' GROUP BY host, user";
    workload(
        sql(),
        &[
            (Box::leak(q2.into_boxed_str()), 10_000),
            (lightcone, 4_000_000_000),
        ],
        (0.05, 0.05, PER_VALUE),
        30_000.0,
        e6_x1_sources(),
    )
}

/// H1, H5: q2's `SummaryAgg HLL` group reads the lightcone's (host, user)
/// HLL state through a Rollup (`SummaryMerge <- Filter <- SummaryAgg HLL`)
/// with a ✓ edge, at the lightcone's θ (the least measured to meet rel 0.05
/// at δ 0.05 per value, as W1's). Today: HLL pruned, ✗.
#[test]
fn lightcone_rollup_reads_host_user_hll() {
    let text = stages_text(&w2(), RunUntil::Pass2);
    let pass2 = section(&text, PASS2);
    let theta = hll_theta(W1_PRECISION);
    let rollups: Vec<&str> = group_blocks(pass2, "SummaryAgg HLL")
        .into_iter()
        .flat_map(|block| {
            let lines: Vec<&str> = block.lines().collect();
            (0..lines.len())
                .filter(|&i| lines[i].contains("Rollup") && lines[i].contains("SummaryMerge"))
                .filter(|&i| !lines[i].contains("pruned") && lines[i].contains(&theta))
                .filter(|&i| lines.get(i + 1).is_some_and(|edge| edge.contains('✓')))
                .map(|i| lines[i])
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        !rollups.is_empty(),
        "no kept HLL rollup at {theta}:\n{pass2}"
    );
}

/// H8: KMV's Pass 2 result for W1 (over the whole result, as on main) is
/// unchanged by the HLL table: k 26,656 and 106,263 kept
/// (BelowRequiredAccuracy 2).
#[test]
fn kmv_pass2_unchanged() {
    let text = stages_text(&w1_over(WHOLE_RESULT), RunUntil::Pass2);
    let kmv = group_block(section(&text, PASS2), "SummaryAgg KMV");
    assert!(
        kmv.contains("4 candidates: 2 pruned (BelowRequiredAccuracy 2), 2 kept"),
        "{kmv}"
    );
    assert!(
        kmv.contains("θ=Kmv(k=26656)") && kmv.contains("θ=Kmv(k=106263)"),
        "{kmv}"
    );
}

// ---------------------------------------------------------------------------
// §2.5 Stage 2
// ---------------------------------------------------------------------------

/// W1's HLL chain (10 s, and its 60 s level) has an ingestion-time
/// candidate kept across evaluations in memory. Today: no HLL chain group.
#[test]
fn hll_chain_has_ingestion_time_candidate() {
    let text = stages_text(&w1(), RunUntil::Stage2);
    let stage2 = section(&text, STAGE2);
    for chain in [
        "SummaryTumblingWindowChain HLL tumbling_window_width_ms=10000",
        "SummaryMergeWindows tumbling_window_width_ms=60000",
    ] {
        let blocks: Vec<&str> = stage2
            .split("\nG")
            .filter(|block| {
                block
                    .lines()
                    .next()
                    .is_some_and(|line| line.contains(chain))
            })
            .filter(|block| block.contains(&hll_theta(W1_PRECISION)))
            .collect();
        assert!(!blocks.is_empty(), "no {chain} at p*:\n{stage2}");
        assert!(
            blocks
                .iter()
                .any(|block| block.contains("(IngestionTime, AcrossEvaluations(Memory))")),
            "{chain}: {blocks:#?}"
        );
    }
}

// ---------------------------------------------------------------------------
// §2.6 Stage 3 choice against an exhaustive oracle
// ---------------------------------------------------------------------------

/// The MILP fixture: 1,000 hosts, 20,000 rows/s, `count(DISTINCT value)` per
/// host over 1 h every `interval_ms`, rel 0.1 δ 0.01.
fn milp_fixture(interval_ms: u64) -> PlanningWorkload {
    workload(
        sql(),
        &[(W1, interval_ms)],
        (0.1, 0.01, PER_VALUE),
        20_000.0,
        json!({"flows": {"series_count": 1000, "sample_interval": 50,
            "distinct_values_per_label": {"host": 1000}, "rows_held": 72000000,
            "column_signs": {"value": "non_negative"}, "max_distinct_per_evaluation": 100000}}),
    )
}

/// Exclusions leaving only distinct-count plans of one kind besides HLL:
/// no KMV and no UnivMon.
fn without_other_sketches() -> Vec<Value> {
    vec![
        json!({"summary_family": {"sketch": "KMV"}}),
        json!({"summary_family": {"sketch": "UnivMon"}}),
    ]
}

fn capabilities(raw_data_retained: bool, excluded: Vec<Value>) -> DeploymentCapabilities {
    DeploymentCapabilities {
        raw_data_retained,
        excluded_candidates: serde_json::from_value(Value::Array(excluded)).unwrap(),
        ..Default::default()
    }
}

/// The three alternatives, each forced by deployment exclusions: (a) exact
/// over raw data, (b) HLL built at query time, (c) the HLL chain kept at
/// ingestion time.
fn forced(alternative: char) -> DeploymentCapabilities {
    let mut excluded = without_other_sketches();
    match alternative {
        'a' => excluded.push(json!({"summary_family": {"sketch": "HLL"}})),
        'b' => {
            excluded.push(json!({"timing": "ingestion_time"}));
            excluded.push(json!({"aggregate_measure": "cardinality"}));
        }
        'c' => {
            excluded.push(json!({"timing": "query_time", "operator": "Scan"}));
            excluded.push(json!({"aggregate_measure": "cardinality"}));
        }
        _ => unreachable!(),
    }
    capabilities(true, excluded)
}

/// The selected plan's cost per second under cost model 1 (default
/// inputs), or why there is none.
fn selected_cost(
    workload: &PlanningWorkload,
    capabilities: &DeploymentCapabilities,
) -> Result<(f64, String), String> {
    let roots = lower_sql_roots(workload, &sql_catalog(&tables()).unwrap().0).unwrap();
    let entries: Vec<_> = workload.query_workload.entries().collect();
    let data = workload.data_workload.clone().unwrap_or_default();
    let models = PlanningModels::builtin()
        .with_evidence(measured_hll())
        .with_deployment_capabilities(capabilities);
    let run = run_stages_until(
        roots,
        &entries,
        &data,
        models,
        Default::default(),
        RunUntil::Stage3,
    )
    .map_err(|e| e.to_string())?;
    let text = planning_stages_text(&run, None, None, false);
    let (dag, _) = run.run.selection.as_ref().map_err(|e| e.to_string())?;
    let cost = plan_cost(dag, &entries, &data, &CostInputs::default())
        .map_err(|e| format!("{e:?}"))?
        .0
        .cost_per_second
        .ok_or("cost model 1 gives a cost")?;
    Ok((cost, text))
}

/// Whether the selected plan (the Stage 3 section of `text`) keeps an HLL
/// state at ingestion time.
fn keeps_hll_at_ingestion(text: &str) -> bool {
    section(text, "Stage 3 output")
        .lines()
        .any(|line| line.contains("(IngestionTime, AcrossEvaluations") && line.contains("HLL"))
}

/// Every 10 s, the chain (c) is cheaper than (a) and (b) by more than 1.5×
/// (each priced alone), and the MILP's unforced choice costs the least of
/// the three and keeps the chain. Holds with dense HLL pricing (this branch
/// alone) and with the sparse pricing of the cost PR; the margin only keeps
/// the choice clear of a near tie. Without the measured table: (b) and (c)
/// have no plan (HLL pruned).
#[test]
fn milp_keeps_hll_chain_when_cheaper() {
    let w = milp_fixture(10_000);
    let cost = |alternative| {
        selected_cost(&w, &forced(alternative))
            .unwrap_or_else(|e| panic!("({alternative}) has no plan: {e}"))
            .0
    };
    let (a, b) = (cost('a'), cost('b'));
    let c = selected_cost(&w, &forced('c'));
    assert!(c.is_ok(), "(c) has no plan: {:?}", c.err());
    let c = c.unwrap().0;
    assert!(1.5 * c < a.min(b), "a {a}, b {b}, c {c}");
    let (chosen, text) = selected_cost(&w, &capabilities(true, without_other_sketches())).unwrap();
    assert!(
        (chosen - a.min(b).min(c)).abs() <= 1e-9 * chosen,
        "{chosen} vs a {a} b {b} c {c}"
    );
    assert!(keeps_hll_at_ingestion(&text), "{text}");
}

/// Read every hour, the MILP's unforced choice is still the cheapest of
/// (a), (b) and (c), each priced alone, and it keeps an ingestion-time HLL
/// state exactly when (c) is that cheapest. At the measured p* (13) the
/// chain's upkeep can be small enough that (c) wins even hourly, so the
/// test checks the oracle rather than "drops the chain".
#[test]
fn milp_picks_the_cheapest_when_rarely_queried() {
    let w = milp_fixture(3_600_000);
    let cost = |alternative| {
        selected_cost(&w, &forced(alternative))
            .unwrap_or_else(|e| panic!("({alternative}) has no plan: {e}"))
            .0
    };
    let (a, b, c) = (cost('a'), cost('b'), cost('c'));
    let (chosen, text) = selected_cost(&w, &capabilities(true, without_other_sketches())).unwrap();
    let cheapest = a.min(b).min(c);
    assert!(
        (chosen - cheapest).abs() <= 1e-9 * chosen,
        "{chosen} vs a {a} b {b} c {c}"
    );
    assert_eq!(keeps_hll_at_ingestion(&text), c == cheapest, "{text}");
}

/// Without raw data the ingestion-time HLL chain is the only plan.
/// Today: no plan (or a KMV one when KMV is allowed).
#[test]
fn hll_chain_only_option_without_raw() {
    let w = milp_fixture(10_000);
    let selected = selected_cost(&w, &capabilities(false, without_other_sketches()));
    assert!(selected.is_ok(), "no plan: {:?}", selected.err());
    let (_, text) = selected.unwrap();
    assert!(keeps_hll_at_ingestion(&text), "{text}");
}

// ---------------------------------------------------------------------------
// Part D: the ranking contract (`Limit` over a `Sort` of one estimate)
// ---------------------------------------------------------------------------

/// Q4: W1 ranked (`ORDER BY c DESC LIMIT 10`, the drill's q1) keeps its
/// distinct-count estimates: neither the HLL nor the KMV `SummaryAgg` group
/// is pruned by the metric rule, and the estimate's per-value δ is split
/// over the 10,000 ranked hosts (δ 0.000005), not over the 10 output rows
/// (0.005). Today: `MetricRule 4` on both.
#[test]
fn ranked_distinct_keeps_estimates() {
    let ranked = workload(
        sql(),
        &[(
            "SELECT host, count(DISTINCT value) AS c FROM flows \
             WHERE ts > now() - INTERVAL '1 hour' GROUP BY host ORDER BY c DESC LIMIT 10",
            10_000,
        )],
        (0.05, 0.05, WHOLE_RESULT),
        30_000.0,
        e6_x1_sources(),
    );
    let text = stages_text(&ranked, RunUntil::Pass2);
    let pass2 = section(&text, PASS2);
    for sketch in ["SummaryAgg HLL", "SummaryAgg KMV"] {
        let block = group_block(pass2, sketch);
        assert!(!block.contains("MetricRule"), "{block}");
        assert!(!block.contains(", 0 kept"), "{block}");
    }
    let estimates: Vec<&str> = group_blocks(pass2, "SummaryEstimate \"Cardinality\"")
        .into_iter()
        .filter(|block| !block.contains("pruned  SummaryEstimate"))
        .collect();
    assert!(!estimates.is_empty(), "every estimate pruned:\n{pass2}");
    for estimate in estimates {
        assert!(
            estimate.contains("requires=[Relative ≤ 0.05 (δ 0.000005)]"),
            "{estimate}"
        );
    }
}

// ---------------------------------------------------------------------------
// A declared per-host distinct bound: HLL's sparse state exact
// ---------------------------------------------------------------------------

/// The E6 x1 facts with `flows` declaring at most 7,200 distinct values per
/// host per evaluation (one row every 500 ms for 1 h).
fn e6_x1_sources_with_host_bound() -> Value {
    let mut sources = e6_x1_sources();
    sources["flows"]["max_distinct_per_group_per_evaluation"] = json!({"host": 7200});
    sources
}

/// The least precision whose sparse state holds 7,200 distinct items:
/// m/8 = 8,192 at 16.
const SPARSE_EXACT_PRECISION: u8 = 16;

/// W1 over the whole result (δ 0.05 split over 10,000 hosts) with the
/// per-host bound declared.
fn w1_whole_result_with_host_bound() -> PlanningWorkload {
    workload(
        sql(),
        &[(W1, 10_000)],
        (0.05, 0.05, WHOLE_RESULT),
        30_000.0,
        e6_x1_sources_with_host_bound(),
    )
}

/// The kept Pass 1 θ of W1's `SummaryAgg HLL` group in `pass2`.
fn kept_hll_thetas(pass2: &str) -> Vec<&str> {
    group_block(pass2, "SummaryAgg HLL")
        .lines()
        .filter(|line| line.contains("Pass1") && line.contains("SummaryAgg HLL <-"))
        .filter(|line| !line.contains("pruned") && line.contains("θ="))
        .collect()
}

/// Over the whole result each host's δ is 0.05 / 10,000 = 5e-6, below the
/// table's smallest δ (0.005): without a per-host bound Pass 2 keeps no HLL
/// θ (today's behaviour).
#[test]
fn whole_result_keeps_no_hll_without_a_host_bound() {
    let text = stages_text(&w1_over(WHOLE_RESULT), RunUntil::Pass2);
    let hll = group_block(section(&text, PASS2), "SummaryAgg HLL");
    assert!(hll.contains("0 kept"), "{hll}");
}

/// With at most 7,200 distinct values per host declared, HLL's sparse state
/// is exact (up to a 64-bit hash collision) from precision 16, so Pass 2
/// keeps precision 16 over the whole result, without the δ split's
/// measurement.
#[test]
fn host_bound_keeps_sparse_exact_hll_over_the_whole_result() {
    let text = stages_text(&w1_whole_result_with_host_bound(), RunUntil::Pass2);
    let kept = kept_hll_thetas(section(&text, PASS2));
    assert_eq!(kept.len(), 1, "{text}");
    assert!(
        kept[0].contains(&hll_theta(SPARSE_EXACT_PRECISION)),
        "{kept:?}"
    );
}

/// End to end: with the per-host bound the selected plan reads W1's count
/// from HLL at precision 16 (built at query time or kept at ingestion
/// time, whichever its HLL pricing makes cheaper), and its predicted cost
/// is below exact's over raw data (alternative (a)).
#[test]
fn host_bound_selects_sparse_exact_hll_over_exact() {
    let w = w1_whole_result_with_host_bound();
    let (exact, _) = selected_cost(&w, &forced('a')).unwrap();
    let (chosen, text) = selected_cost(&w, &capabilities(true, without_other_sketches())).unwrap();
    let stage3 = section(&text, "Stage 3 output");
    assert!(
        stage3
            .lines()
            .any(|line| line.contains("HLL") && line.contains(&hll_theta(SPARSE_EXACT_PRECISION))),
        "{stage3}"
    );
    assert!(chosen < exact, "chosen {chosen} vs exact {exact}");
}
