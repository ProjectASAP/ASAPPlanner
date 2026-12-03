use super::*;

/// The failure probability at a relative error, over a bound, at a
/// precision; 1 outside the contract.
fn classic_failure_probability(precision: u8, relative_error: f64, max_distinct: u64) -> f64 {
    u32::try_from(max_distinct)
        .ok()
        .and_then(|n| ClassicHllConfidence::new(n, relative_error))
        .and_then(|model| model.failure_probability(precision))
        .unwrap_or(1.0)
}

/// The largest distinct bound certified at δ = 0.01 for a target ε, by
/// precision; a bound outside the contract certifies nothing.
#[test]
fn largest_certified_bounds_by_precision() {
    for (eps, precision, largest) in [
        (0.05, 15, 1176),
        (0.05, 18, 9636),
        (0.02, 17, 1842),
        (0.02, 18, 3791),
        (0.01, 18, 72),
    ] {
        assert!(
            classic_failure_probability(precision, eps, largest) <= 0.01,
            "eps={eps} p={precision} n={largest}"
        );
        assert!(
            classic_failure_probability(precision, eps, largest + 1) > 0.01,
            "eps={eps} p={precision} n={}",
            largest + 1
        );
    }
    for too_large in [u64::from(MAX_CONTRACT_DISTINCT) + 1, u64::MAX] {
        assert_eq!(classic_failure_probability(18, 0.05, too_large), 1.0);
    }
}

/// Exact occupancy probabilities independently check both tails for every
/// population up to the bound.
#[test]
fn probability_bound_dominates_exact_occupancy_distribution() {
    for precision in 4..=10 {
        let m = 1usize << precision;
        let max_n = 64.min(m / 2);
        for eps in [0.05, 0.2, 0.6] {
            let model = ClassicHllConfidence::new(max_n as u32, eps).unwrap();
            let Some(bound) = model.failure_probability(precision) else {
                continue;
            };
            let mut occupancy = vec![0.0; max_n + 1];
            occupancy[0] = 1.0;
            for n in 1..=max_n {
                let mut next = vec![0.0; max_n + 1];
                for k in 0..n {
                    next[k] += occupancy[k] * k as f64 / m as f64;
                    next[k + 1] += occupancy[k] * (m - k) as f64 / m as f64;
                }
                occupancy = next;
                let actual: f64 = occupancy
                    .iter()
                    .enumerate()
                    .filter_map(|(k, &prob)| {
                        let estimate = -(m as f64) * (-(k as f64) / (m as f64)).ln_1p();
                        ((estimate - n as f64).abs() > eps * n as f64).then_some(prob)
                    })
                    .sum();
                assert!(
                    actual <= bound + 1e-12,
                    "p={precision} n={n} eps={eps}: {actual}>{bound}"
                );
            }
        }
    }
}

/// `COUNT(DISTINCT user_id)` within relative 0.05 at δ = 0.01 from classic
/// HLL at precision 18 is certified over a source of at most 9,636
/// distinct users per evaluation; over 1,000,000 (outside the contract) and
/// without a bound only the relative standard error is stated, whose
/// failure probability is unknown.
#[test]
fn a_distinct_count_is_certified_over_the_source_s_distinct_bound() {
    let precision_18 = SketchParams::Hll { precision: 18 };
    let at = |bound| guarantee(&precision_18, 0.01, bound).unwrap();
    let certified = at(Some(9_636));
    assert_eq!(certified.spec.accuracy_metric, AccuracyMetric::Relative);
    let error = certified.spec.error.evaluate().unwrap();
    assert!(error <= 0.05 && error > 0.04, "{error}");
    assert!(certified.spec.failure_probability.evaluate().unwrap() <= 0.01);
    for uncertified in [Some(1_000_000), None] {
        let guarantee = at(uncertified);
        assert_eq!(guarantee.spec.accuracy_metric, AccuracyMetric::Relative);
        assert_eq!(guarantee.spec.failure_probability.evaluate(), None);
    }
}

// ---------------------------------------------------------------------------
// The certified sparse-exact HLL (level linear counting, no distinct bound
// needed). Expected values come from the independent oracle in asap_sketchlib,
// `tests/oracles/hll_level_certificate.py` (formula only, not this crate).
// ---------------------------------------------------------------------------

use asap_types::summary_type::SketchAlgorithm;

/// The planner's guarantee for `count(DISTINCT x)` from HLL at `precision`.
fn distinct_guarantee(
    precision: u8,
    failure_probability: f64,
    max_distinct: Option<u64>,
) -> Option<AccuracyGuarantee> {
    super::super::theoretical_guarantee(
        &FieldDataType::Sketch(SketchAlgorithm::HLL),
        &SketchParams::Hll { precision },
        &SketchStatistic::Cardinality,
        failure_probability,
        Some(ValueSign::NonNegative),
        max_distinct,
    )
}

fn error_and_delta(guarantee: &AccuracyGuarantee) -> (f64, f64) {
    (
        guarantee.spec.error.evaluate().unwrap(),
        guarantee.spec.failure_probability.evaluate().unwrap(),
    )
}

/// The oracle's least certified relative error at p 17, δ 5e-6 (the drill's
/// per-host δ, 0.05 / 10,000 hosts), with no distinct bound.
const ORACLE_EPS_P17_DELTA_5E_6: f64 = 0.04095602588013592;

