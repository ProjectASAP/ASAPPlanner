//! Grouped summary builds and merges split by group key over worker threads
//! (`RunContext::with_parallelism`) answer exactly as one thread does: the
//! same groups in the same order, the same labels, bit-identical exact
//! records and the same sketch states.
use asap_executor::expressions::{CompiledExpression, Expression};
use asap_executor::operators::Operator;
use asap_executor::plan::PhysicalDAG;
use asap_executor::planner::ir::schema::{DataType, Field, FieldDataType, Schema};
use asap_executor::planner::summary_type::{
    ExactKind, ExactParams, SketchAlgorithm, SketchParams, SketchStatistic,
};
use asap_executor::runtime::{Limits, RunContext, Scope};
use asap_executor::values::{Batch, SchemaRef, Value};
use asap_executor::Error;
use futures::{executor::block_on, StreamExt};
use planner_types::ir::scalar::{CompareOpKind, ScalarValue};
use planner_types::ir::ScalarExpr;
use planner_types::stages::Lifetime;
use std::sync::Arc;

fn field(name: &str, dtype: DataType, nullable: bool) -> Field {
    Field {
        name: name.into(),
        dtype: FieldDataType::Plain(dtype),
        nullable,
    }
}

/// `(host Utf8, user Int64, ts, value Float64?, item Utf8, fkey Float64?)`.
fn input() -> SchemaRef {
    Arc::new(Schema {
        fields: vec![
            field("host", DataType::Utf8, false),
            field("user", DataType::Int64, false),
            field("ts", DataType::Timestamp, false),
            field("value", DataType::Float64, true),
            field("item", DataType::Utf8, false),
            field("fkey", DataType::Float64, true),
        ],
        time_index: Some(2),
        unique_keys: vec![],
        closed: false,
    })
}

/// `batches` batches of `rows` rows: ~`hosts` x 7 (host, user) groups with
/// skewed sizes; values, items, float keys with zero signs, NaN payloads and
/// NULLs.
fn rows(batches: usize, rows: usize, hosts: u64) -> Vec<Batch> {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let floats = [0.0, -0.0, f64::NAN, -f64::NAN, 1.5, 2.5];
    let mut time = 0;
    (0..batches)
        .map(|_| {
            let rows = (0..rows)
                .map(|_| {
                    time += 1;
                    let r = next();
                    let host = (r % hosts) * (r % 3) / 2;
                    vec![
                        Value::Utf8(format!("h{host}").into()),
                        Value::Int64((r >> 20) as i64 % 7),
                        Value::Timestamp(time),
                        if r % 97 == 0 {
                            Value::Null
                        } else {
                            Value::Float64(1.0 + ((r >> 8) % 100_000) as f64 / 7.0)
                        },
                        Value::Utf8(format!("i{}", (r >> 30) % 500).into()),
                        if r % 53 == 0 {
                            Value::Null
                        } else {
                            Value::Float64(floats[((r >> 40) % 6) as usize])
                        },
                    ]
                })
                .collect();
            Batch::try_new(input(), rows).unwrap()
        })
        .collect()
}

fn context(parallelism: usize, limits: Limits) -> RunContext {
    RunContext::new(
        Scope::Query {
            evaluation_time_ms: 1_000_000,
        },
        limits,
    )
    .unwrap()
    .with_parallelism(parallelism)
}

/// `operator` over a source of `inputs` with `parallelism`: its batches,
/// the partition tasks the run ran and their worker-thread CPU (ns).
fn run_with(
    operator: Operator,
    inputs: Vec<Batch>,
    parallelism: usize,
    limits: Limits,
) -> Result<(Vec<Batch>, usize, u64), Error> {
    let mut dag = PhysicalDAG::default();
    let schema = inputs[0].schema().clone();
    dag.add(
        0,
        vec![],
        Operator::source(schema, inputs).unwrap(),
        Lifetime::None,
    )
    .unwrap();
    dag.add(1, vec![0], operator, Lifetime::None).unwrap();
    let context = context(parallelism, limits);
    block_on(async {
        let mut output = dag.execute(&[1], context.clone())?.remove(0);
        let mut batches = Vec::new();
        while let Some(batch) = output.next().await {
            batches.push((*batch?).clone());
        }
        Ok((batches, context.parallel_tasks(), context.parallel_cpu_ns()))
    })
}

