//! How an operator's rows depend on raw data read outside a window
//! ([`RawDataOutsideWindow`]), and the one rule for what a runtime can keep
//! across evaluations, which Stage 2 offers by and installation checks.

use super::asap::ASAPOp;
use super::node::Operator;
use super::non_asap::NonASAPOp;

/// How an operator's rows depend on raw data read outside a window: with
/// no `TimeRange`, `TimeRangeCover` or chain ([`Operator::covered_window_ms`])
/// between the operator and a `Scan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RawDataOutsideWindow {
    /// It reads no raw data outside a window.
    NotRead,
    /// Its rows are raw rows: a `Scan`'s, or those a `Filter` or `Project`
    /// passes on from one.
    RawRows,
    /// Its rows are computed from raw rows read outside a window, e.g. the
    /// rows a `TimeShift` re-times (`m offset 30s`), or `count(*)` over
    /// every row of a table.
    ComputedFromRawRows,
}

impl RawDataOutsideWindow {
    /// The most of `inputs` (`NotRead` for none): what an operator over
    /// them reads.
    pub fn most_of(inputs: impl IntoIterator<Item = Self>) -> Self {
        inputs.into_iter().max().unwrap_or(Self::NotRead)
    }

    /// What `operator`'s rows are, given `inputs`, the most of its inputs'
    /// ([`Self::most_of`]).
    pub fn of<C>(operator: &Operator<C>, inputs: Self) -> Self {
        match operator {
            Operator::NonASAP(NonASAPOp::Scan { .. }) => Self::RawRows,
            _ if operator.covered_window_ms().is_some() || inputs == Self::NotRead => Self::NotRead,
            Operator::NonASAP(NonASAPOp::Filter { .. } | NonASAPOp::Project { .. }) => inputs,
            _ => Self::ComputedFromRawRows,
        }
    }

    /// Whether a runtime can keep `operator`'s output across evaluations,
    /// given `inputs`, the most of its inputs' ([`Self::most_of`]):
    ///
    /// - a `Scan`, as its source's raw data;
    /// - a summary state built from raw rows (`SummaryAgg`,
    ///   `MaintainPopulation` over a `Scan`, through `Filter`s and
    ///   `Project`s only), as a view without a window;
    /// - a `TimeRange` or `TimeRangeCover` only over no raw data: a window
    ///   of raw rows is kept as the `Scan`'s raw data;
    /// - any other operator only when it reads no raw data outside a
    ///   window.
    ///
    /// E.g. not the `TimeShift` of `m offset 30s`: keeping the `Scan` and
    /// shifting at query time, which is free, serves the same rows.
    pub fn can_keep_across_evaluations<C>(operator: &Operator<C>, inputs: Self) -> bool {
        Self::kept_without_window(operator, inputs)
            || match operator {
                Operator::NonASAP(NonASAPOp::Scan { .. }) => true,
                Operator::NonASAP(
                    NonASAPOp::TimeRange { .. } | NonASAPOp::TimeRangeCover { .. },
                ) => inputs == Self::NotRead,
                _ => Self::of(operator, inputs) == Self::NotRead,
            }
    }

    /// Whether `operator`, kept across evaluations, is a view without a
    /// window: a summary state (`SummaryAgg`, `MaintainPopulation`) built
    /// straight from raw rows (`inputs` is `RawRows`), e.g. `COUNT(*)` over
    /// a whole table. A deployment keeps one only when it retains states
    /// without a window (`DeploymentCapabilities::states_without_window_retained`).
    pub fn kept_without_window<C>(operator: &Operator<C>, inputs: Self) -> bool {
        inputs == Self::RawRows
            && matches!(
                operator,
                Operator::ASAP(ASAPOp::SummaryAgg { .. } | ASAPOp::MaintainPopulation { .. })
            )
    }
}
