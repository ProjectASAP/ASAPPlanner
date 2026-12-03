//! Planning a SIL intent ([`plan_intents`]): lower each intent's queries
//! to one `PlanningWorkload` (placeholder IN-lists sized by the planner's
//! own estimate of each upstream's result rows), plan it, and say how a
//! data plane runs the plan round by round ([`IntentRound`]).

use std::collections::BTreeMap;

use asap_frontend_sil::{HolePosition, Intent, IntentGroupLatencyBound, SilError};
use asap_types::accuracy::AccuracyTarget;
use asap_types::ir::scalar::expr_ir::ScalarValue;
use asap_types::plan::physical_asap_dag::PhysicalASAPNodeId;
use asap_types::workload::{DataWorkload, PlanningWorkload};
use serde::{Deserialize, Serialize};

use crate::{InstallablePlan, PlanError, PlanningModels, SelectedPlanReport, SqlCatalog};

/// How much of the intent the planner sees at once (the "value of the
/// intent" comparison).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentPlanningMode {
    /// Each query planned alone: no state shared across queries; a
    /// hole-dependent part runs at query time.
    QueryAtATime,
    /// The queries planned together (sharing allowed), but a
    /// hole-dependent part runs at query time: no state kept for every
    /// value a hole may take.
    IntentOnDemandHoles,
    /// The queries planned together, and a state covering every value a
    /// hole may take (its lightcone) may be kept when cheaper.
    #[default]
    IntentFull,
}

/// The planning inputs of an intent besides its text.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IntentPlanningOptions {
    /// Default [`IntentPlanningMode::IntentFull`].
    pub mode: IntentPlanningMode,
    /// Trigger rates replacing the text's `WITH RATE`, by query id (a
    /// sensitivity sweep); each in (0, 1].
    pub trigger_rate_overrides: BTreeMap<String, f64>,
}

/// The planned intent: the plan and how to run it in rounds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentPlan {
    pub planning_mode: IntentPlanningMode,
    /// The selected plan, as `plan_installable` returns it.
    pub plan: InstallablePlan,
    /// Plan queries the planner added (lightcone queries), which a round
    /// never issues.
    pub lightcone_query_indices: Vec<usize>,
    /// One per intent, in program order.
    pub intent_rounds: Vec<IntentRound>,
}

/// How one intent runs: every `round_interval_ms`, its queries in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentRound {
    pub intent_name: String,
    /// Time between rounds, ms.
    pub round_interval_ms: u64,
    /// Rounds run at multiples of the interval plus this, ms; 0.
    pub round_phase_ms: u64,
    /// In the order a round runs them.
    pub queries: Vec<IntentRoundQuery>,
    pub group_latency_ms: Vec<IntentGroupLatencyBound>,
}

/// One query of a round.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentRoundQuery {
    pub query_id: String,
    /// Its position in `plan.query_texts` and `plan.dag.roots`.
    pub query_index: usize,
    /// `plan.dag.roots[query_index]`; `None` before planning.
    pub plan_root: Option<PhysicalASAPNodeId>,
    /// The variable each result column binds; `None` for `_`.
    pub output_variables: Vec<Option<String>>,
    pub depends_on: Vec<VariableDependency>,
    pub bind_slots: Vec<BindSlot>,
    /// Effective trigger rate: its own times the smallest upstream's.
    pub rate: f64,
    /// The rate the plan was costed with: once every `1 / planned_rate`
    /// rounds.
    pub planned_rate: f64,
    pub when_condition: Option<String>,
    /// Whether an empty bound set skips it (true iff it reads a variable).
    pub skip_if_empty: bool,
    pub accuracy: AccuracyTarget,
    pub max_latency_ms: Option<f64>,
}

/// A variable a query reads and where it comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VariableDependency {
    pub variable: String,
    pub upstream_query_id: String,
    /// The upstream result column it binds.
    pub output_position: usize,
}

/// One hole of a query as it is in the plan: the placeholder literals to
/// replace each round, and the query-time plan nodes holding them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindSlot {
    pub variable: String,
    pub position: HolePosition,
    /// `|$x|` the plan was costed with (an upper bound).
    pub planned_value_count: u64,
    pub placeholder_values: Vec<ScalarValue>,
    /// Empty before planning.
    pub plan_node_ids: Vec<PhysicalASAPNodeId>,
}

/// An intent lowered for planning: the workload and the rounds, without
/// plan node ids.
#[derive(Debug, Clone, PartialEq)]
pub struct LoweredIntents {
    pub workload: PlanningWorkload,
    pub lightcone_query_indices: Vec<usize>,
    pub intent_rounds: Vec<IntentRound>,
}

/// Why an intent cannot be planned.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum IntentError {
    /// Bad input: the text.
    #[error(transparent)]
    Sil(#[from] SilError),
    /// Bad input: a query does not lower.
    #[error("query {query_id}: {source}")]
    Lowering {
        query_id: String,
        source: asap_frontend_sql::SqlError,
    },
    /// Bad input: neither the planner nor `KEYS ~n` bounds `$variable`.
    #[error("the size of ${variable} is unknown: declare the binder's KEYS ~n or its keys' distinct values")]
    BindingSizeUnknown { variable: String },
    /// Bad input: `$variable` may hold more values than a plan takes.
    #[error("${variable} may hold {values} values, more than {max}")]
    BindingTooLarge {
        variable: String,
        values: u64,
        max: u64,
    },
    /// Bad input: a comparison reads a variable that may hold several values.
    #[error("query {query_id} compares with ${variable}, which may hold {values} values")]
    ScalarHoleNeedsOneRow {
        query_id: String,
        variable: String,
        values: u64,
    },
    /// Unsupported: a variable of a type no placeholder is made for.
    #[error("${variable} has type {data_type}, not Utf8, Int64 or Float64")]
    UnsupportedVariableType { variable: String, data_type: String },
    /// Bad input: a rate override outside (0, 1] or for an unknown query.
    #[error("trigger rate override: {0}")]
    InvalidRateOverride(String),
    /// Planning failed.
    #[error(transparent)]
    Plan(#[from] PlanError),
    /// Internal bug: a placeholder is read before query time.
    #[error("internal: plan node {node} reads a placeholder of ${variable} before query time")]
    HoleReadBeforeQueryTime {
        node: PhysicalASAPNodeId,
        variable: String,
    },
}

/// Lower `intents` over `catalog`'s tables and `data`'s facts.
pub async fn lower_intents(
    intents: &[Intent],
    catalog: &SqlCatalog,
    data: &DataWorkload,
    options: &IntentPlanningOptions,
) -> Result<LoweredIntents, IntentError> {
    let _ = (intents, catalog, data, options);
    unimplemented!("intent lowering: implementation commit")
}

/// Lower and plan `intents` (see the module doc); the report is
/// `selected_plan_report`'s.
pub async fn plan_intents(
    intents: &[Intent],
    catalog: &SqlCatalog,
    data: &DataWorkload,
    models: PlanningModels<'_>,
    options: &IntentPlanningOptions,
) -> Result<(IntentPlan, SelectedPlanReport), IntentError> {
    let _ = (intents, catalog, data, models, options);
    unimplemented!("intent planning: implementation commit")
}
