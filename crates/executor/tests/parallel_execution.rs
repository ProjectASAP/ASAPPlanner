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