fn run(operator: Operator, inputs: Vec<Batch>, parallelism: usize) -> (Vec<Batch>, usize) {
    let (batches, tasks, _) =
        run_with(operator, inputs, parallelism, Limits { max_bytes: 1 << 30 }).unwrap();
    (batches, tasks)
}

/// Every cell of every row, exactly: plain values with their float bits,
/// states by their view bytes (or, without a view layout, their
/// cardinality estimate's bits).
fn fingerprint(batches: &[Batch]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for batch in batches {
        let rows = batch.to_rows();
        for (row_index, row) in rows.iter().enumerate() {
            out.push(
                row.iter()
                    .enumerate()
                    .map(|(column, value)| match value {
                        Value::Float64(v) => format!("f{:016x}", v.to_bits()),
                        Value::Summary { state, .. } => {
                            let states = batch.state_column(column).unwrap();
                            let index = batch
                                .column(column)
                                .as_any()
                                .downcast_ref::<arrow::array::UInt32Array>()
                                .unwrap()
                                .value(row_index) as usize;
                            match states.view_bytes(index) {
                                Some(bytes) => format!("s{:?}", bytes),
                                None => format!(
                                    "e{:016x}",
                                    state
                                        .estimate(&SketchStatistic::Cardinality)
                                        .unwrap()
                                        .to_bits()
                                ),
                            }
                        }
                        other => format!("{other:?}"),
                    })
                    .collect(),
            );
        }
    }
    out
}

fn exact(kind: ExactKind, params: ExactParams) -> FieldDataType {
    FieldDataType::ExactAggregate(kind, params)
}

/// (family, θ, value column) of every family the tests build.
fn families() -> Vec<(FieldDataType, Option<SketchParams>, usize)> {
    vec![
        (exact(ExactKind::Sum, ExactParams::Sum), None, 3),
        (exact(ExactKind::Count, ExactParams::Count), None, 3),
        (exact(ExactKind::Min, ExactParams::Min), None, 3),
        (exact(ExactKind::Max, ExactParams::Max), None, 3),
        (
            FieldDataType::Sketch(SketchAlgorithm::DDSketch),
            Some(SketchParams::DDSketch { alpha: 0.01 }),
            3,
        ),
        (
            FieldDataType::Sketch(SketchAlgorithm::HLL),
            Some(SketchParams::Hll { precision: 10 }),
            4,
        ),
    ]
}

// 1. Per family and key set, a build split 2, 3 or 8 ways equals the
// one-thread build cell for cell, and ran partition tasks.
#[test]
fn grouped_builds_split_by_group_key_equal_the_sequential_build() {
    let inputs = rows(3, 8000, 300);
    for (family, params, value) in families() {
        for groups in [vec![0], vec![0, 1], vec![1, 0]] {
            let build = || {
                Operator::per_group_summary_build(
                    input(),
                    family.clone(),
                    params.clone(),
                    value,
                    None,
                    groups.clone(),
                )
                .unwrap()
            };
            let (sequential, tasks) = run(build(), inputs.clone(), 1);
            assert_eq!(tasks, 0);
            let expected = fingerprint(&sequential);
            assert!(expected.len() > 100, "{family:?} {groups:?}");
            for parallelism in [2, 3, 8] {
                let (parallel, tasks) = run(build(), inputs.clone(), parallelism);
                assert_eq!(
                    fingerprint(&parallel),
                    expected,
                    "{family:?} {groups:?} x{parallelism}"
                );
                assert!(tasks > 0, "{family:?} {groups:?} x{parallelism}");
            }
        }
    }
}

