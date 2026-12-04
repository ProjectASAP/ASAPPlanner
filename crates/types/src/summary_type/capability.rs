//! The summary-type capability table: what each summary type can do, keyed
//! by its [`FieldDataType`] (family and algorithm).
//!
//! The IR stays permissive: a `SummaryMerge` over any state type is
//! structurally valid. The planner rules and the executor consult this
//! table to decide whether a composition is sound. It is the one source of
//! which statistic a summary type answers: the IR's `SummaryEstimate`
//! validation, the executor's evaluation check and its supported-summary
//! list all read it. One row per summary type says
//! how the inputs of a merge must relate ([`MergeInputRule`]) and which
//! statistics ([`StatisticKind`]) one state answers, each with the error of
//! that readout from a merged state ([`MergedError`]), so one state can
//! serve every consumer whose statistic it answers.
//!
//! A sketch algorithm's row is `asap_sketchlib`'s
//! ([`SketchAlgorithm::capability`]), read unchanged: the algorithm,
//! statistic and merged-error vocabulary is the library's. The planner
//! writes the rows of the exact accumulators, which the library does not
//! have. Which readouts an executor evaluates is its own declaration
//! (`DeploymentCapabilities::supported_summaries`), not this table's.

use super::{
    ExactKind, SamplingKind, SamplingParams, SketchAlgorithm, SketchStatistic, StatModelKind,
    StatModelParams, WaveletKind, WaveletParams,
};
use crate::ir::schema::FieldDataType;
pub use asap_sketchlib::{MergedError, StatisticKind};

/// What one summary type can do: its row of the capability table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SummaryTypeCapability {
    /// How the inputs of a merge of the family's states must relate; `None`
    /// when the family has no sound merge.
    pub merge_inputs: Option<MergeInputRule>,
    /// Each statistic one state of the family answers, whatever its
    /// parameters, with the error of that readout from a merged state (read
    /// only when `merge_inputs` is set). Empty for a family read only as a
    /// finalized value (exact accumulators, whose merged state is exact) or
    /// one not listed.
    pub(crate) readouts: &'static [(StatisticKind, MergedError)],
}

/// One sketch summary type a deployment's executor can build, with the
/// readouts it can answer from its state: an entry of
/// `DeploymentCapabilities::supported_summaries`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupportedSummary {
    /// The summary type the executor can build.
    pub summary_type: SketchAlgorithm,
    /// The statistics it can answer from one state of the summary type.
    pub readouts: Vec<StatisticKind>,
}

impl SketchStatistic {
    /// The kind of statistic this is.
    pub fn kind(&self) -> StatisticKind {
        match self {
            Self::PointCount { value: None, .. } => StatisticKind::Total,
            Self::PointCount { value: Some(_), .. } => StatisticKind::ItemFrequency,
            Self::Quantile { .. } => StatisticKind::Quantile,
            Self::Cardinality => StatisticKind::Distinct,
            Self::FrequencyL2 => StatisticKind::FrequencyL2,
            Self::FrequencyEntropy => StatisticKind::FrequencyEntropy,
            Self::TopK { .. } => StatisticKind::TopK,
        }
    }
}

/// How the inputs of a merge must relate for the result to keep the
/// family's guarantee: `asap_sketchlib`'s [`asap_sketchlib::MergeInputRule`]
/// plus [`Self::DisjointInTime`] for the exact counter accumulators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeInputRule {
    /// No row in two inputs: the family counts a shared row twice.
    Disjoint,
    /// The inputs' time windows do not overlap. Counter states join
    /// consecutive windows in time order, so inputs that are disjoint only
    /// by a value predicate would interleave in time.
    DisjointInTime,
    /// Inputs may share rows: the merge is idempotent.
    MayOverlap,
}

