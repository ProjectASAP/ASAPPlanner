//! Holes step 2, types and workload (tests T1, T2, T6 to T10 of the step 2
//! test plan): the serialized form of `Slot`, and the holes a
//! workload declares. Expected values are written from the design and the
//! test plan, not computed by the code under test.

use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;
use std::time::Duration;

use asap_types::canonical_form::{canonical_hash, FloatBits};
use asap_types::ir::operator::arguments::Reduction;
use asap_types::ir::operator::AggIntent;
use asap_types::ir::schema::{DataType, Field, Schema};
use asap_types::ir::{HoleId, Slot};
use asap_types::workload::{
    Hole, HoleDomain, HoleSource, HoleValue, PlanningWorkload, Predictability, Query,
    QueryRequirements, RepeatedDemand, RepeatingEntry, RepetitionInterval, TimestampMs,
    WeightedValue, WorkloadError,
};
use serde::Serialize;
use serde_json::{json, Value};

fn hash_of<T: Serialize + ?Sized>(value: &T) -> u64 {
    let mut hasher = DefaultHasher::new();
    canonical_hash(value, FloatBits::SignedZeros, &mut hasher);
    hasher.finish()
}

/// T1. `Slot::Value(v)` serializes byte for byte like `v`, and hashes alike
/// (invariant I3, ambiguity A4): every IR without holes keeps its JSON and
/// its memo. The node fixture is today's JSON of a 5-minute `TimeRange`'s
/// range field, `{"secs":300,"nanos":0}`.
#[test]
fn a_slot_value_serializes_as_the_bare_value() {
    fn same<T: Serialize + Clone>(value: T) {
        let bare = serde_json::to_string(&value).unwrap();
        let slot = serde_json::to_string(&Slot::Value(value.clone())).unwrap();
        assert_eq!(slot, bare);
        assert_eq!(hash_of(&Slot::Value(value.clone())), hash_of(&value));
    }
    assert_eq!(
        serde_json::to_string(&Slot::Value(Duration::from_secs(300))).unwrap(),
        r#"{"secs":300,"nanos":0}"#
    );
    same(Duration::from_secs(300));
    same(0.99_f64);
    same(10_usize);
    same(Some(3_usize));
    same(Reduction::<usize>::PerEntity);
    same(AggIntent::<usize>::Count);
    same(AggIntent::<usize>::TopK { k: Slot::Value(10) });
}

/// T2. `Slot::Hole(id)` is `{"hole": "<id>"}` both ways; an object with any
/// other key is no hole and, for a `T` that is no such object, refused
/// (A4).
#[test]
fn a_slot_hole_round_trips_as_a_hole_object() {
    let hole: Slot<Duration> = Slot::Hole(HoleId::new("triage.Y"));
    assert_eq!(
        serde_json::to_value(&hole).unwrap(),
        json!({"hole": "triage.Y"})
    );
    let read: Slot<Duration> = serde_json::from_value(json!({"hole": "triage.Y"})).unwrap();
    assert_eq!(read, hole);
    let value: Slot<Duration> = serde_json::from_value(json!({"secs": 300, "nanos": 0})).unwrap();
    assert_eq!(value, Slot::Value(Duration::from_secs(300)));
    for refused in [
        json!({"hole": "triage.Y", "extra": 1}),
        json!({"holes": "triage.Y"}),
        json!({"hole": 3}),
    ] {
        assert!(
            serde_json::from_value::<Slot<Duration>>(refused.clone()).is_err(),
            "{refused}"
        );
    }
    let usize_hole: Slot<usize> = serde_json::from_value(json!({"hole": "q.c0"})).unwrap();
    assert_eq!(usize_hole, Slot::Hole(HoleId::new("q.c0")));
}

/// One repeating SQL entry every 10 s, as a JSON object.
fn entry_json(sql: &str) -> Value {
    serde_json::to_value(RepeatingEntry {
        query: Query(sql.into()),
        demand: RepeatedDemand::FixedIntervalAt {
            interval: RepetitionInterval(10_000),
            evaluation_phase: TimestampMs(0),
            requested_fraction: None,
            exclusive_choice: None,
        },
        requirements: QueryRequirements::default(),
        predictability: Predictability::Predictable { known_at: None },
        range_evaluation: None,
        holes: Vec::new(),
    })
    .unwrap()
}

/// `entry_json(sql)` declaring `holes`.
fn entry_with(sql: &str, holes: &[Hole]) -> Value {
    let mut entry = entry_json(sql);
    entry["holes"] = serde_json::to_value(holes).unwrap();
    entry
}

/// A SQL workload of `entries` (repeating), with no data workload.
fn workload(entries: Vec<Value>) -> Result<PlanningWorkload, serde_json::Error> {
    serde_json::from_value(json!({
        "query_workload": {
            "language": {"sql": "datafusion_sql"},
            "query_batch": null,
            "repeating_queries": entries,
        },
        "data_workload": null,
    }))
}

fn host_schema() -> Schema {
    Schema::new(vec![Field::plain("host", DataType::Utf8, false)])
}

/// `$Y`: up to `max` hosts, bound by query 0's column 1.
fn y(max: u64) -> Hole {
    Hole {
        id: HoleId::new("triage.Y"),
        domain: HoleDomain::Relation {
            schema: host_schema(),
            max_rows: max,
            expected_rows: None,
        },
        bound_by: HoleSource::Upstream {
            query_index: 0,
            output_positions: vec![1],
        },
    }
}

