//! Exact summary state identified by Planner family, independent of keyed layout.
use super::increase::IncreaseAccumulator;
use super::moments::Moments;
use crate::summary_kernels::traits::{aggregate_core_object_methods, downcast_peer};
use crate::AggregateCore;
use planner_types::ir::schema::FieldDataType as SummaryFamilyType;
use planner_types::summary_type::{CounterReadout, ExactKind, ExactParams, VarianceReadout};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

type Error = Box<dyn std::error::Error + Send + Sync>;

/// One population's exact state: a fixed-size numeric record with no heap
/// allocation, so a column of them is one contiguous buffer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum ScalarState {
    Sum {
        sum: f64,
        compensation: f64,
        seen: bool,
    },
    Count(u64),
    Min(Option<f64>),
    Max(Option<f64>),
    Counter(Option<IncreaseAccumulator>),
    /// PromQL `irate`: the last two samples, `(time, value)`, the newer
    /// second. Samples arrive in increasing time.
    LastTwoSamples([Option<(i64, f64)>; 2]),
    /// A standard deviation's or variance's count, mean and sum of squared
    /// deviations.
    SumOfSquaredDeviations(Moments),
}

/// Both the family and population layout survive persistence. One counter
/// state answers both a `rate` and an `increase` evaluation (its
/// [`CounterReadout`]): both extrapolate the same sampled increase to the
/// evaluation range, as Prometheus' `extrapolatedRate` does.
///
/// Deserialization validates the payload against its declared family, so
/// deployments can persist this state with any serde format without mirroring
/// its shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "ExactPayload")]
pub struct ExactAccumulator {
    family: SummaryFamilyType,
    scalar: ScalarState,
    keyed: Option<HashMap<Vec<String>, ScalarState>>,
}

#[derive(Deserialize)]
struct ExactPayload {
    family: SummaryFamilyType,
    scalar: ScalarState,
    keyed: Option<HashMap<Vec<String>, ScalarState>>,
}

impl TryFrom<ExactPayload> for ExactAccumulator {
    type Error = String;

    fn try_from(payload: ExactPayload) -> Result<Self, String> {
        let empty = Self::new(payload.family, payload.keyed.is_some())?;
        let same_kind = |state: &ScalarState| {
            std::mem::discriminant(state) == std::mem::discriminant(&empty.scalar)
        };
        if !same_kind(&payload.scalar)
            || payload
                .keyed
                .iter()
                .flat_map(HashMap::values)
                .any(|s| !same_kind(s))
        {
            return Err("exact payload differs from its declared Planner family".into());
        }
        Ok(Self {
            scalar: payload.scalar,
            keyed: payload.keyed,
            ..empty
        })
    }
}

/// Planned evaluation of an exact summary. `lookback_ms` is the logical PromQL
/// counter window, ending `offset_ms` before the evaluation time (PromQL
/// `offset`); the evaluation range is resolved from them at run time.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExactEvaluation {
    pub statistic: ExactKind,
    /// For a `Counter` state, whether it reads `rate` or `increase`;
    /// `None` for every other state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counter_readout: Option<CounterReadout>,
    /// For a `SumOfSquaredDeviations` state, which variance or standard
    /// deviation it reads; `None` for every other state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variance_readout: Option<VarianceReadout>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookback_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub offset_ms: i64,
}

fn is_zero(ms: &i64) -> bool {
    *ms == 0
}

impl ExactAccumulator {
    /// Read one population. An empty MIN/MAX population reads as `None`.
    /// `range_ms` extrapolates a counter to that evaluation range, read as
    /// `counter_readout`; a sum of squared deviations is read as
    /// `variance_readout`.
    pub fn evaluation(
        &self,
        statistic: ExactKind,
        counter_readout: Option<CounterReadout>,
        variance_readout: Option<VarianceReadout>,
        range_ms: Option<(i64, i64)>,
        key: Option<&[String]>,
    ) -> Result<Option<f64>, Error> {
        if statistic != self.statistic() {
            return Err("evaluation differs from Planner exact family".into());
        }
        let state = match (&self.keyed, key) {
            (Some(states), Some(key)) => states.get(key).ok_or("unknown exact population")?,
            (None, None) => &self.scalar,
            _ => return Err("evaluation population differs from installed layout".into()),
        };
        state.evaluation(counter_readout, variance_readout, range_ms)
    }

