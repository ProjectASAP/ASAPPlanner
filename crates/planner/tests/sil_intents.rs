//! Planning a SIL intent (`asap_planner::intent`): the size of each
//! binding from the planner's own estimate of the upstream's result rows,
//! the lowering to a `PlanningWorkload` (IN-lists of placeholders, rates as
//! schedules, per-query requirements, group latency bounds), the round
//! metadata a data plane runs the plan with, the guard that keeps every
//! hole at query time, and the three planning modes.

use std::collections::{BTreeMap, BTreeSet};

use asap_frontend_sil::{parse_intents, HolePosition};
use asap_planner::intent::{
    lower_intents, plan_intents, IntentError, IntentPlan, IntentPlanningMode,
    IntentPlanningOptions, LoweredIntents,
};
use asap_planner::{PlanningModels, SqlCatalog};
use asap_types::accuracy::{AccuracyMetric, AccuracyTarget};
use asap_types::ir::properties::selection::{constraint_of, Constraint};
use asap_types::ir::properties::ExecutionTiming;
use asap_types::ir::schema::{DataType, Field, Schema};
use asap_types::ir::{NonASAPOp, Operator, OperatorNode};
use asap_types::plan::physical_asap_dag::PhysicalASAPDAG;
use asap_types::stages::Lifetime;
use asap_types::workload::{DataWorkload, QueryRecurrence, RepeatedDemand, RepetitionInterval};

/// `(ts, host, user, dst, bytes)`.
fn table_schema() -> Schema {
    Schema::with_time_index(
        vec![
            Field::plain("ts", DataType::Timestamp, false),
            Field::plain("host", DataType::Utf8, false),
            Field::plain("user", DataType::Utf8, false),
            Field::plain("dst", DataType::Utf8, false),
            Field::plain("bytes", DataType::Float64, false),
        ],
        0,
        vec![],
    )
}

/// `flows` and `auth` with the schema above; `events` too, with no facts.
fn catalog() -> SqlCatalog {
    SqlCatalog::new()
        .with_table("flows", table_schema())
        .with_table("auth", table_schema())
        .with_table("events", table_schema())
}

/// `flows` and `auth`, each `rows_per_second` rows a second, with `hosts`
/// hosts and `users` users declared; `events` declares nothing.
fn data(hosts: u64, users: u64, rows_per_second: f64) -> DataWorkload {
    serde_json::from_value(serde_json::json!({
        "arrival": {"ingesting": {"rows_per_second": rows_per_second}},
        "sources": {
            "flows": {"distinct_values_per_label": {"host": hosts, "user": users}, "rows_held": 100_000_000},
            "auth": {"distinct_values_per_label": {"host": hosts, "user": users}, "rows_held": 100_000_000},
        },
    }))
    .unwrap()
}

/// `queries` (full statements) as one intent every 10 s.
fn intent_text(queries: &str) -> String {
    format!("INTENT t EVERY 10s;\n{queries}")
}

async fn lowered_with(
    queries: &str,
    data: &DataWorkload,
    options: &IntentPlanningOptions,
) -> Result<LoweredIntents, IntentError> {
    let intents = parse_intents(&intent_text(queries)).expect("a well-formed intent");
    lower_intents(&intents, &catalog(), data, options).await
}

async fn lowered(queries: &str) -> LoweredIntents {
    lowered_with(
        queries,
        &data(300, 1000, 1000.0),
        &IntentPlanningOptions::default(),
    )
    .await
    .expect("the intent lowers")
}

async fn planned_with(
    queries: &str,
    data: &DataWorkload,
    options: &IntentPlanningOptions,
) -> (IntentPlan, f64) {
    let intents = parse_intents(&intent_text(queries)).expect("a well-formed intent");
    let (plan, report) = plan_intents(
        &intents,
        &catalog(),
        data,
        PlanningModels::builtin(),
        options,
    )
    .await
    .expect("the intent plans");
    (plan, report.cost_per_second.expect("cost model 1"))
}

/// The text query `query_id` lowered to.
fn text_of<'a>(lowered: &'a LoweredIntents, query_id: &str) -> &'a str {
    let index = query_index(lowered, query_id);
    let entries: Vec<_> = lowered.workload.query_workload.entries().collect();
    // Leak to keep the signature simple in tests.
    Box::leak(entries[index].query.0.clone().into_boxed_str())
}

fn query_index(lowered: &LoweredIntents, query_id: &str) -> usize {
    lowered.intent_rounds[0]
        .queries
        .iter()
        .find(|q| q.query_id == query_id)
        .unwrap_or_else(|| panic!("no query {query_id}"))
        .query_index
}

fn round_query<'a>(
    lowered: &'a LoweredIntents,
    query_id: &str,
) -> &'a asap_planner::intent::IntentRoundQuery {
    lowered.intent_rounds[0]
        .queries
        .iter()
        .find(|q| q.query_id == query_id)
        .unwrap()
}

/// The planned value count of `query_id`'s only bind slot.
fn slot_size(lowered: &LoweredIntents, query_id: &str) -> u64 {
    let slots = &round_query(lowered, query_id).bind_slots;
    assert_eq!(slots.len(), 1, "{query_id}: {slots:?}");
    slots[0].planned_value_count
}