impl From<asap_sketchlib::MergeInputRule> for MergeInputRule {
    fn from(rule: asap_sketchlib::MergeInputRule) -> Self {
        match rule {
            asap_sketchlib::MergeInputRule::Disjoint => Self::Disjoint,
            asap_sketchlib::MergeInputRule::MayOverlap => Self::MayOverlap,
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl SummaryTypeCapability {
    /// Each statistic one state of the family answers, with the error of
    /// that readout from a merged state.
    pub fn readouts(&self) -> &'static [(StatisticKind, MergedError)] {
        self.readouts
    }
}

impl SummaryTypeCapability {
    /// Whether a rollup may merge different groups' states of
    /// `summary_type`: its merge takes disjoint or overlapping inputs, and
    /// each group has its own state. Counter states merge consecutive
    /// windows of one series; a summary type without a merge merges nothing;
    /// a Hydra's groups share one state.
    pub fn merges_groups(summary_type: &FieldDataType) -> bool {
        matches!(
            Self::of(summary_type).merge_inputs,
            Some(MergeInputRule::Disjoint | MergeInputRule::MayOverlap)
        ) && !Self::shares_one_state_across_groups(summary_type)
    }

    /// Whether a point count or top-k read from a state of `summary_type`
    /// may have a sign the weights it was updated with do not: a median of
    /// signed counters (Count Sketch, UnivMon and their variants) can be
    /// negative over non-negative weights; an overestimating counter
    /// (Count-Min) or an exact count cannot. Every algorithm is listed, so
    /// one `asap_sketchlib` adds fails to compile here until it is placed.
    /// `asap_sketchlib`'s `experimental` algorithms are not listed: the
    /// planner does not build it with that feature, as `parameter_list`
    /// does not.
    pub(crate) fn point_counts_may_flip_sign(summary_type: &FieldDataType) -> bool {
        use SketchAlgorithm as A;
        let FieldDataType::Sketch(algorithm) = summary_type else {
            return false;
        };
        match algorithm {
            A::CountSketch
            | A::CountSketchFold
            | A::CountSketchWithHeap
            | A::CountSketchWithL2Norm
            | A::CountSketchWithSpaceSaving
            | A::HydraCountSketch
            | A::UnivMon
            | A::UnivMonQ
            | A::UnivMonTwoTier
            | A::HydraUnivMon => true,
            A::CountMinSketch
            | A::CountMinSketchWithHeap
            | A::CountMinSketchWithSpaceSaving
            | A::CountMinSketchFold
            | A::HydraCountMinSketch
            | A::HLL
            | A::HLLHip
            | A::KMV
            | A::KLL
            | A::KLLDynamic
            | A::HydraKLL
            | A::HydraHLL
            | A::DDSketch
            | A::SpaceSaving
            | A::ElasticSketch
            | A::CocoSketch
            | A::Bloom
            | A::SetAggregator => false,
        }
    }

    /// Whether `summary_type` is a Hydra algorithm: one structure shared by
    /// every group, not one state per group.
    pub fn shares_one_state_across_groups(summary_type: &FieldDataType) -> bool {
        use SketchAlgorithm as A;
        matches!(
            summary_type,
            FieldDataType::Sketch(
                A::HydraCountMinSketch
                    | A::HydraCountSketch
                    | A::HydraKLL
                    | A::HydraHLL
                    | A::HydraUnivMon
            )
        )
    }

    /// Whether one state of the family answers `statistic`.
    pub fn answers(&self, statistic: &SketchStatistic) -> bool {
        self.readout(statistic).is_some()
    }

    /// The error of `statistic` read from a merged state of this family;
    /// `None` when the family has no sound merge or does not answer
    /// `statistic`.
    pub fn merged_error(&self, statistic: &SketchStatistic) -> Option<MergedError> {
        self.merge_inputs.and(self.readout(statistic))
    }

    /// The table entry of `statistic`'s kind: its merged error.
    fn readout(&self, statistic: &SketchStatistic) -> Option<MergedError> {
        let kind = statistic.kind();
        self.readouts
            .iter()
            .find(|(answered, _)| *answered == kind)
            .map(|&(_, error)| error)
    }

    /// The capability of `summary_type`. Summary types not listed have no
    /// capability (they fail closed).
    pub fn of(summary_type: &FieldDataType) -> Self {
        use ExactKind as E;
        use MergeInputRule::{Disjoint, DisjointInTime, MayOverlap};
        let (merge_inputs, readouts): (_, &'static [(StatisticKind, MergedError)]) =
            match summary_type {
                FieldDataType::ExactAggregate(kind, _) => match kind {
                    // Chan's merge of count, mean and squared deviations
                    // adds disjoint inputs, as a sum's does.
                    E::Sum | E::Count | E::SumOfSquaredDeviations => (Some(Disjoint), &[]),
                    E::Min | E::Max => (Some(MayOverlap), &[]),
                    // The counter accumulator joins time-ordered windows with
                    // reset handling (`IncreaseAccumulator::merge_pair`).
                    E::Counter => (Some(DisjointInTime), &[]),
                    // IRate reads the last two samples of the window, which a
                    // tumbling window does not keep across its boundary.
                    E::IRate => (None, &[]),
                },
                // A sketch algorithm's row is sketchlib's. HydraKLL merges as
                // that row says: `Hydra::merge` requires the same k and m and
                // otherwise returns an error (asap_sketchlib).
                FieldDataType::Sketch(algorithm) => {
                    let row = algorithm.capability();
                    return Self {
                        merge_inputs: row.merge_inputs.map(MergeInputRule::from),
                        readouts: row.readouts,
                    };
                }
                FieldDataType::SummarySample(kind, params) => {
                    return sampling_capability(kind, params)
                }
                FieldDataType::Wavelet(kind, params) => return wavelet_capability(kind, params),
                FieldDataType::StatModel(kind, params) => {
                    return stat_model_capability(kind, params)
                }
                FieldDataType::Plain(_) => (None, &[]),
            };
        Self {
            merge_inputs,
            readouts,
        }
    }
}

/// The capability of a sampling summary: none yet (no merge, no readout), so
/// the planner never chooses one.
fn sampling_capability(_kind: &SamplingKind, _params: &SamplingParams) -> SummaryTypeCapability {
    // TODO: implement when an executor builds sampling summaries.
    SummaryTypeCapability {
        merge_inputs: None,
        readouts: &[],
    }
}

/// The capability of a wavelet summary: none yet (no merge, no readout), so
/// the planner never chooses one.
fn wavelet_capability(_kind: &WaveletKind, _params: &WaveletParams) -> SummaryTypeCapability {
    // TODO: implement when an executor builds wavelet summaries.
    SummaryTypeCapability {
        merge_inputs: None,
        readouts: &[],
    }
}

/// The capability of a statistical-model summary: none yet (no merge, no
/// readout), so the planner never chooses one.
fn stat_model_capability(
    _kind: &StatModelKind,
    _params: &StatModelParams,
) -> SummaryTypeCapability {
    // TODO: implement when an executor builds statistical-model summaries.
    SummaryTypeCapability {
        merge_inputs: None,
        readouts: &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::scalar::expr_ir::ColumnRef;
    use crate::summary_type::ExactParams;

    fn total() -> SketchStatistic {
        SketchStatistic::PointCount {
            key: ColumnRef::SampleValue,
            value: None,
        }
    }

    fn item() -> SketchStatistic {
        SketchStatistic::PointCount {
            key: ColumnRef::Named("src_ip".into()),
            value: Some("10.0.0.1".into()),
        }
    }

    /// One UnivMon answers its total, the distinct count, L2 and entropy,
    /// so it can serve all four; it answers no quantile or top-k.
    #[test]
    fn univmon_answers_its_total_and_every_frequency_moment() {
        let univmon = SummaryTypeCapability::of(&FieldDataType::Sketch(SketchAlgorithm::UnivMon));
        for statistic in [
            total(),
            SketchStatistic::Cardinality,
            SketchStatistic::FrequencyL2,
            SketchStatistic::FrequencyEntropy,
        ] {
            assert!(univmon.answers(&statistic), "{statistic:?}");
        }
        for statistic in [
            SketchStatistic::Quantile { q: 0.5 },
            SketchStatistic::TopK { k: 3 },
        ] {
            assert!(!univmon.answers(&statistic), "{statistic:?}");
        }
    }

    /// A quantile sketch answers every rank, not its total; heap sketches
    /// answer top-k and an item's frequency; Count Sketch answers item frequencies, not its total;
    /// HLL answers the distinct count, not its total.
    #[test]
    fn summary_capability_facts() {
        let kll = FieldDataType::Sketch(SketchAlgorithm::KLL);
        let ddsketch = FieldDataType::Sketch(SketchAlgorithm::DDSketch);
        let count_sketch = FieldDataType::Sketch(SketchAlgorithm::CountSketch);
        let cms_heap = FieldDataType::Sketch(SketchAlgorithm::CountMinSketchWithHeap);
        let hll = FieldDataType::Sketch(SketchAlgorithm::HLL);
        for (summary_type, yes, no) in [
            (
                &kll,
                vec![
                    SketchStatistic::Quantile { q: 0.5 },
                    SketchStatistic::Quantile { q: 0.99 },
                ],
                vec![SketchStatistic::Cardinality, total()],
            ),
            (
                &ddsketch,
                vec![SketchStatistic::Quantile { q: 0.9 }],
                vec![total()],
            ),
            (
                &count_sketch,
                vec![item()],
                vec![
                    total(),
                    SketchStatistic::FrequencyL2,
                    SketchStatistic::FrequencyEntropy,
                    SketchStatistic::TopK { k: 3 },
                ],
            ),
            (
                &cms_heap,
                vec![SketchStatistic::TopK { k: 10 }, item()],
                vec![SketchStatistic::FrequencyL2, total()],
            ),
            (
                &hll,
                vec![SketchStatistic::Cardinality],
                vec![SketchStatistic::FrequencyL2, item(), total()],
            ),
        ] {
            let capability = SummaryTypeCapability::of(summary_type);
            for statistic in yes {
                assert!(
                    capability.answers(&statistic),
                    "{summary_type:?} {statistic:?}"
                );
            }
            for statistic in no {
                assert!(
                    !capability.answers(&statistic),
                    "{summary_type:?} {statistic:?}"
                );
            }
        }
    }

    /// A rollup merges different groups' states only of a family whose
    /// merge takes disjoint or overlapping inputs and that keeps one state
    /// per group: not counters, IRate or a Hydra.
    #[test]
    fn only_per_group_mergeable_families_merge_groups() {
        let kll = FieldDataType::Sketch(SketchAlgorithm::KLL);
        assert!(SummaryTypeCapability::merges_groups(&kll));
        assert!(SummaryTypeCapability::merges_groups(
            &FieldDataType::ExactAggregate(ExactKind::Sum, ExactParams::Sum)
        ));
        for (kind, params) in [
            (ExactKind::Counter, ExactParams::Counter),
            (ExactKind::IRate, ExactParams::IRate),
        ] {
            assert!(!SummaryTypeCapability::merges_groups(
                &FieldDataType::ExactAggregate(kind, params)
            ));
        }
        let hydra = FieldDataType::Sketch(SketchAlgorithm::HydraCountMinSketch);
        assert_eq!(
            SummaryTypeCapability::of(&hydra).merge_inputs,
            Some(MergeInputRule::Disjoint)
        );
        assert!(!SummaryTypeCapability::merges_groups(&hydra));
    }

    /// An exact accumulator is read as its finalized value, not a readout.
    #[test]
    fn exact_accumulators_answer_no_readout() {
        let sum = FieldDataType::ExactAggregate(ExactKind::Sum, ExactParams::Sum);
        assert!(SummaryTypeCapability::of(&sum).readouts.is_empty());
        assert!(!SummaryTypeCapability::of(&sum).answers(&total()));
    }
}
