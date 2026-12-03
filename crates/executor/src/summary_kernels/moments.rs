//! Welford's running count, mean and sum of squared deviations, and Chan's
//! merge of two: the state of an exact `Aggregate`'s standard deviation or
//! variance and of an exact sum-of-squared-deviations accumulator.
use serde::{Deserialize, Serialize};

/// Welford's running count, mean and sum of squared deviations from the
/// mean (its M2), as Prometheus `stddev`/`stdvar` and DataFusion's variance
/// update them: the same operations, so the same rounding. The values 1, 2
/// and 4 give count 3, mean 7/3 and a sum of squared deviations of 14/3.
/// Deviations are taken from the running mean, so they stay of the
/// variance's size however large the mean: summing squares instead
/// (`Σx² − (Σx)²/n`) cancels catastrophically.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Moments {
    pub(crate) count: u64,
    pub(crate) mean: f64,
    pub(crate) sum_squared_deviations: f64,
}

impl Moments {
    pub(crate) fn add(&mut self, value: f64) {
        self.count += 1;
        let delta = value - self.mean;
        self.mean += delta / self.count as f64;
        self.sum_squared_deviations += delta * (value - self.mean);
    }

    /// The moments of both inputs' values, by Chan et al.'s pairwise
    /// update: with `d` the difference of the means and `n = a + b` values,
    /// the mean moves by `d · b / n` and the sum of squared deviations is
    /// both sums plus `d² · a · b / n`. Exact in real arithmetic, so
    /// associative to rounding; an empty input leaves the other unchanged.
    /// `None` when the count overflows.
    pub(crate) fn merge(&self, other: &Self) -> Option<Self> {
        if other.count == 0 {
            return Some(*self);
        }
        if self.count == 0 {
            return Some(*other);
        }
        let count = self.count.checked_add(other.count)?;
        let (a, b, n) = (self.count as f64, other.count as f64, count as f64);
        let delta = other.mean - self.mean;
        Some(Self {
            count,
            mean: self.mean + delta * (b / n),
            sum_squared_deviations: self.sum_squared_deviations
                + other.sum_squared_deviations
                + delta * delta * (a * b / n),
        })
    }

    /// The variance over n (`population`) or n - 1; `None` with no value,
    /// or one value of a sample. 1, 2 and 4: 14/9, or 7/3 for a sample.
    pub(crate) fn variance(&self, population: bool) -> Option<f64> {
        let divisor = if population {
            self.count
        } else {
            self.count.saturating_sub(1)
        };
        (divisor > 0).then(|| self.sum_squared_deviations / divisor as f64)
    }
}