/// Number of `'__sil_…'` placeholder literals in `text`.
fn placeholders_in(text: &str) -> usize {
    text.matches("'__sil_").count()
}

const Q1_TOP_10_HOSTS: &str = "q1: ($Y, _) := SELECT host, count(*) AS c FROM flows
    WHERE ts > $now - INTERVAL '1 hour' GROUP BY host ORDER BY c DESC LIMIT 10
    REQUIRE ERROR rank <= 0.01 DELTA 0.05, LATENCY <= 50ms;";

const Q2_USERS_OF_Y: &str = "q2: SELECT user, count(*) AS c FROM auth
    WHERE host IN $Y AND ts > $now - INTERVAL '10 minutes' GROUP BY user
    REQUIRE EXACT, LATENCY <= 100ms;";

/// `LIMIT 10` bounds `$Y` to 10 values, below the 300 hosts: q2's text has
/// 10 distinct placeholders, and its lowered filter is `Constraint::In` of
/// 10 values.
#[tokio::test]
async fn in_list_size_from_limit() {
    let lowered = lowered(&format!("{Q1_TOP_10_HOSTS}\n{Q2_USERS_OF_Y}")).await;
    assert_eq!(slot_size(&lowered, "q2"), 10);
    let text = text_of(&lowered, "q2");
    assert_eq!(placeholders_in(text), 10, "{text}");
    let slot = &round_query(&lowered, "q2").bind_slots[0];
    let distinct: BTreeSet<String> = slot
        .placeholder_values
        .iter()
        .map(|v| format!("{v:?}"))
        .collect();
    assert_eq!(distinct.len(), 10);
    // The SQL frontend's IN-list is a 10-value `Constraint::In`.
    let root = asap_frontend_sql::lower_sql(text, &catalog())
        .await
        .unwrap();
    let in_values = in_constraint_sizes(&root);
    assert_eq!(in_values, [10], "{text}");
}

/// The size of each `Constraint::In` a Filter or Scan predicate of `root`
/// states.
fn in_constraint_sizes(root: &std::rc::Rc<OperatorNode>) -> Vec<usize> {
    let mut sizes = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(node) = stack.pop() {
        if let Operator::NonASAP(op) = &node.operator {
            if matches!(op, NonASAPOp::Filter { .. } | NonASAPOp::Scan { .. }) {
                for expr in op.scalar_exprs() {
                    let conjuncts = match expr {
                        asap_types::ir::ScalarExpr::BoolAnd(items) => items.iter().collect(),
                        other => vec![other],
                    };
                    for conjunct in conjuncts {
                        if let Some((_, Constraint::In(values))) = constraint_of(conjunct) {
                            sizes.push(values.len());
                        }
                    }
                }
            }
        }
        stack.extend(node.children().into_iter().cloned());
    }
    sizes
}

/// Without a LIMIT, `GROUP BY host` returns at most the 300 declared hosts.
#[tokio::test]
async fn in_list_size_from_group_by() {
    let lowered = lowered(&format!(
        "q1: ($Y, _) := SELECT host, count(*) AS c FROM flows WHERE ts > $now - INTERVAL '1 hour' GROUP BY host REQUIRE EXACT;\n{Q2_USERS_OF_Y}"
    ))
    .await;
    assert_eq!(slot_size(&lowered, "q2"), 300);
    assert_eq!(placeholders_in(text_of(&lowered, "q2")), 300);
}

/// HAVING has no selectivity in the planner: `$Y` keeps the GROUP BY
/// bound (decision D4).
#[tokio::test]
async fn in_list_size_after_having_is_the_group_by_bound() {
    let lowered = lowered(&format!(
        "q1: ($Y, _) := SELECT host, count(*) AS c FROM flows WHERE ts > $now - INTERVAL '1 hour' GROUP BY host HAVING count(*) > 5 REQUIRE EXACT;\n{Q2_USERS_OF_Y}"
    ))
    .await;
    assert_eq!(slot_size(&lowered, "q2"), 300);
}

/// An ungrouped aggregate binds one value, which a comparison reads.
#[tokio::test]
async fn scalar_hole_from_an_ungrouped_aggregate() {
    let lowered = lowered(
        "q1: ($T) := SELECT max(bytes) FROM flows WHERE ts > $now - INTERVAL '1 minute' REQUIRE EXACT;
         q2: SELECT count(*) FROM flows WHERE bytes > $T AND ts > $now - INTERVAL '1 minute' REQUIRE EXACT;",
    )
    .await;
    let slot = &round_query(&lowered, "q2").bind_slots[0];
    assert_eq!(slot.position, HolePosition::Comparison);
    assert_eq!(slot.planned_value_count, 1);
    assert_eq!(slot.placeholder_values.len(), 1);
    assert!(
        !text_of(&lowered, "q2").contains("$T"),
        "{}",
        text_of(&lowered, "q2")
    );
}