/// A window choice of `alternatives` (seconds, probability).
fn window_choice(alternatives: &[(u64, f64)]) -> Hole {
    Hole {
        id: HoleId::new("q5.c0"),
        domain: HoleDomain::Choice {
            alternatives: alternatives
                .iter()
                .map(|&(secs, probability)| WeightedValue {
                    value: HoleValue::Range(Duration::from_secs(secs)),
                    probability,
                })
                .collect(),
        },
        bound_by: HoleSource::Asker,
    }
}

const BINDER: &str = "SELECT host, count(*) AS c FROM flows GROUP BY host ORDER BY c DESC LIMIT 3";
const READER: &str = "SELECT user, count(*) FROM auth WHERE host IN (SELECT 1) GROUP BY user";

/// T6. An M1 entry without `holes` reads and writes back without the
/// key; an entry with holes round-trips them (I3, I8).
#[test]
fn an_entry_without_holes_reads_and_writes_as_before() {
    let old = entry_json(BINDER);
    assert!(old.get("holes").is_none());
    let read: RepeatingEntry = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(serde_json::to_value(&read).unwrap(), old);

    let with = entry_with(READER, &[y(3)]);
    let read: RepeatingEntry =
        serde_json::from_value(with.clone()).expect("holes step 2: RepeatingEntry carries `holes`");
    assert_eq!(serde_json::to_value(&read).unwrap(), with);
    let planning = workload(vec![entry_json(BINDER), with]).unwrap();
    let entries: Vec<_> = planning.query_workload.entries().collect();
    assert_eq!(
        serde_json::to_value(&entries[1]).unwrap()["holes"],
        json!(serde_json::to_value([y(3)]).unwrap())
    );
    assert!(serde_json::to_value(&entries[0])
        .unwrap()
        .get("holes")
        .is_none());
}

/// T7. An upstream must come before its reader (A8): entry 0 reading a
/// hole bound by entry 1, or by itself, is refused.
#[test]
fn an_upstream_must_precede_its_reader() {
    for upstream in [1, 0] {
        let mut hole = y(3);
        hole.bound_by = HoleSource::Upstream {
            query_index: upstream,
            output_positions: vec![1],
        };
        let planning = workload(vec![entry_with(READER, &[hole]), entry_json(BINDER)])
            .expect("holes step 2: entries carry `holes`");
        assert!(
            matches!(
                planning.validate(),
                Err(WorkloadError::HoleUpstreamNotBefore {
                    query_index: 0,
                    upstream_query_index,
                    ..
                }) if upstream_query_index == upstream
            ),
            "upstream {upstream}: {:?}",
            planning.validate()
        );
    }
    let planning = workload(vec![entry_json(BINDER), entry_with(READER, &[y(3)])]).unwrap();
    assert_eq!(planning.validate(), Ok(()));
}

/// T8. Two entries declaring one id must declare it identically (I6): `Y`
/// with at most 3 and at most 10 rows is refused, not deduplicated.
#[test]
fn two_declarations_of_one_hole_must_be_equal() {
    let planning = workload(vec![
        entry_json(BINDER),
        entry_with(READER, &[y(3)]),
        entry_with(READER, &[y(10)]),
    ])
    .expect("holes step 2: entries carry `holes`");
    assert!(
        matches!(
            planning.validate(),
            Err(WorkloadError::HoleDeclaredDifferently { ref hole }) if hole == "triage.Y"
        ),
        "{:?}",
        planning.validate()
    );
    let planning = workload(vec![
        entry_json(BINDER),
        entry_with(READER, &[y(3)]),
        entry_with(READER, &[y(3)]),
    ])
    .unwrap();
    assert_eq!(planning.validate(), Ok(()));
}

fn invalid_domain(hole: Hole) -> bool {
    let planning = workload(vec![entry_json(BINDER), entry_with(READER, &[hole])])
        .expect("holes step 2: entries carry `holes`");
    matches!(
        planning.validate(),
        Err(WorkloadError::InvalidHoleDomain { .. })
    )
}

/// T9. A choice's probabilities are each in (0, 1] and add to 1, it has at
/// least one alternative, and no value twice.
#[test]
fn an_invalid_choice_domain_is_refused() {
    for alternatives in [
        vec![(300, 0.6), (3600, 0.6)],
        vec![],
        vec![(300, 0.0)],
        vec![(300, 0.5), (300, 0.5)],
    ] {
        assert!(
            invalid_domain(window_choice(&alternatives)),
            "{alternatives:?}"
        );
    }
    assert!(!invalid_domain(window_choice(&[(300, 0.6), (3600, 0.4)])));
}

/// T10. A relation's row bound is at least 1 and at least its expected size,
/// and an upstream binds one output position per relation column.
#[test]
fn an_invalid_relation_domain_is_refused() {
    let with = |max: u64, expected: Option<u64>, positions: Vec<usize>| Hole {
        domain: HoleDomain::Relation {
            schema: host_schema(),
            max_rows: max,
            expected_rows: expected,
        },
        bound_by: HoleSource::Upstream {
            query_index: 0,
            output_positions: positions,
        },
        ..y(3)
    };
    assert!(invalid_domain(with(0, None, vec![1])));
    assert!(invalid_domain(with(3, Some(5), vec![1])));
    assert!(invalid_domain(with(3, None, vec![0, 1])));
    assert!(!invalid_domain(with(3, Some(2), vec![1])));
}