/// H5: p 17 at δ 5e-6 is certified with no declared distinct bound: relative
/// ε* = 0.04096 (oracle), constant δ* ≤ 5e-6. Today: the relative standard
/// error with an unknown failure probability, so no guarantee.
#[test]
fn hll_certified_without_distinct_bound() {
    let guarantee = distinct_guarantee(17, 5e-6, None).expect("p 17 is certified at δ 5e-6");
    assert_eq!(guarantee.spec.accuracy_metric, AccuracyMetric::Relative);
    let (error, delta) = error_and_delta(&guarantee);
    assert!(error <= 0.05, "{error}");
    assert!((error - ORACLE_EPS_P17_DELTA_5E_6).abs() <= 1e-6, "{error}");
    assert!(delta <= 5e-6, "{delta}");
}

/// H4: the E6 bound (100,000 distinct per evaluation) certifies the same or a
/// smaller error. Today: the bound is outside the classic contract, no
/// guarantee.
#[test]
fn hll_certified_at_e6_bound() {
    let bounded = distinct_guarantee(17, 5e-6, Some(100_000)).expect("certified");
    let (error, delta) = error_and_delta(&bounded);
    assert!(error <= ORACLE_EPS_P17_DELTA_5E_6 + 1e-6, "{error}");
    assert!(delta <= 5e-6, "{delta}");
}

/// H2, H4: a declared bound of at most T = m/8 (16,384 at p 17) keeps every
/// state sparse, so the estimate is exact up to 64-bit hash collisions: ε* is
/// the bisection floor 1e-6 at δ 0.01. Today: the classic collision bound.
#[test]
fn declared_bound_at_most_threshold_is_exact() {
    let exact = distinct_guarantee(17, 0.01, Some(16_384)).expect("certified");
    let (error, delta) = error_and_delta(&exact);
    assert!(error <= 1e-6 + 1e-12, "{error}");
    assert!(delta <= 1e-9, "{delta}");
}

/// H5: the least listed precision certified for each (ε, δ), from the oracle:
/// (0.05, 5e-6) → 17, (0.05, 5e-7) → 17, (0.1, 5e-6) → 15, (0.05, 0.01) → 16.
#[test]
fn least_certified_precision_per_target() {
    let least = |max_error: f64, failure_probability: f64| {
        asap_types::summary_type::parameter_list(SketchAlgorithm::HLL)
            .iter()
            .filter_map(|parameters| match parameters {
                SketchParams::Hll { precision } => Some(*precision),
                _ => None,
            })
            .find(|&precision| {
                distinct_guarantee(precision, failure_probability, None)
                    .is_some_and(|guarantee| error_and_delta(&guarantee).0 <= max_error)
            })
    };
    for (max_error, failure_probability, expected) in [
        (0.05, 5e-6, 17),
        (0.05, 5e-7, 17),
        (0.1, 5e-6, 15),
        (0.05, 0.01, 16),
    ] {
        assert_eq!(
            least(max_error, failure_probability),
            Some(expected),
            "ε {max_error}, δ {failure_probability}"
        );
    }
}

/// H4: the certificate is non-increasing in the precision and in ε, and so
/// the certified ε* at δ 0.01 is non-increasing in the precision (each
/// precision 12..=18 is certified at δ 0.01).
#[test]
fn certificate_is_monotone() {
    use asap_sketchlib::sketches::hll::certified_failure_probability;
    let epsilons = [0.02, 0.05, 0.1, 0.2];
    for precision in 12..=18u32 {
        for pair in epsilons.windows(2) {
            let (tight, loose) = (
                certified_failure_probability(precision, pair[0], None),
                certified_failure_probability(precision, pair[1], None),
            );
            assert!(
                loose <= tight,
                "p {precision}: ε {pair:?} gives {tight}, {loose}"
            );
        }
        if precision < 18 {
            for eps in epsilons {
                assert!(
                    certified_failure_probability(precision + 1, eps, None)
                        <= certified_failure_probability(precision, eps, None),
                    "ε {eps}: p {precision} → {}",
                    precision + 1
                );
            }
        }
    }
    let errors: Vec<f64> = (12..=18u8)
        .map(|precision| {
            let guarantee = distinct_guarantee(precision, 0.01, None)
                .unwrap_or_else(|| panic!("p {precision} certified at δ 0.01"));
            error_and_delta(&guarantee).0
        })
        .collect();
    assert!(
        errors.windows(2).all(|pair| pair[1] <= pair[0]),
        "{errors:?}"
    );
}

/// H5: ε 0.005 at δ 1e-6 is beyond p 18 (oracle: ε* = 0.0307 at δ 1e-6;
/// failure probability 1 at ε 0.005), so no HLL meets it. Holds today too
/// (no guarantee at all); fails for a bound that ignores level selection.
#[test]
fn tiny_target_is_not_certified() {
    let meets = distinct_guarantee(18, 1e-6, None)
        .is_some_and(|guarantee| error_and_delta(&guarantee).0 <= 0.005);
    assert!(!meets);
}

/// H5: every listed HLL precision has a certified guarantee at δ 0.01 with
/// no distinct bound. Today: none has (unknown failure probability).
#[test]
fn every_listed_precision_is_certified_at_one_percent() {
    for parameters in asap_types::summary_type::parameter_list(SketchAlgorithm::HLL) {
        let SketchParams::Hll { precision } = parameters else {
            panic!("{parameters:?}");
        };
        assert!(
            distinct_guarantee(*precision, 0.01, None).is_some(),
            "p {precision}"
        );
    }
}
