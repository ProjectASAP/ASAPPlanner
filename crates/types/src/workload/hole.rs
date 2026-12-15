//! The holes a workload declares: each hole's domain, known at planning
//! time, and who binds it. The IR names a hole only by its [`HoleId`]; its
//! domain is declared here, once.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ir::operator::arguments::Reduction;
use crate::ir::operator::AggIntent;
use crate::ir::schema::Schema;
use crate::ir::HoleId;

use super::{QueryWorkloadEntry, WorkloadError};

/// One hole a query reads.
///
/// Example: `host IN $Y` in intent `triage`, `$Y` bound by query 0's
/// top 3 hosts: `{ id: "triage.Y", domain: Relation { schema: [host Utf8],
/// max_rows: 3, expected_rows: None }, bound_by:
/// Upstream { query_index: 0, output_positions: [1] } }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hole {
    pub id: HoleId,
    pub domain: HoleDomain,
    pub bound_by: HoleSource,
}

/// The values a hole may hold.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HoleDomain {
    /// A row hole: a relation of `schema` (every column non-null: the
    /// binder drops NULLs), at most `max_rows` rows per binding.
    /// `host IN $Y`, `(host, port) IN $Y`, `bytes > $T` (one row).
    Relation {
        schema: Schema,
        max_rows: u64,
        expected_rows: Option<u64>,
    },
    /// An operator hole: finitely many values, each with the probability
    /// that the asker picks it. Window ranges, quantile levels, top-k sizes.
    Choice { alternatives: Vec<WeightedValue> },
}

/// One alternative of a [`HoleDomain::Choice`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeightedValue {
    pub value: HoleValue,
    /// In (0, 1]; a choice's probabilities add to 1.
    pub probability: f64,
}

/// A value an operator hole may take, typed by the `Slot` it fills.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HoleValue {
    /// `TimeRange.range`.
    Range(Duration),
    /// `Aggregate.reduction`.
    Reduction(Reduction),
    /// One of `Aggregate.measures`.
    Measure(AggIntent),
    /// `Quantile.q`.
    QuantileLevel(f64),
    /// `TopK.k` or `Limit.n`.
    RowCount(usize),
}

/// Who binds a hole, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HoleSource {
    /// Each round, from the result of query `query_index`
    /// (`QueryWorkload::entries` order, before the reader), the columns
    /// at `output_positions` of its plan root's output.
    Upstream {
        query_index: usize,
        output_positions: Vec<usize>,
    },
    /// Each time the query is asked, by the asker (a SIL weighted choice).
    Asker,
}

/// Checks the holes of `entries` (in `QueryWorkload::entries` order): one
/// id is declared identically by every entry that reads it, an upstream
/// comes before its reader, and each domain is valid. A choice has at least
/// one alternative, no value twice, and probabilities in (0, 1] that add to
/// 1; a relation has a row bound of at least 1 and at least its expected
/// rows, and an upstream binds one output position per relation column.
pub(crate) fn validate_holes(
    entries: impl Iterator<Item = QueryWorkloadEntry>,
) -> Result<(), WorkloadError> {
    let mut declared: BTreeMap<HoleId, Hole> = BTreeMap::new();
    for (query_index, entry) in entries.enumerate() {
        for hole in entry.holes {
            let name = || hole.id.0.clone();
            let invalid = |reason: &str| WorkloadError::InvalidHoleDomain {
                hole: name(),
                reason: reason.to_string(),
            };
            if let HoleSource::Upstream {
                query_index: upstream,
                ..
            } = hole.bound_by
            {
                if upstream >= query_index {
                    return Err(WorkloadError::HoleUpstreamNotBefore {
                        hole: name(),
                        query_index,
                        upstream_query_index: upstream,
                    });
                }
            }
            match &hole.domain {
                HoleDomain::Choice { alternatives } => {
                    if alternatives.is_empty() {
                        return Err(invalid("a choice has no alternative"));
                    }
                    if alternatives
                        .iter()
                        .any(|a| !(a.probability > 0.0 && a.probability <= 1.0))
                    {
                        return Err(invalid("a probability is outside (0, 1]"));
                    }
                    let total: f64 = alternatives.iter().map(|a| a.probability).sum();
                    if (total - 1.0).abs() > 1e-9 {
                        return Err(invalid("the probabilities do not add to 1"));
                    }
                    for (index, alternative) in alternatives.iter().enumerate() {
                        if alternatives[..index]
                            .iter()
                            .any(|other| other.value == alternative.value)
                        {
                            return Err(invalid("a value is listed twice"));
                        }
                    }
                }
                HoleDomain::Relation {
                    schema,
                    max_rows,
                    expected_rows,
                } => {
                    if *max_rows == 0 {
                        return Err(invalid("max_rows is 0"));
                    }
                    if expected_rows.is_some_and(|expected| expected > *max_rows) {
                        return Err(invalid("expected_rows is above max_rows"));
                    }
                    if let HoleSource::Upstream {
                        output_positions, ..
                    } = &hole.bound_by
                    {
                        if output_positions.len() != schema.fields.len() {
                            return Err(invalid("one output position per relation column"));
                        }
                    }
                }
            }
            match declared.get(&hole.id) {
                Some(first) if *first != hole => {
                    return Err(WorkloadError::HoleDeclaredDifferently { hole: name() })
                }
                Some(_) => {}
                None => {
                    declared.insert(hole.id.clone(), hole);
                }
            }
        }
    }
    Ok(())
}