    /// The earliest sample time of a counter state, over
    /// all its populations; `None` for an empty or non-counter state.
    /// Counter states merge pairwise in time order, so a merge of tumbling windows
    /// orders them by this first.
    pub fn earliest_sample_ms(&self) -> Option<i64> {
        std::iter::once(&self.scalar)
            .chain(self.keyed.iter().flat_map(HashMap::values))
            .filter_map(ScalarState::earliest_sample_ms)
            .min()
    }

    /// Exact integer count of an unkeyed Count state.
    pub fn count(&self) -> Option<u64> {
        match (&self.keyed, &self.scalar) {
            (None, ScalarState::Count(count)) => Some(*count),
            _ => None,
        }
    }

    /// Accumulate into run-local scratch state. Persistent input states remain
    /// immutable; a failed merge discards this scratch state.
    pub(crate) fn merge_from(&mut self, other: &Self) -> Result<(), Error> {
        if self.family != other.family || self.is_keyed() != other.is_keyed() {
            return Err("cannot merge different Planner families or layouts".into());
        }
        if let (Some(target), Some(source)) = (&mut self.keyed, &other.keyed) {
            for (key, state) in source {
                let combined = match target.get(key) {
                    Some(old) => merge_scalar(old, state)?,
                    None => state.clone(),
                };
                target.insert(key.clone(), combined);
            }
        } else {
            self.scalar = merge_scalar(&self.scalar, &other.scalar)?;
        }
        Ok(())
    }

    pub fn new(family: SummaryFamilyType, keyed: bool) -> Result<Self, String> {
        use ExactKind as K;
        use ExactParams as P;
        let scalar = match &family {
            SummaryFamilyType::ExactAggregate(K::Sum, P::Sum) => ScalarState::Sum {
                sum: 0.0,
                compensation: 0.0,
                seen: false,
            },
            SummaryFamilyType::ExactAggregate(K::Count, P::Count) => ScalarState::Count(0),
            SummaryFamilyType::ExactAggregate(K::Min, P::Min) => ScalarState::Min(None),
            SummaryFamilyType::ExactAggregate(K::Max, P::Max) => ScalarState::Max(None),
            SummaryFamilyType::ExactAggregate(K::Counter, P::Counter) => ScalarState::Counter(None),
            SummaryFamilyType::ExactAggregate(K::IRate, P::IRate) => {
                ScalarState::LastTwoSamples([None; 2])
            }
            SummaryFamilyType::ExactAggregate(
                K::SumOfSquaredDeviations,
                P::SumOfSquaredDeviations,
            ) => ScalarState::SumOfSquaredDeviations(Moments::default()),
            _ => return Err(format!("unsupported exact Planner family: {family:?}")),
        };
        Ok(Self {
            family,
            scalar,
            keyed: keyed.then(HashMap::new),
        })
    }

    pub fn family(&self) -> &SummaryFamilyType {
        &self.family
    }
    pub(crate) fn insufficient_counter_raw_data_samples(
        &self,
        statistic: ExactKind,
        key: Option<&[String]>,
    ) -> bool {
        if statistic != self.statistic() {
            return false;
        }
        let state = match (&self.keyed, key) {
            (Some(states), Some(key)) => states.get(key),
            (None, None) => Some(&self.scalar),
            _ => None,
        };
        state.is_some_and(ScalarState::insufficient_counter_raw_data_samples)
    }
    pub fn is_keyed(&self) -> bool {
        self.keyed.is_some()
    }

    pub fn update(&mut self, key: Option<&[String]>, value: f64, timestamp: i64) {
        let state = match (&mut self.keyed, key) {
            (Some(states), Some(key)) => states
                .entry(key.to_vec())
                .or_insert_with(|| self.scalar.clone()),
            (None, None) => &mut self.scalar,
            _ => panic!("exact update population layout differs from installed DAG"),
        };
        state.update(value, timestamp);
    }