// 2. Exact states of six windows merged by one key and by both keys: split
// 2 or 8 ways equals one thread, bit for bit.
#[test]
fn grouped_merges_split_by_group_key_equal_the_sequential_merge() {
    for (kind, params) in [
        (ExactKind::Sum, ExactParams::Sum),
        (ExactKind::Count, ExactParams::Count),
        (ExactKind::Max, ExactParams::Max),
    ] {
        let family = exact(kind, params);
        let windows: Vec<Batch> = rows(6, 6000, 3000)
            .into_iter()
            .map(|window| {
                let build = Operator::per_group_summary_build(
                    input(),
                    family.clone(),
                    None,
                    3,
                    None,
                    vec![0, 1],
                )
                .unwrap();
                run(build, vec![window], 1).0.remove(0)
            })
            .collect();
        let states = windows[0].schema().clone();
        for groups in [vec![1], vec![0, 1], vec![0]] {
            let merge = || Operator::summary_merge(states.clone(), 2, groups.clone()).unwrap();
            let expected = fingerprint(&run(merge(), windows.clone(), 1).0);
            for parallelism in [2, 8] {
                let (parallel, tasks) = run(merge(), windows.clone(), parallelism);
                assert_eq!(fingerprint(&parallel), expected, "{kind:?} {groups:?}");
                assert!(tasks > 0, "{kind:?} {groups:?}");
            }
        }
    }
}

// 3. A filtered build over NULL values, grouped by a Float64 key holding
// zero signs, NaN payloads and NULL: the same groups, the same first-row
// labels (bits), the same states.
#[test]
fn partitioned_builds_keep_filters_nulls_and_first_labels() {
    let schema = input();
    let predicate = ScalarExpr::Compare {
        semantics: planner_types::ir::ExprSemantics::Sql,
        left: Box::new(ScalarExpr::Column(3)),
        op: CompareOpKind::Gt,
        right: Box::new(ScalarExpr::Literal(ScalarValue::Float64(500.0))),
    };
    let build = || {
        Operator::per_group_summary_build(
            schema.clone(),
            exact(ExactKind::Sum, ExactParams::Sum),
            None,
            3,
            None,
            vec![5, 0],
        )
        .unwrap()
        .with_row_filter(Expression::planner(
            CompiledExpression::compile(&predicate, &schema).unwrap(),
        ))
        .unwrap()
    };
    let inputs = rows(4, 5000, 50);
    for groups_only_float in [false, true] {
        let build = || {
            if groups_only_float {
                Operator::per_group_summary_build(
                    schema.clone(),
                    exact(ExactKind::Count, ExactParams::Count),
                    None,
                    3,
                    None,
                    vec![5],
                )
                .unwrap()
            } else {
                build()
            }
        };
        let expected = fingerprint(&run(build(), inputs.clone(), 1).0);
        for parallelism in [2, 5] {
            let (parallel, tasks) = run(build(), inputs.clone(), parallelism);
            assert_eq!(fingerprint(&parallel), expected);
            assert!(tasks > 0);
        }
    }
}

// 4. Builds whose groups share state or order stay on one thread: no group
// column, and a counter. Same answer, no partition task.
#[test]
fn builds_that_cannot_split_by_group_stay_sequential() {
    let inputs = rows(2, 2000, 30);
    let builds: Vec<Box<dyn Fn() -> Operator>> = vec![
        Box::new(|| {
            Operator::per_group_summary_build(
                input(),
                exact(ExactKind::Sum, ExactParams::Sum),
                None,
                3,
                None,
                vec![],
            )
            .unwrap()
        }),
        Box::new(|| {
            Operator::per_group_summary_build(
                input(),
                exact(ExactKind::Counter, ExactParams::Counter),
                None,
                3,
                Some(2),
                vec![0],
            )
            .unwrap()
        }),
    ];
    for build in builds {
        let expected = fingerprint(&run(build(), inputs.clone(), 1).0);
        let (parallel, tasks) = run(build(), inputs.clone(), 4);
        assert_eq!(fingerprint(&parallel), expected);
        assert_eq!(tasks, 0);
    }
}