/// A comparison with a variable that may hold many values is refused.
#[tokio::test]
async fn scalar_hole_bound_to_many_rows_is_rejected() {
    let error = lowered_with(
        "q1: ($Y) := SELECT max(bytes) FROM flows GROUP BY host REQUIRE EXACT;
         q2: SELECT count(*) FROM flows WHERE bytes > $Y REQUIRE EXACT;",
        &data(300, 1000, 1000.0),
        &IntentPlanningOptions::default(),
    )
    .await
    .expect_err("$Y may hold 300 values");
    assert!(
        matches!(
            error,
            IntentError::ScalarHoleNeedsOneRow { values: 300, .. }
        ),
        "{error:?}"
    );
}

/// `KEYS ~n` is used only when the planner cannot bound the binder's
/// rows; with neither, lowering fails.
#[tokio::test]
async fn keys_is_only_a_fallback() {
    let reader = "q2: SELECT count(*) FROM auth WHERE host IN $Y REQUIRE EXACT;";
    let unknown = format!(
        "q1: ($Y, _) := KEYS ~50 SELECT host, count(*) FROM events GROUP BY host REQUIRE EXACT;\n{reader}"
    );
    assert_eq!(slot_size(&lowered(&unknown).await, "q2"), 50);
    let declared = format!(
        "q1: ($Y, _) := KEYS ~50 SELECT host, count(*) FROM flows GROUP BY host REQUIRE EXACT;\n{reader}"
    );
    assert_eq!(slot_size(&lowered(&declared).await, "q2"), 300);
    let neither = format!(
        "q1: ($Y, _) := SELECT host, count(*) FROM events GROUP BY host REQUIRE EXACT;\n{reader}"
    );
    let error = lowered_with(&neither, &data(300, 1000, 1000.0), &Default::default())
        .await
        .expect_err("no bound on $Y");
    assert!(
        matches!(error, IntentError::BindingSizeUnknown { .. }),
        "{error:?}"
    );
}

/// q2 is lowered with `$Y` substituted, so its own LIMIT bounds `$U`.
#[tokio::test]
async fn binding_size_propagates_down_a_chain() {
    let lowered = lowered(
        "q1: ($Y, _) := SELECT host, count(*) AS c FROM flows GROUP BY host ORDER BY c DESC LIMIT 5 REQUIRE EXACT;
         q2: ($U, _) := SELECT user, count(*) AS c FROM auth WHERE host IN $Y GROUP BY user ORDER BY c DESC LIMIT 20 REQUIRE EXACT;
         q3: SELECT dst, count(*) FROM flows WHERE user IN $U GROUP BY dst REQUIRE EXACT;",
    )
    .await;
    assert_eq!(slot_size(&lowered, "q2"), 5);
    assert_eq!(slot_size(&lowered, "q3"), 20);
}

/// The interval (ms) of `query_id`'s lowered entry.
fn interval_of(lowered: &LoweredIntents, query_id: &str) -> u32 {
    let entries: Vec<_> = lowered.workload.query_workload.entries().collect();
    match &entries[query_index(lowered, query_id)].recurrence {
        QueryRecurrence::Repeated(RepeatedDemand::FixedIntervalAt {
            interval: RepetitionInterval(ms),
            evaluation_phase,
        }) => {
            assert_eq!(evaluation_phase.0, 0);
            *ms
        }
        other => panic!("{other:?}"),
    }
}

/// q2 runs in half of q1's rounds and q3 in half of q2's: rates 1, 0.5,
/// 0.25, planned as every round, every 2nd and every 4th (decision D6).
#[tokio::test]
async fn rate_propagates_and_sets_the_schedule() {
    let lowered = lowered(
        "q1: ($Y, _) := SELECT host, count(*) AS c FROM flows GROUP BY host ORDER BY c DESC LIMIT 5 REQUIRE EXACT;
         q2: ($U, _) := WITH RATE 0.5 SELECT user, count(*) AS c FROM auth WHERE host IN $Y GROUP BY user ORDER BY c DESC LIMIT 20 REQUIRE EXACT;
         q3: WITH RATE 0.5 SELECT dst, count(*) FROM flows WHERE user IN $U GROUP BY dst REQUIRE EXACT;",
    )
    .await;
    let rates: Vec<_> = ["q1", "q2", "q3"]
        .iter()
        .map(|id| {
            let q = round_query(&lowered, id);
            (q.rate, q.planned_rate)
        })
        .collect();
    assert_eq!(rates, [(1.0, 1.0), (0.5, 0.5), (0.25, 0.25)]);
    let intervals: Vec<_> = ["q1", "q2", "q3"]
        .iter()
        .map(|id| interval_of(&lowered, id))
        .collect();
    assert_eq!(intervals, [10_000, 20_000, 40_000]);
}

/// A rate override replaces the text's rate (the sensitivity sweep).
#[tokio::test]
async fn rate_overrides_replace_the_texts_rate() {
    let options = IntentPlanningOptions {
        trigger_rate_overrides: BTreeMap::from([("q2".to_string(), 0.1)]),
        ..Default::default()
    };
    let lowered = lowered_with(
        &format!("{Q1_TOP_10_HOSTS}\n{Q2_USERS_OF_Y}"),
        &data(300, 1000, 1000.0),
        &options,
    )
    .await
    .unwrap();
    assert_eq!(round_query(&lowered, "q2").rate, 0.1);
    assert_eq!(interval_of(&lowered, "q2"), 100_000);
    let bad = IntentPlanningOptions {
        trigger_rate_overrides: BTreeMap::from([("q9".to_string(), 0.5)]),
        ..Default::default()
    };
    assert!(matches!(
        lowered_with(
            &format!("{Q1_TOP_10_HOSTS}\n{Q2_USERS_OF_Y}"),
            &data(300, 1000, 1000.0),
            &bad
        )
        .await,
        Err(IntentError::InvalidRateOverride(_))
    ));
}