    /// The unkeyed state of `family` holding `scalar`, read back from a state
    /// column.
    pub(crate) fn from_scalar(family: SummaryFamilyType, scalar: ScalarState) -> Self {
        Self {
            family,
            scalar,
            keyed: None,
        }
    }

    /// The unkeyed population's state; `None` for a keyed state.
    pub(crate) fn scalar(&self) -> Option<&ScalarState> {
        self.keyed.is_none().then_some(&self.scalar)
    }

    fn statistic(&self) -> ExactKind {
        statistic_of(&self.family)
    }
}

/// The statistic an exact `family` answers: its [`ExactKind`].
pub(crate) fn statistic_of(family: &SummaryFamilyType) -> ExactKind {
    match family {
        SummaryFamilyType::ExactAggregate(kind, _) => *kind,
        _ => unreachable!("validated exact family"),
    }
}

impl ScalarState {
    /// The empty state of an exact `family`.
    pub(crate) fn empty(family: &SummaryFamilyType) -> Result<Self, String> {
        Ok(ExactAccumulator::new(family.clone(), false)?.scalar)
    }

    /// Add one sample: `value` observed at `timestamp_ms`.
    pub(crate) fn update(&mut self, value: f64, timestamp_ms: i64) {
        match self {
            ScalarState::Sum {
                sum,
                compensation,
                seen,
            } => {
                compensated_add(sum, compensation, value);
                *seen = true;
            }
            ScalarState::Count(count) => {
                *count = count.checked_add(1).expect("exact count overflow")
            }
            ScalarState::Min(current) => {
                *current = Some(current.map_or(value, |old| old.min(value)))
            }
            ScalarState::Max(current) => {
                *current = Some(current.map_or(value, |old| old.max(value)))
            }
            ScalarState::Counter(current) => match current {
                Some(counter) => counter.update(value, timestamp_ms),
                None => {
                    *current = Some(IncreaseAccumulator::new(
                        value,
                        timestamp_ms,
                        value,
                        timestamp_ms,
                    ))
                }
            },
            ScalarState::LastTwoSamples([older, newer]) => {
                if newer.is_none_or(|(newest, _)| timestamp_ms > newest) {
                    *older = newer.replace((timestamp_ms, value));
                }
            }
            ScalarState::SumOfSquaredDeviations(moments) => moments.add(value),
        }
    }

    /// The population's value; `range_ms` extrapolates a counter, read as
    /// `counter_readout` (a counter needs one); a sum of squared deviations
    /// is read as `variance_readout` (it needs one, and no other state
    /// takes one). An empty MIN/MAX reads as `None`, as does a variance
    /// with no value or a sample variance with one (SQL's NULL).
    pub(crate) fn evaluation(
        &self,
        counter_readout: Option<CounterReadout>,
        variance_readout: Option<VarianceReadout>,
        range_ms: Option<(i64, i64)>,
    ) -> Result<Option<f64>, Error> {
        if let ScalarState::SumOfSquaredDeviations(moments) = self {
            let readout = variance_readout
                .ok_or("a sum of squared deviations is read with a variance readout")?;
            let variance = moments.variance(readout.population());
            return Ok(if readout.standard_deviation() {
                variance.map(f64::sqrt)
            } else {
                variance
            });
        }
        if variance_readout.is_some() {
            return Err("only a sum of squared deviations takes a variance readout".into());
        }
        match self {
            ScalarState::Sum {
                sum, compensation, ..
            } => Ok(Some(sum + compensation)),
            ScalarState::Count(count) => Ok(Some(*count as f64)),
            ScalarState::Min(value) | ScalarState::Max(value) => Ok(*value),
            ScalarState::Counter(Some(counter)) => {
                let readout =
                    counter_readout.ok_or("a counter evaluation needs a counter readout")?;
                counter
                    .extrapolated_value(range_ms, readout == CounterReadout::Rate)
                    .map(Some)
            }
            ScalarState::Counter(None) => Err("empty counter population".into()),
            ScalarState::LastTwoSamples([Some(previous), Some(last)]) => {
                Ok(super::increase::instant_rate(*previous, *last))
            }
            ScalarState::LastTwoSamples(_) => Err("irate population lacks two samples".into()),
            ScalarState::SumOfSquaredDeviations(_) => unreachable!("read above"),
        }
    }