// 5. A split build is charged its groups: over a small limit it fails.
#[test]
fn a_partitioned_build_over_the_memory_limit_fails() {
    let build = Operator::per_group_summary_build(
        input(),
        FieldDataType::Sketch(SketchAlgorithm::DDSketch),
        Some(SketchParams::DDSketch { alpha: 0.01 }),
        3,
        None,
        vec![0, 1],
    )
    .unwrap();
    let result = run_with(
        build,
        rows(3, 8000, 300),
        4,
        Limits {
            max_bytes: 256 << 10,
        },
    );
    assert!(
        matches!(result, Err(Error::MemoryLimit)),
        "{:?}",
        result.err()
    );
}

// 6. A small input stays on one thread: no partition task, same answer.
#[test]
fn small_inputs_stay_on_one_thread() {
    let build = || {
        Operator::per_group_summary_build(
            input(),
            exact(ExactKind::Sum, ExactParams::Sum),
            None,
            3,
            None,
            vec![0, 1],
        )
        .unwrap()
    };
    let inputs = rows(2, 1000, 30);
    let expected = fingerprint(&run(build(), inputs.clone(), 1).0);
    let (parallel, tasks) = run(build(), inputs, 8);
    assert_eq!(fingerprint(&parallel), expected);
    assert_eq!(tasks, 0);
}

// 7. The run is charged its partition tasks' worker-thread CPU, so a caller
// adding it to its own thread's CPU counts the work wherever it ran; an
// input of several waves equals one thread.
#[test]
fn split_runs_charge_worker_cpu_and_span_waves() {
    let build = || {
        Operator::per_group_summary_build(
            input(),
            exact(ExactKind::Sum, ExactParams::Sum),
            None,
            3,
            None,
            vec![0, 1],
        )
        .unwrap()
    };
    // 300000 rows: two waves of the split.
    let inputs = rows(3, 100_000, 3000);
    let (sequential, _, sequential_cpu) =
        run_with(build(), inputs.clone(), 1, Limits { max_bytes: 1 << 30 }).unwrap();
    assert_eq!(sequential_cpu, 0);
    let (parallel, tasks, cpu) =
        run_with(build(), inputs, 4, Limits { max_bytes: 1 << 30 }).unwrap();
    assert_eq!(fingerprint(&parallel), fingerprint(&sequential));
    assert!(tasks > 0);
    assert!(cpu > 0, "worker CPU not charged");
}

// Exact `Aggregate` split by group key over worker threads (spec
// `parallel-query-exec`, tests E1-E6): every measure, grouped, equals the
// one-thread run cell for cell and row for row.

use asap_executor::operators::Reduction;

/// Every exact measure over [`input`]'s columns.
fn every_measure() -> Vec<(String, Reduction)> {
    vec![
        ("count".into(), Reduction::Count),
        ("sum_int".into(), Reduction::Sum(1)),
        ("sum_float".into(), Reduction::Sum(3)),
        ("avg".into(), Reduction::Avg(3)),
        ("min_float".into(), Reduction::Min(3)),
        ("max_text".into(), Reduction::Max(4)),
        ("distinct_item".into(), Reduction::Cardinality(vec![4])),
        ("distinct_pair".into(), Reduction::Cardinality(vec![4, 1])),
        ("l2".into(), Reduction::FrequencyL2(4)),
        ("entropy".into(), Reduction::FrequencyEntropy(4)),
        (
            "quantile".into(),
            Reduction::Quantile { column: 3, q: 0.99 },
        ),
        (
            "percentile".into(),
            Reduction::Percentile { column: 3, q: 0.5 },
        ),
        (
            "stddev".into(),
            Reduction::StdDev {
                column: 3,
                population: false,
            },
        ),
        (
            "variance".into(),
            Reduction::Variance {
                column: 3,
                population: true,
            },
        ),
        ("corr".into(), Reduction::PearsonCorr { left: 3, right: 5 }),
        ("group".into(), Reduction::Group),
    ]
}