/// A reader of `$Y` depends on q1's column 0 and is skipped on an empty
/// binding; q1 is never skipped.
#[tokio::test]
async fn skip_if_empty_and_depends_on() {
    let lowered = lowered(&format!("{Q1_TOP_10_HOSTS}\n{Q2_USERS_OF_Y}")).await;
    let q1 = round_query(&lowered, "q1");
    assert!(!q1.skip_if_empty);
    assert!(q1.depends_on.is_empty());
    assert_eq!(q1.output_variables, [Some("Y".to_string()), None]);
    let q2 = round_query(&lowered, "q2");
    assert!(q2.skip_if_empty);
    assert_eq!(q2.depends_on.len(), 1);
    assert_eq!(
        (
            q2.depends_on[0].variable.as_str(),
            q2.depends_on[0].upstream_query_id.as_str(),
            q2.depends_on[0].output_position
        ),
        // Column 1 of the plan's result: SQL's `ORDER BY c DESC LIMIT 10`
        // is a top-k, whose result is `[topk_10, host]`.
        ("Y", "q1", 1)
    );
    let order: Vec<_> = lowered.intent_rounds[0]
        .queries
        .iter()
        .map(|q| q.query_id.as_str())
        .collect();
    assert_eq!(order, ["q1", "q2"]);
}

/// Each lowered entry carries its own query's accuracy and latency.
#[tokio::test]
async fn accuracy_and_latency_are_carried_per_query() {
    let lowered = lowered(&format!("{Q1_TOP_10_HOSTS}\n{Q2_USERS_OF_Y}")).await;
    let entries: Vec<_> = lowered.workload.query_workload.entries().collect();
    let q1 = &entries[query_index(&lowered, "q1")].requirements;
    assert_eq!(
        q1.accuracy,
        AccuracyTarget::max_error(0.01)
            .failure_probability(0.05)
            .accuracy_metric(AccuracyMetric::Rank)
    );
    assert_eq!(q1.max_latency_ms, Some(50.0));
    let q2 = &entries[query_index(&lowered, "q2")].requirements;
    assert_eq!(q2.accuracy, AccuracyTarget::exact());
    assert_eq!(q2.max_latency_ms, Some(100.0));
    assert_eq!(
        round_query(&lowered, "q2").accuracy,
        AccuracyTarget::exact()
    );
}

/// `GROUP (q1, q2)` becomes a bound over their entry indices.
#[tokio::test]
async fn group_latency_lowers_to_query_indices() {
    let lowered = lowered(&format!(
        "{Q1_TOP_10_HOSTS}\n{Q2_USERS_OF_Y}\nGROUP (q1, q2) LATENCY <= 15ms;"
    ))
    .await;
    let bounds = serde_json::to_value(&lowered.workload.query_workload).unwrap();
    assert_eq!(
        bounds["group_latency_bounds"],
        serde_json::json!([{"query_indices": [0, 1], "max_latency_ms": 15.0}])
    );
    assert_eq!(
        lowered.intent_rounds[0].group_latency_ms[0].query_ids,
        ["q1", "q2"]
    );
}

/// The reader of the probe on main: `count(*)` by user over `host IN $Y`
/// folds the IN-list into an ingestion-time Scan without the guard.
const Q2_COUNT_BY_USER: &str = "q2: SELECT user, count(*) AS c FROM auth
    WHERE host IN $Y AND ts > $now - INTERVAL '10 minutes' GROUP BY user REQUIRE EXACT;";

const Q1_TOP_5_HOSTS_EXACT: &str = "q1: ($Y, _) := SELECT host, count(*) AS c FROM flows
    WHERE ts > $now - INTERVAL '10 minutes' GROUP BY host ORDER BY c DESC LIMIT 5 REQUIRE EXACT;";

/// Whether `node`'s scalar expressions (payload JSON) hold a placeholder.
fn holds_placeholder(node: &asap_types::plan::physical_asap_dag::PhysicalASAPDAGNode) -> bool {
    serde_json::to_string(&node.payload)
        .unwrap()
        .contains("__sil_")
}

