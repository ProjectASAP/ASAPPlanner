//! HLL over a pane chain with the sparse-exact state (test plan
//! `hll-distinct-ingest` §2.7, part E): states built per 10 s pane, merged
//! into 60 s and 300 s levels and over 1 h, as a chain and its levels merge
//! them (`AggregateCore::merge_with`), answer every distinct count up to
//! T = m/8 exactly and the rest within the certified relative error; any
//! split and merge order gives the same state; a lightcone's (host, user)
//! states filtered to a few hosts and merged per user equal the state built
//! from those rows.
//!
//! The chain is driven at the kernel level (pane states merged as the
//! operators merge them) rather than through a physical DAG, so a failure
//! names the state, not the plumbing.
use std::collections::{BTreeMap, HashSet};

use asap_executor::summary_kernels::HllSketchAccumulator;
use asap_executor::AggregateCore;
use asap_sketchlib::sketches::hll::certified_failure_probability;
use planner_types::summary_type::SketchStatistic;

const PRECISION: u8 = 12;
const M: u64 = 1 << PRECISION;
/// The sparse threshold m/8.
const T: u64 = M / 8;
/// 10 s panes over 1 h.
const PANES: u64 = 360;

/// SplitMix64, for seeded placement of items in panes.
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn item(group: u64, i: u64) -> Vec<u8> {
    format!("g{group}-dst{i}").into_bytes()
}

fn merged(a: &HllSketchAccumulator, b: &HllSketchAccumulator) -> HllSketchAccumulator {
    a.merge_with(b)
        .unwrap()
        .as_any()
        .downcast_ref::<HllSketchAccumulator>()
        .unwrap()
        .clone()
}

fn merge_all(states: &[HllSketchAccumulator]) -> HllSketchAccumulator {
    states
        .iter()
        .fold(HllSketchAccumulator::new(PRECISION).unwrap(), |acc, s| {
            merged(&acc, s)
        })
}

fn cardinality(state: &HllSketchAccumulator) -> f64 {
    state.estimate(&SketchStatistic::Cardinality).unwrap()
}

fn bytes(state: &HllSketchAccumulator) -> Vec<u8> {
    state.sketch().to_asapv1().unwrap()
}

/// The rows of `group` over 1 h: each of its `distinct` items in a seeded
/// pane, every third one again in a second pane (overlap across panes).
fn rows(group: u64, distinct: u64) -> Vec<(u64, Vec<u8>)> {
    let mut rows = Vec::new();
    for i in 0..distinct {
        let h = mix(group << 32 | i);
        rows.push((h % PANES, item(group, i)));
        if i % 3 == 0 {
            rows.push((mix(h) % PANES, item(group, i)));
        }
    }
    rows
}

/// The 1 h state of `rows` through the chain: 10 s panes, 60 s levels of 6
/// panes, 300 s levels of 5, and the hour of 12.
fn chain(rows: &[(u64, Vec<u8>)]) -> HllSketchAccumulator {
    let mut panes: Vec<HllSketchAccumulator> = (0..PANES)
        .map(|_| HllSketchAccumulator::new(PRECISION).unwrap())
        .collect();
    for (pane, value) in rows {
        panes[*pane as usize].update(value);
    }
    let minutes: Vec<_> = panes.chunks(6).map(merge_all).collect();
    let five_minutes: Vec<_> = minutes.chunks(5).map(merge_all).collect();
    merge_all(&five_minutes)
}

/// H2, H3: 200 groups with true distinct counts 1, 10, T, T + 1, m and 10m
/// at p 12, through the chain: every count up to T is exact; above it, at
/// most δ* · n + 3σ of the n groups miss relative 0.1, where δ* is the
/// certified failure probability at p 12, ε 0.1 (oracle 0.078). The exact
/// answer is a `HashSet` of the items. Today the dense state is inexact at
/// small counts.
#[test]
fn hll_chain_answers_within_certificate() {
    let relative_error = 0.1;
    let delta = certified_failure_probability(u32::from(PRECISION), relative_error, None);
    let sizes = [1, 10, T, T + 1, M, 10 * M];
    let mut inexact_small = Vec::new();
    let (mut large, mut misses) = (0u64, 0u64);
    for group in 0..200u64 {
        let distinct = sizes[(group % 6) as usize];
        let rows = rows(group, distinct);
        let truth = rows.iter().map(|(_, v)| v).collect::<HashSet<_>>().len() as f64;
        assert_eq!(truth, distinct as f64);
        let estimate = cardinality(&chain(&rows));
        if distinct <= T {
            if estimate != truth {
                inexact_small.push(format!("N={distinct}: {estimate}"));
            }
        } else {
            large += 1;
            if (estimate - truth).abs() > relative_error * truth {
                misses += 1;
            }
        }
    }
    assert!(
        inexact_small.is_empty(),
        "inexact up to T: {inexact_small:?}"
    );
    let n = large as f64;
    let allowed = delta * n + 3.0 * (delta * (1.0 - delta) * n).sqrt();
    assert!(
        misses as f64 <= allowed,
        "{misses} of {large} groups miss ε 0.1 (allowed {allowed}, δ* {delta})"
    );
}