    /// Whether a counter has fewer than two ordered samples (PromQL omits it).
    pub(crate) fn insufficient_counter_raw_data_samples(&self) -> bool {
        match self {
            ScalarState::Counter(None) => true,
            ScalarState::LastTwoSamples([older, _]) => older.is_none(),
            ScalarState::Counter(Some(counter)) => {
                counter.sample_count < 2
                    || counter.last_seen_timestamp == counter.starting_timestamp
            }
            _ => false,
        }
    }

    /// The earliest sample time of a counter; `None` otherwise.
    pub(crate) fn earliest_sample_ms(&self) -> Option<i64> {
        match self {
            ScalarState::Counter(Some(counter)) => Some(counter.starting_timestamp),
            _ => None,
        }
    }

    /// Whether two counter states' sample intervals overlap (share any time
    /// from first to last sample, ends included); false for other states
    /// and for an empty counter.
    pub(crate) fn overlaps_in_time(&self, other: &Self) -> bool {
        match (self, other) {
            (ScalarState::Counter(Some(a)), ScalarState::Counter(Some(b))) => {
                a.starting_timestamp <= b.last_seen_timestamp
                    && b.starting_timestamp <= a.last_seen_timestamp
            }
            _ => false,
        }
    }

    /// Whether a SUM saw no value (SQL reads it as NULL).
    pub(crate) fn is_empty_sum(&self) -> bool {
        matches!(self, ScalarState::Sum { seen: false, .. })
    }

    /// The exact count of a COUNT state.
    pub(crate) fn count(&self) -> Option<u64> {
        match self {
            ScalarState::Count(count) => Some(*count),
            _ => None,
        }
    }

    /// The merge of two states of one family.
    pub(crate) fn merge(&self, other: &Self) -> Result<Self, Error> {
        merge_scalar(self, other)
    }
}

// Kahan-Neumaier addition, clearing the correction when the running sum is infinite.
fn compensated_add(sum: &mut f64, compensation: &mut f64, value: f64) {
    let next = *sum + value;
    *compensation = if next.is_infinite() {
        0.0
    } else if sum.abs() >= value.abs() {
        *compensation + ((*sum - next) + value)
    } else {
        *compensation + ((value - next) + *sum)
    };
    *sum = next;
}

fn merge_scalar(left: &ScalarState, right: &ScalarState) -> Result<ScalarState, Error> {
    Ok(match (left, right) {
        (
            ScalarState::Sum {
                sum: a,
                compensation: ac,
                seen: a_seen,
            },
            ScalarState::Sum {
                sum: b,
                compensation: bc,
                seen: b_seen,
            },
        ) => {
            let (mut sum, mut compensation) = (*a, *ac);
            compensated_add(&mut sum, &mut compensation, *b);
            compensated_add(&mut sum, &mut compensation, *bc);
            ScalarState::Sum {
                sum,
                compensation,
                seen: *a_seen || *b_seen,
            }
        }
        (ScalarState::Count(a), ScalarState::Count(b)) => {
            ScalarState::Count(a.checked_add(*b).ok_or("exact count overflow")?)
        }
        (ScalarState::Min(a), ScalarState::Min(b)) => {
            ScalarState::Min(a.iter().chain(b).copied().reduce(f64::min))
        }
        (ScalarState::Max(a), ScalarState::Max(b)) => {
            ScalarState::Max(a.iter().chain(b).copied().reduce(f64::max))
        }
        (ScalarState::Counter(a), ScalarState::Counter(b)) => ScalarState::Counter(match (a, b) {
            (Some(a), Some(b)) => Some(IncreaseAccumulator::merge_pair(a, b)),
            (a, b) => a.clone().or_else(|| b.clone()),
        }),
        // The family has no sound merge (`FamilyCapability`): a tumbling
        // window does not keep the last two samples across its boundary.
        (ScalarState::LastTwoSamples(_), ScalarState::LastTwoSamples(_)) => {
            return Err("irate states do not merge".into())
        }
        (ScalarState::SumOfSquaredDeviations(a), ScalarState::SumOfSquaredDeviations(b)) => {
            ScalarState::SumOfSquaredDeviations(a.merge(b).ok_or("exact count overflow")?)
        }
        _ => return Err("exact scalar state families differ".into()),
    })
}