/// In every mode, a node holding a placeholder runs at query time within
/// one evaluation (invariant I6), and the bind slots name exactly such
/// nodes, together holding every placeholder of the slot (I8).
#[tokio::test]
async fn hole_filter_never_runs_at_ingestion_and_bind_slots_name_it() {
    for mode in [
        IntentPlanningMode::QueryAtATime,
        IntentPlanningMode::IntentOnDemandHoles,
        IntentPlanningMode::IntentFull,
    ] {
        let options = IntentPlanningOptions {
            mode,
            ..Default::default()
        };
        let (planned, _) = planned_with(
            &format!("{Q1_TOP_5_HOSTS_EXACT}\n{Q2_COUNT_BY_USER}"),
            &data(20, 50, 10_000.0),
            &options,
        )
        .await;
        let dag = &planned.plan.dag;
        for node in &dag.nodes {
            if holds_placeholder(node) {
                assert_eq!(
                    node.output_state.timing,
                    ExecutionTiming::QueryTime,
                    "{mode:?}: node {} at ingestion",
                    node.id
                );
                assert!(
                    !matches!(node.lifetime, Lifetime::AcrossEvaluations(_)),
                    "{mode:?}: node {} kept",
                    node.id
                );
            }
        }
        let q2 = planned.intent_rounds[0]
            .queries
            .iter()
            .find(|q| q.query_id == "q2")
            .unwrap();
        assert_eq!(q2.plan_root, Some(dag.roots[q2.query_index]));
        let slot = &q2.bind_slots[0];
        assert!(!slot.plan_node_ids.is_empty(), "{mode:?}");
        let mut text = String::new();
        for id in &slot.plan_node_ids {
            let node = dag.nodes.iter().find(|n| n.id == *id).unwrap();
            assert_eq!(node.output_state.timing, ExecutionTiming::QueryTime);
            text += &serde_json::to_string(&node.payload).unwrap();
        }
        for value in &slot.placeholder_values {
            let shown = serde_json::to_string(value).unwrap();
            assert!(text.contains(&shown), "{mode:?}: {shown} in no slot node");
        }
    }
}

/// The nodes `root` reaches in `dag`.
fn reached(
    dag: &PhysicalASAPDAG,
    root: usize,
) -> Vec<&asap_types::plan::physical_asap_dag::PhysicalASAPDAGNode> {
    let mut seen = BTreeSet::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if seen.insert(id) {
            let node = dag.nodes.iter().find(|n| n.id == id).unwrap();
            stack.extend(node.producers());
        }
    }
    dag.nodes.iter().filter(|n| seen.contains(&n.id)).collect()
}

/// The keys (among `host`, `user`) of the ingestion-time states
/// `query_id` reads, each key set once (a chain and its wider levels
/// share one).
fn ingestion_states_read(planned: &IntentPlan, query_id: &str) -> Vec<Vec<String>> {
    let q = planned.intent_rounds[0]
        .queries
        .iter()
        .find(|q| q.query_id == query_id)
        .unwrap();
    let dag = &planned.plan.dag;
    reached(dag, dag.roots[q.query_index])
        .into_iter()
        .filter(|n| {
            n.output_state.timing == ExecutionTiming::IngestionTime
                && matches!(n.lifetime, Lifetime::AcrossEvaluations(_))
        })
        .map(|n| {
            n.output_schema
                .fields
                .iter()
                .map(|f| f.name.clone())
                .filter(|name| name == "host" || name == "user")
                .collect()
        })
        .collect::<BTreeSet<Vec<String>>>()
        .into_iter()
        .collect()
}

/// The value of the intent on a tiny intent, every 10 s over the last 10
/// minutes, 20 hosts and 50 users, 10,000 rows a second per table: q1 the
/// top 5 hosts of `flows`; q2 and q3 count those hosts' `auth` rows per
/// host and per user. No hole-free query reads `auth`, so only the
/// lightcone keeps `auth` state for every binding.
/// - query at a time: q1 keeps its own per-host state of `flows`; q2 and
///   q3, reading a hole, scan `auth` rows at query time;
/// - intent, on-demand holes: the same, planned together (q2 and q3 may
///   share query-time work), no lightcone;
/// - full intent: q2 and q3 read `auth` states kept per host, and per
///   (host, user), for every binding; cheaper than scanning 6,000,000
///   rows every round.
/// Each mode's plans include the previous one's, so the costs do not rise.
#[tokio::test]
async fn three_modes_give_different_plans() {
    let queries = format!(
        "{Q1_TOP_5_HOSTS_EXACT}
         q2: SELECT host, count(*) AS c FROM auth WHERE host IN $Y AND ts > $now - INTERVAL '10 minutes' GROUP BY host REQUIRE EXACT;
         q3: SELECT user, count(*) AS c FROM auth WHERE host IN $Y AND ts > $now - INTERVAL '10 minutes' GROUP BY user REQUIRE EXACT;"
    );
    let data = data(20, 50, 10_000.0);
    let plan = |mode| {
        let queries = queries.clone();
        let data = data.clone();
        async move {
            planned_with(
                &queries,
                &data,
                &IntentPlanningOptions {
                    mode,
                    ..Default::default()
                },
            )
            .await
        }
    };
    let host = || vec!["host".to_string()];
    let host_user = || vec!["host".to_string(), "user".to_string()];

    let (alone, alone_cost) = plan(IntentPlanningMode::QueryAtATime).await;
    let (on_demand, on_demand_cost) = plan(IntentPlanningMode::IntentOnDemandHoles).await;
    let (full, full_cost) = plan(IntentPlanningMode::IntentFull).await;
    assert_eq!(ingestion_states_read(&alone, "q1"), [host()]);
    assert!(ingestion_states_read(&alone, "q2").is_empty());
    assert!(ingestion_states_read(&alone, "q3").is_empty());
    assert!(alone.lightcone_query_indices.is_empty());

    assert_eq!(ingestion_states_read(&on_demand, "q1"), [host()]);
    assert!(ingestion_states_read(&on_demand, "q2").is_empty());
    assert!(ingestion_states_read(&on_demand, "q3").is_empty());
    assert!(on_demand.lightcone_query_indices.is_empty());

    assert_eq!(ingestion_states_read(&full, "q3"), [host_user()]);
    assert!(!ingestion_states_read(&full, "q2").is_empty());
    assert_eq!(
        full.lightcone_query_indices.len(),
        2,
        "one per IN hole reader"
    );

    assert!(
        full_cost < on_demand_cost && on_demand_cost <= alone_cost,
        "full {full_cost} < on-demand {on_demand_cost} <= alone {alone_cost}"
    );
    assert_eq!(full.planning_mode, IntentPlanningMode::IntentFull);
}