// E1. Grouped by one key and by two (text and float), split 2, 3, 5 or 8
// ways: the same rows in the same order with the same bits, and the run
// ran partition tasks.
#[test]
fn grouped_aggregates_split_by_group_key_equal_the_sequential_aggregate() {
    let inputs = rows(3, 8000, 300);
    for groups in [vec![0], vec![0, 5], vec![5, 0]] {
        let aggregate = || Operator::aggregate(input(), groups.clone(), every_measure()).unwrap();
        let (sequential, tasks) = run(aggregate(), inputs.clone(), 1);
        assert_eq!(tasks, 0);
        let expected = fingerprint(&sequential);
        assert!(expected.len() > 100, "{groups:?}");
        for parallelism in [2, 3, 5, 8] {
            let (parallel, tasks) = run(aggregate(), inputs.clone(), parallelism);
            assert_eq!(
                fingerprint(&parallel),
                expected,
                "{groups:?} x{parallelism}"
            );
            assert!(tasks > 0, "{groups:?} x{parallelism}: not split");
        }
    }
}

// E2. Measure filters (SQL FILTER), NULL values and a Float64 key with zero
// signs, NaN payloads and NULL: the same groups, first-row labels and
// measures as one thread.
#[test]
fn split_aggregates_keep_filters_nulls_and_first_labels() {
    let schema = input();
    let over_500 = Expression::planner(
        CompiledExpression::compile(
            &ScalarExpr::Compare {
                semantics: planner_types::ir::ExprSemantics::Sql,
                left: Box::new(ScalarExpr::Column(3)),
                op: CompareOpKind::Gt,
                right: Box::new(ScalarExpr::Literal(ScalarValue::Float64(500.0))),
            },
            &schema,
        )
        .unwrap(),
    );
    let aggregate = || {
        Operator::aggregate(
            schema.clone(),
            vec![5],
            vec![
                ("count".into(), Reduction::Count),
                ("sum".into(), Reduction::Sum(3)),
                ("distinct".into(), Reduction::Cardinality(vec![4])),
                ("p99".into(), Reduction::Percentile { column: 3, q: 0.99 }),
            ],
        )
        .unwrap()
        .with_measure_filters(vec![
            None,
            Some(over_500.clone()),
            Some(over_500.clone()),
            None,
        ])
        .unwrap()
    };
    let inputs = rows(4, 5000, 50);
    let expected = fingerprint(&run(aggregate(), inputs.clone(), 1).0);
    for parallelism in [2, 5] {
        let (parallel, tasks) = run(aggregate(), inputs.clone(), parallelism);
        assert_eq!(fingerprint(&parallel), expected, "x{parallelism}");
        assert!(tasks > 0, "x{parallelism}: not split");
    }
}

// E3. Aggregates that stay on one thread: no group column (a global
// aggregate, also over no row with `emit_empty_global`), and a small input.
// Same answer, no partition task.
#[test]
fn global_and_small_aggregates_stay_sequential() {
    let global = || Operator::aggregate(input(), vec![], every_measure()).unwrap();
    let inputs = rows(3, 8000, 300);
    let expected = fingerprint(&run(global(), inputs.clone(), 1).0);
    let (parallel, tasks) = run(global(), inputs, 8);
    assert_eq!(fingerprint(&parallel), expected);
    assert_eq!(tasks, 0);

    let empty = vec![Batch::try_new(input(), vec![]).unwrap()];
    let global_empty = || {
        Operator::aggregate(input(), vec![], vec![("sum".into(), Reduction::Sum(3))])
            .unwrap()
            .with_emit_empty_global(true, None)
            .unwrap()
    };
    let expected = fingerprint(&run(global_empty(), empty.clone(), 1).0);
    assert_eq!(expected.len(), 1);
    let (parallel, tasks) = run(global_empty(), empty, 8);
    assert_eq!(fingerprint(&parallel), expected);
    assert_eq!(tasks, 0);

    let small = || Operator::aggregate(input(), vec![0, 1], every_measure()).unwrap();
    let inputs = rows(2, 1000, 30);
    let expected = fingerprint(&run(small(), inputs.clone(), 1).0);
    let (parallel, tasks) = run(small(), inputs, 8);
    assert_eq!(fingerprint(&parallel), expected);
    assert_eq!(tasks, 0);
}