impl AggregateCore for ExactAccumulator {
    aggregate_core_object_methods!();
    fn merge_with(&self, other: &dyn AggregateCore) -> Result<Box<dyn AggregateCore>, Error> {
        let other = downcast_peer::<Self>(other, "merge requires Planner exact state")?;
        let mut merged = self.clone();
        merged.merge_from(other)?;
        Ok(Box::new(merged))
    }
    fn approx_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.keyed.as_ref().map_or(0, |m| {
                m.keys()
                    .map(|k| {
                        std::mem::size_of::<ScalarState>()
                            + k.iter().map(String::len).sum::<usize>()
                    })
                    .sum::<usize>()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    #[derive(Serialize)]
    struct Payload {
        family: SummaryFamilyType,
        scalar: ScalarState,
        keyed: Option<HashMap<Vec<String>, ScalarState>>,
    }

    fn decode(payload: &Payload) -> Result<ExactAccumulator, rmp_serde::decode::Error> {
        rmp_serde::from_slice(&rmp_serde::to_vec_named(payload).unwrap())
    }

    fn sum() -> SummaryFamilyType {
        SummaryFamilyType::ExactAggregate(ExactKind::Sum, ExactParams::Sum)
    }

    // Stored Sum preserves low-order increments across updates, persistence and tumbling-window merge.
    #[test]
    fn stored_sum_is_compensated() {
        let mut state = ExactAccumulator::new(sum(), false).unwrap();
        for value in [1e16, 1.0] {
            state.update(None, value, 0);
        }
        let bytes = rmp_serde::to_vec_named(&state).unwrap();
        let mut restored: ExactAccumulator = rmp_serde::from_slice(&bytes).unwrap();
        let mut negative = ExactAccumulator::new(sum(), false).unwrap();
        negative.update(None, -1e16, 1);
        restored.merge_from(&negative).unwrap();
        assert_eq!(
            restored
                .evaluation(ExactKind::Sum, None, None, None, None)
                .unwrap(),
            Some(1.0)
        );
    }

    // Infinite running sums retain IEEE behavior without a spurious NaN correction.
    #[test]
    fn compensated_sum_retains_infinity_rules() {
        let mut state = ExactAccumulator::new(sum(), false).unwrap();
        state.update(None, f64::INFINITY, 0);
        state.update(None, 1.0, 0);
        assert_eq!(
            state
                .evaluation(ExactKind::Sum, None, None, None, None)
                .unwrap(),
            Some(f64::INFINITY)
        );
        state.update(None, f64::NEG_INFINITY, 0);
        assert!(state
            .evaluation(ExactKind::Sum, None, None, None, None)
            .unwrap()
            .unwrap()
            .is_nan());
    }

    // A persisted exact state decodes back to the same family, layout and evaluation.
    #[test]
    fn serialized_state_round_trips() {
        let mut state = ExactAccumulator::new(sum(), true).unwrap();
        let key = ["a".to_string()];
        state.update(Some(&key), 2.5, 0);
        let bytes = rmp_serde::to_vec_named(&state).unwrap();
        let restored: ExactAccumulator = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(restored.family(), &sum());
        assert_eq!(
            restored
                .evaluation(ExactKind::Sum, None, None, None, Some(&key))
                .unwrap(),
            Some(2.5)
        );
    }

    // One counter state answers `rate` and `increase`: the increase
    // extrapolated to the range, and that per second; a counter evaluation
    // without a readout is an error. A state persisted under the family
    // names `Rate` or `Increase` (before they shared a state) is refused.
    #[test]
    fn one_counter_state_answers_rate_and_increase() {
        let counter = SummaryFamilyType::exact(ExactKind::Counter);
        let mut state = ExactAccumulator::new(counter.clone(), false).unwrap();
        for (time, value) in [(10_000, 5.), (20_000, 8.), (30_000, 2.), (40_000, 6.)] {
            state.update(None, value, time);
        }
        let read = |state: &ExactAccumulator, readout| {
            state
                .evaluation(
                    ExactKind::Counter,
                    Some(readout),
                    None,
                    Some((0, 60_000)),
                    None,
                )
                .unwrap()
                .unwrap()
        };
        let increase = read(&state, CounterReadout::Increase);
        let rate = read(&state, CounterReadout::Rate);
        // 3 + 2 (after the reset) + 4 over 30 s, extrapolated 10 s back to
        // the range start (within 1.1 sample intervals) and half an
        // interval (5 s) forward: 9 × 45 / 30 = 13.5, 0.225 per second of
        // the 60 s range.
        assert!((increase - 13.5).abs() < 1e-12, "{increase}");
        assert!((rate - 0.225).abs() < 1e-12, "{rate}");
        assert!(state
            .evaluation(ExactKind::Counter, None, None, Some((0, 60_000)), None)
            .is_err());
        let json = serde_json::to_string(&state).unwrap();
        for old_name in ["Rate", "Increase"] {
            let old = json.replace(
                r#"["Counter","Counter"]"#,
                &format!(r#"["{old_name}","{old_name}"]"#),
            );
            assert_ne!(old, json);
            assert!(serde_json::from_str::<ExactAccumulator>(&old).is_err());
        }
    }

    // Decoding rejects population states that differ from the declared family.
    #[test]
    fn decode_rejects_state_of_another_family() {
        let scalar = Payload {
            family: sum(),
            scalar: ScalarState::Count(3),
            keyed: None,
        };
        assert!(decode(&scalar).is_err());
        let key = vec!["a".to_string()];
        let keyed = Payload {
            family: sum(),
            scalar: ScalarState::Sum {
                sum: 0.0,
                compensation: 0.0,
                seen: false,
            },
            keyed: Some(HashMap::from([(key, ScalarState::Max(Some(1.0)))])),
        };
        assert!(decode(&keyed).is_err());
    }

    // Decoding rejects families that have no exact Planner state.
    #[test]
    fn decode_rejects_unsupported_family() {
        let payload = Payload {
            family: SummaryFamilyType::ExactAggregate(ExactKind::Sum, ExactParams::Count),
            scalar: ScalarState::Sum {
                sum: 0.0,
                compensation: 0.0,
                seen: false,
            },
            keyed: None,
        };
        assert!(decode(&payload).is_err());
    }

    fn moments() -> SummaryFamilyType {
        SummaryFamilyType::exact(ExactKind::SumOfSquaredDeviations)
    }

    const READOUTS: [VarianceReadout; 4] = [
        VarianceReadout::SampleVariance,
        VarianceReadout::PopulationVariance,
        VarianceReadout::SampleStdDev,
        VarianceReadout::PopulationStdDev,
    ];

    /// One sum-of-squared-deviations state over `values`.
    fn moments_of(values: impl IntoIterator<Item = f64>) -> ExactAccumulator {
        let mut state = ExactAccumulator::new(moments(), false).unwrap();
        for value in values {
            state.update(None, value, 0);
        }
        state
    }

    fn read(state: &ExactAccumulator, readout: VarianceReadout) -> Option<f64> {
        state
            .evaluation(
                ExactKind::SumOfSquaredDeviations,
                None,
                Some(readout),
                None,
                None,
            )
            .unwrap()
    }

    fn merged(a: &ExactAccumulator, b: &ExactAccumulator) -> ExactAccumulator {
        let mut merged = a.clone();
        merged.merge_from(b).unwrap();
        merged
    }

    /// `n` values `1e9 + k / 1024` with `k` a pseudo-random integer in
    /// [-1024, 1024]: a mean of about 1e9 and a variance of about 1/3, each
    /// value exact in an f64. Also the `k`s, for the exact variance.
    fn large_mean_small_variance(n: usize) -> (Vec<f64>, Vec<i64>) {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let ks: Vec<i64> = (0..n)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((seed >> 33) % 2_049) as i64 - 1_024
            })
            .collect();
        let values = ks.iter().map(|&k| 1e9 + k as f64 / 1_024.0).collect();
        (values, ks)
    }

    /// The exact variance of `1e9 + k / 1024` over `ks`, by integer
    /// arithmetic (the shift by 1e9 does not change it): `(n Σk² − (Σk)²) /
    /// (n · divisor) / 1024²`, rounded once to f64.
    fn exact_variance(ks: &[i64], population: bool) -> f64 {
        let n = ks.len() as i128;
        let sum: i128 = ks.iter().map(|&k| k as i128).sum();
        let sum_of_squares: i128 = ks.iter().map(|&k| (k as i128) * (k as i128)).sum();
        let divisor = if population { n } else { n - 1 };
        let numerator = n * sum_of_squares - sum * sum;
        numerator as f64 / (n * divisor) as f64 / (1_024.0 * 1_024.0)
    }

    fn assert_close(actual: f64, expected: f64, relative: f64, what: &str) {
        assert!(
            (actual - expected).abs() <= relative * expected.abs(),
            "{what}: {actual} vs {expected}"
        );
    }

    // Adversarial data, a mean of 1e9 and a variance of 1/3, built in four
    // tumbling windows and merged: every readout matches the exact variance
    // (integer arithmetic) to 1e-6. Welford's relative error grows as
    // ε · mean / σ (here 2.2e-16 · 1.7e9 ≈ 4e-7: each deviation is taken
    // from a mean rounded to its ulp, 1.2e-7), the same as the raw
    // `Aggregate`'s, which updates alike. The naive formula over the same values,
    // (Σx² − (Σx)²/n) / (n − 1), even with compensated sums, is off by more
    // than 1%: Σx² is about 1e22, so its rounding alone swamps n · 1/3.
    #[test]
    fn merged_variance_matches_exact_two_pass_on_a_large_mean_and_small_variance() {
        let (values, ks) = large_mean_small_variance(10_000);
        let windows: Vec<ExactAccumulator> = values
            .chunks(2_500)
            .map(|window| moments_of(window.iter().copied()))
            .collect();
        let mut state = windows[0].clone();
        for window in &windows[1..] {
            state.merge_from(window).unwrap();
        }
        for population in [false, true] {
            let exact = exact_variance(&ks, population);
            let (variance, stddev) = if population {
                (
                    VarianceReadout::PopulationVariance,
                    VarianceReadout::PopulationStdDev,
                )
            } else {
                (
                    VarianceReadout::SampleVariance,
                    VarianceReadout::SampleStdDev,
                )
            };
            assert_close(read(&state, variance).unwrap(), exact, 1e-6, "variance");
            assert_close(read(&state, stddev).unwrap(), exact.sqrt(), 1e-6, "stddev");
        }
        let (mut sum, mut sum_compensation) = (0.0, 0.0);
        let (mut squares, mut squares_compensation) = (0.0, 0.0);
        for &value in &values {
            compensated_add(&mut sum, &mut sum_compensation, value);
            compensated_add(&mut squares, &mut squares_compensation, value * value);
        }
        let n = values.len() as f64;
        let (sum, squares) = (sum + sum_compensation, squares + squares_compensation);
        let naive = (squares - sum * sum / n) / (n - 1.0);
        let exact = exact_variance(&ks, false);
        assert!(
            (naive - exact).abs() > 0.01 * exact,
            "naive {naive} vs exact {exact}"
        );
    }

    // Chan's merge is associative and has the empty state as identity, to
    // rounding: three states of different sizes and means merged either way
    // round, and the state of all values built in one pass, read alike to
    // 1e-12 for every readout; merging an empty state changes nothing.
    #[test]
    fn merge_is_associative_and_matches_one_pass() {
        let a: Vec<f64> = (0..37).map(|i| 1e6 + f64::from(i) * 0.25).collect();
        let b: Vec<f64> = (0..5).map(|i| -3.0 + f64::from(i * i)).collect();
        let c: Vec<f64> = (0..101).map(|i| 1e-3 * f64::from(i % 7)).collect();
        let [sa, sb, sc] = [&a, &b, &c].map(|values| moments_of(values.iter().copied()));
        let left = merged(&merged(&sa, &sb), &sc);
        let right = merged(&sa, &merged(&sb, &sc));
        let one_pass = moments_of(a.iter().chain(&b).chain(&c).copied());
        let empty = moments_of([]);
        for readout in READOUTS {
            let expected = read(&one_pass, readout).unwrap();
            assert_close(read(&left, readout).unwrap(), expected, 1e-12, "left");
            assert_close(read(&right, readout).unwrap(), expected, 1e-12, "right");
            assert_eq!(read(&merged(&sa, &empty), readout), read(&sa, readout));
            assert_eq!(read(&merged(&empty, &sa), readout), read(&sa, readout));
        }
    }

    // SQL semantics: no value reads NULL (`None`) for every readout; one
    // value has population variance and stddev 0 and no sample variance
    // or stddev (NULL); 1, 2 and 4 have population variance 14/9 and
    // sample variance 7/3, and their square roots.
    #[test]
    fn sample_and_population_readouts_follow_sql() {
        let empty = moments_of([]);
        for readout in READOUTS {
            assert_eq!(read(&empty, readout), None, "{readout:?}");
        }
        let one = moments_of([5.0]);
        assert_eq!(read(&one, VarianceReadout::PopulationVariance), Some(0.0));
        assert_eq!(read(&one, VarianceReadout::PopulationStdDev), Some(0.0));
        assert_eq!(read(&one, VarianceReadout::SampleVariance), None);
        assert_eq!(read(&one, VarianceReadout::SampleStdDev), None);
        let three = moments_of([1.0, 2.0, 4.0]);
        for (readout, expected) in [
            (VarianceReadout::PopulationVariance, 14.0 / 9.0),
            (VarianceReadout::SampleVariance, 7.0 / 3.0),
            (VarianceReadout::PopulationStdDev, (14.0f64 / 9.0).sqrt()),
            (VarianceReadout::SampleStdDev, (7.0f64 / 3.0).sqrt()),
        ] {
            assert_close(read(&three, readout).unwrap(), expected, 1e-15, "1, 2, 4");
        }
    }

    // A NaN or infinite value makes every readout NaN, as Prometheus'
    // `stdvar_over_time` gives.
    #[test]
    fn a_nan_or_infinite_value_reads_nan() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let state = moments_of([1.0, bad, 3.0]);
            for readout in READOUTS {
                assert!(read(&state, readout).unwrap().is_nan(), "{bad} {readout:?}");
            }
        }
    }

    // The state is read only with a variance readout, and a variance
    // readout reads no other state; it survives persistence.
    #[test]
    fn a_variance_readout_reads_only_the_sum_of_squared_deviations() {
        let state = moments_of([1.0, 2.0, 4.0]);
        let kind = ExactKind::SumOfSquaredDeviations;
        assert!(state.evaluation(kind, None, None, None, None).is_err());
        let mut plain_sum = ExactAccumulator::new(sum(), false).unwrap();
        plain_sum.update(None, 1.0, 0);
        assert!(plain_sum
            .evaluation(
                ExactKind::Sum,
                None,
                Some(VarianceReadout::SampleVariance),
                None,
                None
            )
            .is_err());
        let bytes = rmp_serde::to_vec_named(&state).unwrap();
        let restored: ExactAccumulator = rmp_serde::from_slice(&bytes).unwrap();
        for readout in READOUTS {
            assert_eq!(read(&restored, readout), read(&state, readout));
        }
    }
}