/// H1: the same rows split into panes three ways (10 s panes merged left to
/// right; 7 s panes in reverse; one state per row merged pairwise) give the
/// same state, byte for byte, sparse exactly when at most T distinct.
#[test]
fn hll_merge_order_free_in_chain() {
    for (group, distinct) in [(1u64, 10u64), (2, T), (3, T + 1), (4, M)] {
        let rows = rows(group, distinct);
        let by_pane = chain(&rows);
        let mut reversed: BTreeMap<u64, HllSketchAccumulator> = BTreeMap::new();
        for (pane, value) in rows.iter().rev() {
            reversed
                .entry(pane * 10 / 7)
                .or_insert_with(|| HllSketchAccumulator::new(PRECISION).unwrap())
                .update(value);
        }
        let reversed = merge_all(&reversed.into_values().rev().collect::<Vec<_>>());
        let mut singles: Vec<HllSketchAccumulator> = rows
            .iter()
            .map(|(_, value)| {
                let mut state = HllSketchAccumulator::new(PRECISION).unwrap();
                state.update(value);
                state
            })
            .collect();
        while singles.len() > 1 {
            singles = singles
                .chunks(2)
                .map(|pair| match pair {
                    [a, b] => merged(a, b),
                    [a] => a.clone(),
                    _ => unreachable!(),
                })
                .collect();
        }
        let pairwise = singles.pop().unwrap();
        for other in [&reversed, &pairwise] {
            assert_eq!(bytes(other), bytes(&by_pane), "N={distinct}");
        }
        assert_eq!(
            by_pane.sketch().is_sparse(),
            distinct <= T,
            "N={distinct}: sparse iff at most T"
        );
    }
}

/// H1: (host, user) states over 10 hosts and 5 users, filtered to hosts
/// {h1, h2, h3} and merged per user (the lightcone reader's `Filter` and
/// `SummaryMerge group_by [user]`), equal per user the state built from
/// that user's rows on those hosts, byte for byte; items repeat across hosts
/// (union, no double count) and each user's union is at most T, so its
/// estimate is exact. Today the dense estimate is not.
#[test]
fn lightcone_filter_merge_per_user() {
    let mut states: BTreeMap<(u64, u64), HllSketchAccumulator> = BTreeMap::new();
    let mut rows: Vec<(u64, u64, Vec<u8>)> = Vec::new();
    for host in 0..10u64 {
        for user in 0..5u64 {
            // 40 + 10·user items per (host, user), half shared by every host.
            for i in 0..(40 + 10 * user) {
                let value = if i % 2 == 0 {
                    format!("u{user}-shared{i}")
                } else {
                    format!("u{user}-h{host}-{i}")
                };
                rows.push((host, user, value.into_bytes()));
            }
        }
    }
    for (host, user, value) in &rows {
        states
            .entry((*host, *user))
            .or_insert_with(|| HllSketchAccumulator::new(PRECISION).unwrap())
            .update(value);
    }
    let hosts = [1u64, 2, 3];
    for user in 0..5u64 {
        let filtered: Vec<HllSketchAccumulator> = states
            .iter()
            .filter(|((host, u), _)| *u == user && hosts.contains(host))
            .map(|(_, state)| state.clone())
            .collect();
        let via_lightcone = merge_all(&filtered);
        let mut direct = HllSketchAccumulator::new(PRECISION).unwrap();
        let mut truth = HashSet::new();
        for (host, u, value) in &rows {
            if *u == user && hosts.contains(host) {
                direct.update(value);
                truth.insert(value.clone());
            }
        }
        assert_eq!(bytes(&via_lightcone), bytes(&direct), "user {user}");
        assert!(truth.len() as u64 <= T);
        assert_eq!(
            cardinality(&via_lightcone),
            truth.len() as f64,
            "user {user}: exact while sparse"
        );
    }
}