/// The output is JSON with the contract's keys and reads back.
#[tokio::test]
async fn intent_plan_json_round_trips() {
    let (planned, _) = planned_with(
        &format!("{Q1_TOP_5_HOSTS_EXACT}\n{Q2_COUNT_BY_USER}\nGROUP (q1, q2) LATENCY <= 15ms;"),
        &data(20, 50, 10_000.0),
        &IntentPlanningOptions::default(),
    )
    .await;
    let json = serde_json::to_value(&planned).unwrap();
    for key in [
        "planning_mode",
        "plan",
        "lightcone_query_indices",
        "intent_rounds",
    ] {
        assert!(json.get(key).is_some(), "{key}");
    }
    let round = &json["intent_rounds"][0];
    assert_eq!(round["round_interval_ms"], 10_000);
    let q2 = &round["queries"][1];
    for key in [
        "query_id",
        "query_index",
        "plan_root",
        "depends_on",
        "bind_slots",
        "rate",
        "skip_if_empty",
    ] {
        assert!(q2.get(key).is_some(), "{key}");
    }
    assert_eq!(q2["bind_slots"][0]["position"], "in_list");
    let back: IntentPlan = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&back).unwrap(), json);
    // The plan's query texts are the intent's, then the lightcone queries.
    assert_eq!(
        planned.plan.query_texts.len(),
        2 + planned.lightcone_query_indices.len()
    );
}

// ---------------------------------------------------------------------------
// The E6 drill with distinct counts kept at ingestion time by HLL (test plan
// `hll-distinct-ingest` §2.5, §2.6, §2.8).
// ---------------------------------------------------------------------------

/// The drill: q1 the top 10 hosts of `flows` by distinct destinations over
/// 1 h; q2 the distinct destinations per user of those hosts' `auth` rows
/// over 10 minutes; both at rel 0.05 δ 0.05.
const DRILL_DISTINCT: &str = "q1: ($Y, _) := SELECT host, count(DISTINCT dst) AS c FROM flows
    WHERE ts > $now - INTERVAL '1 hour' GROUP BY host ORDER BY c DESC LIMIT 10
    REQUIRE ERROR rel <= 0.05 DELTA 0.05, LATENCY <= 1000ms;
q2: SELECT user, count(DISTINCT dst) AS c FROM auth
    WHERE host IN $Y AND ts > $now - INTERVAL '10 minutes' GROUP BY user
    REQUIRE ERROR rel <= 0.05 DELTA 0.05, LATENCY <= 1000ms;
GROUP (q1, q2) LATENCY <= 2000ms;";

/// The E6 drill facts scaled to `hosts` hosts (x0.1: 1,000): `flows` 20
/// rows per second per host, `auth` 10 users per host at one row per 10 s
/// each, at most `max_distinct` distinct values per evaluation.
fn drill_data(hosts: u64, max_distinct: u64) -> DataWorkload {
    serde_json::from_value(serde_json::json!({
        "arrival": {"ingesting": {"rows_per_second": (20 * hosts + hosts) as f64, "max_out_of_order_ms": 2000}},
        "sources": {
            "flows": {"series_count": hosts, "sample_interval": 50,
                "distinct_values_per_label": {"host": hosts}, "rows_held": 72_000_000,
                "max_distinct_per_evaluation": max_distinct},
            "auth": {"series_count": 10 * hosts, "sample_interval": 10_000,
                "distinct_values_per_label": {"host": hosts, "user": 10 * hosts}, "rows_held": 6_000_000,
                "max_distinct_per_evaluation": max_distinct},
        },
    }))
    .unwrap()
}

async fn drill_planned(mode: IntentPlanningMode, data: &DataWorkload) -> (IntentPlan, f64) {
    planned_with(
        DRILL_DISTINCT,
        data,
        &IntentPlanningOptions {
            mode,
            ..Default::default()
        },
    )
    .await
}

/// Whether `node` keeps an HLL state at ingestion time across evaluations.
fn is_hll_kept_at_ingestion(
    node: &asap_types::plan::physical_asap_dag::PhysicalASAPDAGNode,
) -> bool {
    node.output_state.timing == ExecutionTiming::IngestionTime
        && matches!(node.lifetime, Lifetime::AcrossEvaluations(_))
        && serde_json::to_string(&node.payload)
            .unwrap()
            .contains("\"HLL\"")
}

