//! Wall time of a `SummaryMerge` over stored sketch windows keyed by
//! series identity: 10,000 series, each window's states merged per series.
//! A timing to compare builds, not a check: ignored, it asserts only the
//! row count. Run with
//! `cargo test --release -p asap-executor --test executor summary_merge_timing:: -- --ignored --nocapture`.
use asap_executor::arrow::array::{DictionaryArray, UInt32Array};
use asap_executor::arrow::datatypes::UInt32Type;
use asap_executor::operators::Operator;
use asap_executor::plan::PhysicalDAG;
use asap_executor::planner::ir::schema::{DataType, Field, FieldDataType, Schema};
use asap_executor::planner::summary_type::{SketchAlgorithm, SketchParams};
use asap_executor::runtime::{RunContext, Scope};
use asap_executor::values::{Batch, BatchColumn};
use asap_executor::StateColumnUpdater;
use futures::{executor::block_on, StreamExt};
use planner_types::stages::Lifetime;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SERIES: u32 = 10_000;
/// Stored windows merged per run: a 1 min range over 5 s windows.
const WINDOWS: usize = 12;
const SAMPLES_PER_STATE: u32 = 20;
const RUNS: usize = 7;

/// One stored window of `SERIES` states of `algorithm`, keyed by a series
/// identity of a typical length (about 80 bytes).
fn stored_window(algorithm: SketchAlgorithm, params: SketchParams) -> (Arc<Schema>, Batch) {
    let family = FieldDataType::Sketch(algorithm);
    let schema = Arc::new(Schema {
        fields: vec![
            Field {
                name: "series".into(),
                dtype: FieldDataType::Plain(DataType::Utf8),
                nullable: false,
            },
            Field {
                name: "state".into(),
                dtype: family.clone(),
                nullable: false,
            },
        ],
        time_index: None,
        unique_keys: vec![],
        closed: false,
    });
    let mut updater = StateColumnUpdater::new(&family, Some(&params)).unwrap();
    updater.ensure_groups(SERIES as usize).unwrap();
    for series in 0..SERIES {
        for sample in 0..SAMPLES_PER_STATE {
            updater
                .update(series, f64::from(series % 97) + f64::from(sample) + 1.0, 0)
                .unwrap();
        }
    }
    let names = (0..SERIES)
        .map(|series| {
            format!(
                r#"data{{instance="host-{series:05}:9100",job="node",region="region-{}",service="service-{}"}}"#,
                series % 8,
                series % 50
            )
        })
        .collect::<Vec<_>>();
    let series: DictionaryArray<UInt32Type> = names.iter().map(String::as_str).collect();
    let batch = Batch::try_from_columns(
        schema.clone(),
        vec![
            BatchColumn::Plain(Arc::new(series)),
            BatchColumn::States {
                indices: UInt32Array::from_iter_values(0..SERIES),
                states: Arc::new(updater.seal()),
            },
        ],
    )
    .unwrap();
    (schema, batch)
}

/// The median wall time of merging `WINDOWS` stored windows per series.
fn median_merge_time(algorithm: SketchAlgorithm, params: SketchParams) -> Duration {
    let (schema, window) = stored_window(algorithm, params);
    let mut times = (0..RUNS)
        .map(|_| {
            let mut dag = PhysicalDAG::default();
            dag.add(
                0,
                vec![],
                Operator::source(schema.clone(), vec![window.clone(); WINDOWS]).unwrap(),
                Lifetime::None,
            )
            .unwrap();
            dag.add(
                1,
                vec![0],
                Operator::summary_merge(schema.clone(), 1, vec![0]).unwrap(),
                Lifetime::None,
            )
            .unwrap();
            let context = RunContext::new(
                Scope::Query {
                    evaluation_time_ms: 0,
                },
                Default::default(),
            )
            .unwrap();
            let started = Instant::now();
            let rows = block_on(async {
                let mut output = dag.execute(&[1], context).unwrap().remove(0);
                let mut rows = 0;
                while let Some(batch) = output.next().await {
                    rows += batch.unwrap().num_rows();
                }
                rows
            });
            let elapsed = started.elapsed();
            assert_eq!(rows, SERIES as usize);
            elapsed
        })
        .collect::<Vec<_>>();
    times.sort();
    times[RUNS / 2]
}

#[test]
#[ignore = "a timing to compare builds, not a check"]
fn summary_merge_timing() {
    for (name, algorithm, params) in [
        (
            "DDSketch",
            SketchAlgorithm::DDSketch,
            SketchParams::DDSketch { alpha: 0.01 },
        ),
        ("KLL", SketchAlgorithm::KLL, SketchParams::Kll { k: 200 }),
    ] {
        let median = median_merge_time(algorithm, params);
        println!(
            "SummaryMerge {name}: {SERIES} series x {WINDOWS} stored windows, median of {RUNS}: {:.2} ms",
            median.as_secs_f64() * 1e3
        );
    }
}