// E4. A split aggregate is charged its parts' groups and states: over a
// limit the one-thread run exceeds, it fails too.
#[test]
fn a_split_aggregate_over_the_memory_limit_fails() {
    let aggregate = || {
        Operator::aggregate(
            input(),
            vec![0, 1],
            vec![
                ("distinct".into(), Reduction::Cardinality(vec![4])),
                ("q".into(), Reduction::Quantile { column: 3, q: 0.5 }),
            ],
        )
        .unwrap()
    };
    let limits = || Limits {
        max_bytes: 256 << 10,
    };
    for parallelism in [1, 4] {
        let result = run_with(aggregate(), rows(3, 8000, 300), parallelism, limits());
        assert!(
            matches!(result, Err(Error::MemoryLimit)),
            "x{parallelism}: {:?}",
            result.err()
        );
    }
}

// E5. 300,000 rows (two waves of the split): equal to one thread, with
// partition tasks and their worker-thread CPU charged to the run.
#[test]
fn split_aggregates_charge_worker_cpu_and_span_waves() {
    let aggregate = || {
        Operator::aggregate(
            input(),
            vec![0, 1],
            vec![
                ("sum".into(), Reduction::Sum(3)),
                ("distinct".into(), Reduction::Cardinality(vec![4])),
            ],
        )
        .unwrap()
    };
    let inputs = rows(3, 100_000, 3000);
    let (sequential, _, sequential_cpu) = run_with(
        aggregate(),
        inputs.clone(),
        1,
        Limits { max_bytes: 1 << 30 },
    )
    .unwrap();
    assert_eq!(sequential_cpu, 0);
    let (parallel, tasks, cpu) =
        run_with(aggregate(), inputs, 4, Limits { max_bytes: 1 << 30 }).unwrap();
    assert_eq!(fingerprint(&parallel), fingerprint(&sequential));
    assert!(tasks >= 2, "{tasks} partition tasks over two waves");
    assert!(cpu > 0, "worker CPU not charged");
}

/// `(target Utf8, user Utf8)`: `rows` rows, `hot` of them (a share) in one
/// target, users drawn from `users` values (the SB q3 shape: count of
/// distinct users per target, one target holding most rows).
fn skewed_rows(rows: usize, hot: f64, users: u64) -> Vec<Batch> {
    let schema = Arc::new(Schema {
        fields: vec![
            field("target", DataType::Utf8, false),
            field("user", DataType::Utf8, false),
        ],
        time_index: None,
        unique_keys: vec![],
        closed: false,
    });
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    (0..rows)
        .collect::<Vec<_>>()
        .chunks(20_000)
        .map(|chunk| {
            let rows = chunk
                .iter()
                .map(|_| {
                    let r = next();
                    let target = if (r % 1000) as f64 / 1000.0 < hot {
                        0
                    } else {
                        1 + (r >> 10) % 2000
                    };
                    vec![
                        Value::Utf8(format!("t{target}").into()),
                        Value::Utf8(format!("u{}", (r >> 24) % users).into()),
                    ]
                })
                .collect();
            Batch::try_new(schema.clone(), rows).unwrap()
        })
        .collect()
}

// E6. Count distinct per target with one target holding 60% of 200,000
// rows over 50,000 users, split 4 or 16 ways: equal to one thread.
#[test]
fn a_split_count_distinct_equals_sequential_on_skewed_keys() {
    let inputs = skewed_rows(200_000, 0.6, 50_000);
    let schema = inputs[0].schema().clone();
    let aggregate = || {
        Operator::aggregate(
            schema.clone(),
            vec![0],
            vec![("v".into(), Reduction::Cardinality(vec![1]))],
        )
        .unwrap()
    };
    let expected = fingerprint(&run(aggregate(), inputs.clone(), 1).0);
    assert!(expected.len() > 1000);
    for parallelism in [4, 16] {
        let (parallel, tasks) = run(aggregate(), inputs.clone(), parallelism);
        assert_eq!(fingerprint(&parallel), expected, "x{parallelism}");
        assert!(tasks > 0, "x{parallelism}: not split");
    }
}