/// The key columns (among `host`, `user`) of each HLL state `query_id`
/// reads that is kept at ingestion time.
fn hll_states_read(planned: &IntentPlan, query_id: &str) -> Vec<Vec<String>> {
    let q = round_query_of(planned, query_id);
    let dag = &planned.plan.dag;
    reached(dag, dag.roots[q.query_index])
        .into_iter()
        .filter(|n| is_hll_kept_at_ingestion(n))
        .map(|n| {
            n.output_schema
                .fields
                .iter()
                .map(|f| f.name.clone())
                .filter(|name| name == "host" || name == "user")
                .collect()
        })
        .collect::<BTreeSet<Vec<String>>>()
        .into_iter()
        .collect()
}

fn round_query_of<'a>(
    planned: &'a IntentPlan,
    query_id: &str,
) -> &'a asap_planner::intent::IntentRoundQuery {
    planned.intent_rounds[0]
        .queries
        .iter()
        .find(|q| q.query_id == query_id)
        .unwrap()
}

/// H7 (SIL I6): in the full mode of the drill, every node holding a `$Y`
/// placeholder runs at query time and is not kept, and no HLL state kept at
/// ingestion time holds a placeholder (the lightcone's (host, user) chain
/// is placeholder-free). Holds today vacuously (no HLL is kept).
#[tokio::test]
async fn sil_lightcone_filter_stays_query_time() {
    let (planned, _) =
        drill_planned(IntentPlanningMode::IntentFull, &drill_data(1_000, 10_000)).await;
    for node in &planned.plan.dag.nodes {
        if holds_placeholder(node) {
            assert_eq!(
                node.output_state.timing,
                ExecutionTiming::QueryTime,
                "node {}",
                node.id
            );
            assert!(
                !matches!(node.lifetime, Lifetime::AcrossEvaluations(_)),
                "node {}",
                node.id
            );
        }
        if is_hll_kept_at_ingestion(node) {
            assert!(
                !holds_placeholder(node),
                "HLL state {} holds a placeholder",
                node.id
            );
        }
    }
}

/// SIL I10 on the drill at x0.1: cost(full) ≤ cost(on demand) ≤ cost(query
/// at a time), and the full mode keeps a (host, user) HLL state at ingestion
/// time exactly when that makes it cheaper than on demand (the plan without
/// a lightcone).
#[tokio::test]
async fn modes_order_holds_for_drill() {
    let data = drill_data(1_000, 10_000);
    let (_, alone) = drill_planned(IntentPlanningMode::QueryAtATime, &data).await;
    let (_, on_demand) = drill_planned(IntentPlanningMode::IntentOnDemandHoles, &data).await;
    let (full, full_cost) = drill_planned(IntentPlanningMode::IntentFull, &data).await;
    let slack = 1e-9 * alone.max(1.0);
    assert!(
        full_cost <= on_demand + slack && on_demand <= alone + slack,
        "full {full_cost} <= on-demand {on_demand} <= alone {alone}"
    );
    let keeps_lightcone =
        hll_states_read(&full, "q2").contains(&vec!["host".to_string(), "user".to_string()]);
    assert_eq!(
        keeps_lightcone,
        full_cost < on_demand - slack,
        "full {full_cost} vs on-demand {on_demand}; (host, user) HLL kept: {keeps_lightcone}"
    );
}

/// §0 / §2.8 at x0.01 (100 hosts): in every mode q1 reads a per-host HLL
/// state kept at ingestion time (its 10 s chain and wider levels); q2 reads
/// no ingestion-time state in query-at-a-time and on-demand modes (its
/// IN-list is a hole), and in the full mode reads the lightcone's
/// (host, user) HLL state whenever the full mode is cheaper than on demand.
/// The full mode's plan compiles in the executor. Today q1 scans raw data
/// (no ranking contract, no HLL certificate).
#[tokio::test]
async fn drill_intent_keeps_hll_at_ingestion_per_mode() {
    let data = drill_data(100, 1_000);
    let host = || vec!["host".to_string()];
    let mut costs = BTreeMap::new();
    for mode in [
        IntentPlanningMode::QueryAtATime,
        IntentPlanningMode::IntentOnDemandHoles,
        IntentPlanningMode::IntentFull,
    ] {
        let (planned, cost) = drill_planned(mode, &data).await;
        costs.insert(format!("{mode:?}"), cost);
        assert_eq!(hll_states_read(&planned, "q1"), [host()], "{mode:?}: q1");
        if mode != IntentPlanningMode::IntentFull {
            assert!(hll_states_read(&planned, "q2").is_empty(), "{mode:?}: q2");
            continue;
        }
        let on_demand = costs["IntentOnDemandHoles"];
        if cost < on_demand * (1.0 - 1e-9) {
            assert!(
                hll_states_read(&planned, "q2")
                    .contains(&vec!["host".to_string(), "user".to_string()]),
                "full mode cheaper ({cost} < {on_demand}) without a (host, user) HLL lightcone"
            );
        }
        planned
            .plan
            .check_compiles()
            .expect("the executor compiles the full plan");
    }
}

// ---------------------------------------------------------------------------
// HLL kept for a distinct count per host at the E6 drill's target (rel 0.05,
// δ 0.05): over the whole result the δ splits over 10,000 hosts (5e-6 per
// host), below every measured failure probability, unless the source
// declares a per-host distinct bound that keeps HLL's sparse state exact;
// over each value (`SCOPE per_value`) each host gets δ 0.05.
// ---------------------------------------------------------------------------

/// q1 of the drill without its ranking: the distinct `dst` per host over
/// 1 h, at rel 0.05 δ 0.05 over `scope` (`""` for the default).
fn per_host_distinct(scope: &str) -> String {
    format!(
        "q1: SELECT host, count(DISTINCT dst) AS c FROM flows
    WHERE ts > $now - INTERVAL '1 hour' GROUP BY host
    REQUIRE ERROR rel <= 0.05 DELTA 0.05{scope}, LATENCY <= 1000ms;"
    )
}

/// The E6 x1 `flows` facts: 10,000 hosts each sampled every 500 ms (7,200
/// rows per host in 1 h), at most 100,000 distinct values per evaluation,
/// and `per_host_bound` (`max_distinct_per_group_per_evaluation` for
/// `host`) when given.
fn e6_flows(per_host_bound: Option<u64>) -> DataWorkload {
    let mut flows = serde_json::json!({"series_count": 10_000, "sample_interval": 500,
        "distinct_values_per_label": {"host": 10_000}, "rows_held": 72_000_000,
        "max_distinct_per_evaluation": 100_000});
    if let Some(bound) = per_host_bound {
        flows["max_distinct_per_group_per_evaluation"] = serde_json::json!({"host": bound});
    }
    serde_json::from_value(serde_json::json!({
        "arrival": {"ingesting": {"rows_per_second": 20_000.0, "max_out_of_order_ms": 2000}},
        "sources": {"flows": flows},
    }))
    .unwrap()
}

/// HLL's measured per-value accuracy (`accuracy/measured/hll_distinct.json`).
fn measured_hll() -> asap_planner::MeasuredSketchAccuracy {
    asap_planner::MeasuredSketchAccuracy::from_json(include_str!(
        "../../accuracy/measured/hll_distinct.json"
    ))
    .unwrap()
}

/// `queries` planned query at a time with HLL's measured accuracy.
async fn planned_measured(queries: &str, data: &DataWorkload) -> (IntentPlan, f64) {
    let intents = parse_intents(&intent_text(queries)).expect("a well-formed intent");
    let measured = measured_hll();
    let (plan, report) = plan_intents(
        &intents,
        &catalog(),
        data,
        PlanningModels::builtin().with_evidence(&measured),
        &IntentPlanningOptions::default(),
    )
    .await
    .expect("the intent plans");
    (plan, report.cost_per_second.expect("cost model 1"))
}

/// The precisions of the HLL states kept at ingestion time that `query_id`
/// reads.
fn hll_precisions_kept(planned: &IntentPlan, query_id: &str) -> BTreeSet<u64> {
    let q = round_query_of(planned, query_id);
    let dag = &planned.plan.dag;
    reached(dag, dag.roots[q.query_index])
        .into_iter()
        .filter(|n| is_hll_kept_at_ingestion(n))
        .filter_map(|n| {
            let payload = serde_json::to_string(&n.payload).unwrap();
            let (_, after) = payload.split_once("\"precision\":")?;
            let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

/// Without a per-host bound or a per-value scope, the whole-result δ 0.05
/// over 10,000 hosts is 5e-6 per host, below the measured table's smallest
/// δ: no HLL precision is certified, and q1 keeps no HLL state.
#[tokio::test]
async fn per_host_distinct_over_the_whole_result_keeps_no_hll() {
    let (planned, _) = planned_measured(&per_host_distinct(""), &e6_flows(None)).await;
    assert!(hll_precisions_kept(&planned, "q1").is_empty());
}

/// With at most 7,200 distinct `dst` per host declared, HLL's sparse state
/// is exact from precision 16 (m/8 = 8,192 ≥ 7,200), so q1 keeps a per-host
/// HLL chain at precision 16 at ingestion time over the whole result, at
/// a lower predicted cost than the plan without the bound.
#[tokio::test]
async fn per_host_bound_keeps_sparse_exact_hll() {
    let (_, unbounded_cost) = planned_measured(&per_host_distinct(""), &e6_flows(None)).await;
    let (planned, cost) = planned_measured(&per_host_distinct(""), &e6_flows(Some(7_200))).await;
    assert_eq!(hll_precisions_kept(&planned, "q1"), BTreeSet::from([16]));
    assert!(cost < unbounded_cost, "{cost} vs {unbounded_cost} unbounded");
}

/// With `SCOPE per_value` each host's count gets δ 0.05: q1 keeps a per-host
/// HLL chain at the least precision measured to meet rel 0.05 at δ 0.05
/// (13), at a lower predicted cost than over the whole result.
#[tokio::test]
async fn scope_per_value_keeps_measured_hll() {
    let (_, whole_result_cost) = planned_measured(&per_host_distinct(""), &e6_flows(None)).await;
    let (planned, cost) =
        planned_measured(&per_host_distinct(" SCOPE per_value"), &e6_flows(None)).await;
    assert_eq!(hll_precisions_kept(&planned, "q1"), BTreeSet::from([13]));
    assert!(cost < whole_result_cost, "{cost} vs {whole_result_cost} whole result");
}
