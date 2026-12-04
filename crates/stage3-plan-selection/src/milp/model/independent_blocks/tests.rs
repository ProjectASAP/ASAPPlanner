//! Block detection, and the optimum solved block by block against the
//! same MILP solved whole: on small generated MILPs, and (ignored, run by
//! hand) on MILPs the planner dumped for paper workloads.

use std::time::Instant;

use good_lp::{constraint, variable, Expression, ProblemVariables};

use super::*;

const INF: f64 = f64::INFINITY;

fn binary(cost: f64) -> MilpColumn {
    MilpColumn {
        cost,
        lower: 0.0,
        upper: 1.0,
        integer: true,
    }
}

fn at_least(lower: f64, entries: &[(usize, f64)]) -> MilpRow {
    MilpRow {
        lower,
        upper: INF,
        entries: entries.to_vec(),
    }
}

/// Whether `a` and `b` agree to `relative` of the larger magnitude (at
/// least 1).
fn close(a: f64, b: f64, relative: f64) -> bool {
    (a - b).abs() <= relative * a.abs().max(b.abs()).max(1.0)
}

#[test]
fn columns_linked_through_rows_are_one_block() {
    // Rows 0 and 1 link columns 0, 2 and 4 (through column 2); row 2 links
    // 1 and 3; no row reads column 5; row 3 reads no column.
    let milp = Milp {
        columns: (0..6).map(|j| binary(j as f64)).collect(),
        rows: vec![
            at_least(1.0, &[(0, 1.0), (2, 1.0)]),
            at_least(1.0, &[(2, 1.0), (4, 1.0)]),
            at_least(1.0, &[(1, 1.0), (3, 1.0)]),
            at_least(-1.0, &[]),
        ],
    };
    assert_eq!(
        independent_blocks(&milp),
        MilpBlocks {
            blocks: vec![
                MilpBlock {
                    columns: vec![0, 2, 4],
                    rows: vec![0, 1],
                },
                MilpBlock {
                    columns: vec![1, 3],
                    rows: vec![2],
                },
            ],
            loose_columns: vec![5],
            rows_without_columns: vec![3],
        }
    );
}

#[test]
fn a_row_over_every_column_makes_one_block() {
    let milp = Milp {
        columns: (0..4).map(|_| binary(1.0)).collect(),
        rows: vec![
            at_least(1.0, &[(0, 1.0), (1, 1.0)]),
            at_least(1.0, &[(2, 1.0), (3, 1.0)]),
            at_least(2.0, &[(0, 1.0), (1, 1.0), (2, 1.0), (3, 1.0)]),
        ],
    };
    let blocks = independent_blocks(&milp);
    assert_eq!(
        blocks.blocks,
        vec![MilpBlock {
            columns: vec![0, 1, 2, 3],
            rows: vec![0, 1, 2],
        }]
    );
    assert!(blocks.loose_columns.is_empty());
}

#[test]
fn a_good_lp_model_becomes_highs_columns_and_rows() {
    let mut problem = ProblemVariables::new();
    let x = problem.add(variable().binary());
    let y = problem.add(variable().min(0.0).max(10.0));
    let z = problem.add(variable().min(0.0));
    let objective: Expression = 3.0 * x + 2.0 * y;
    let constraints = vec![
        constraint!(y + x >= 1.0),
        constraint!(y <= 4.0),
        constraint!(x == 1.0),
    ];
    let milp = Milp::of(&problem, &objective, &constraints);
    assert_eq!(
        milp.columns,
        vec![
            MilpColumn {
                cost: 3.0,
                lower: 0.0,
                upper: 1.0,
                integer: true,
            },
            MilpColumn {
                cost: 2.0,
                lower: 0.0,
                upper: 10.0,
                integer: false,
            },
            MilpColumn {
                cost: 0.0,
                lower: 0.0,
                upper: INF,
                integer: false,
            },
        ]
    );
    // good_lp keeps every row as `expression <= 0`: `y + x >= 1` is
    // `1 - x - y <= 0`, so `-x - y <= -1`.
    assert_eq!(
        milp.rows,
        vec![
            MilpRow {
                lower: -INF,
                upper: -1.0,
                entries: vec![(0, -1.0), (1, -1.0)],
            },
            MilpRow {
                lower: -INF,
                upper: 4.0,
                entries: vec![(1, 1.0)],
            },
            MilpRow {
                lower: 1.0,
                upper: 1.0,
                entries: vec![(0, 1.0)],
            },
        ]
    );
    let _ = z;
}

/// A deterministic generator (64-bit LCG) for the generated MILPs.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// `block_count` covering blocks of 12 binary columns and 8 rows each
/// (every row needs at least 2 of its 4 to 6 columns, a row of one block
/// may also reach into the next when `linked`), plus a continuous column
/// no row reads; costs are random, so the optimum is unique.
fn covering_milp(seed: u64, block_count: usize, linked: bool) -> Milp {
    let mut random = Lcg(seed);
    let per_block = 12;
    let mut milp = Milp::default();
    for _ in 0..block_count * per_block {
        milp.columns.push(binary(1.0 + 9.0 * random.next()));
    }
    for block in 0..block_count {
        for row in 0..8 {
            let mut columns: Vec<usize> = (0..4 + (row % 3))
                .map(|_| block * per_block + (random.next() * per_block as f64) as usize)
                .collect();
            if linked && row == 0 && block + 1 < block_count {
                columns.push((block + 1) * per_block);
            }
            columns.sort_unstable();
            columns.dedup();
            let entries: Vec<(usize, f64)> = columns
                .into_iter()
                .map(|column| (column, 1.0 + random.next()))
                .collect();
            milp.rows.push(at_least(2.0, &entries));
        }
    }
    milp.columns.push(MilpColumn {
        cost: 0.5,
        lower: 0.0,
        upper: 3.0,
        integer: false,
    });
    milp
}

#[test]
fn solving_block_by_block_finds_the_whole_models_optimum() {
    for seed in 1..=5 {
        let milp = covering_milp(seed, 6, false);
        let blocks = independent_blocks(&milp);
        assert_eq!(blocks.blocks.len(), 6, "seed {seed}");
        let whole = solve_whole(&milp, HighsSettings::default()).unwrap();
        for threads in [1, MOST_BLOCK_SOLVER_THREADS] {
            let split = solve_by_blocks(&milp, &blocks, HighsSettings::default(), threads).unwrap();
            assert!(
                close(split.objective, whole.objective, 1e-9),
                "seed {seed}, {threads} threads: {} vs {}",
                split.objective,
                whole.objective
            );
            assert_eq!(
                split.columns, whole.columns,
                "seed {seed}, {threads} threads"
            );
        }
    }
}

#[test]
fn linked_blocks_are_solved_as_one() {
    let milp = covering_milp(7, 4, true);
    let blocks = independent_blocks(&milp);
    assert_eq!(blocks.blocks.len(), 1);
    let whole = solve_whole(&milp, HighsSettings::default()).unwrap();
    let split = solve_by_blocks(&milp, &blocks, HighsSettings::default(), 2).unwrap();
    assert!(close(split.objective, whole.objective, 1e-9));
    assert_eq!(split.columns, whole.columns);
}

#[test]
fn the_lp_relaxation_block_by_block_is_the_whole_relaxation() {
    let milp = covering_milp(11, 5, false);
    let blocks = independent_blocks(&milp);
    let relaxation = HighsSettings {
        relaxation: true,
        ..HighsSettings::default()
    };
    let whole = solve_whole(&milp, relaxation).unwrap();
    let split = solve_by_blocks(&milp, &blocks, relaxation, 3).unwrap();
    assert!(close(split.objective, whole.objective, 1e-9));
    let integral = solve_whole(&milp, HighsSettings::default()).unwrap();
    assert!(split.objective <= integral.objective + 1e-9);
}

#[test]
fn a_loose_column_takes_its_cheapest_bound() {
    let milp = Milp {
        columns: vec![
            binary(1.0),
            MilpColumn {
                cost: -2.0,
                lower: 0.0,
                upper: 3.0,
                integer: false,
            },
            MilpColumn {
                cost: 0.0,
                lower: -1.0,
                upper: 5.0,
                integer: false,
            },
        ],
        rows: vec![at_least(1.0, &[(0, 1.0)])],
    };
    let blocks = independent_blocks(&milp);
    assert_eq!(blocks.loose_columns, vec![1, 2]);
    let split = solve_by_blocks(&milp, &blocks, HighsSettings::default(), 1).unwrap();
    assert_eq!(split.columns, vec![1.0, 3.0, 0.0]);
    assert!(close(split.objective, 1.0 - 6.0, 1e-12));
}

#[test]
fn an_infeasible_block_makes_the_milp_infeasible() {
    let mut milp = covering_milp(3, 2, false);
    // Column 0 is binary: it cannot reach 2.
    milp.rows.push(at_least(2.0, &[(0, 1.0)]));
    let blocks = independent_blocks(&milp);
    assert_eq!(
        solve_by_blocks(&milp, &blocks, HighsSettings::default(), 2),
        Err(MilpSolveError::Status(HighsModelStatus::Infeasible))
    );
}

#[test]
fn a_row_without_columns_holds_only_when_its_bounds_contain_zero() {
    let mut milp = covering_milp(5, 2, false);
    milp.rows.push(at_least(-1.0, &[]));
    let blocks = independent_blocks(&milp);
    assert!(solve_by_blocks(&milp, &blocks, HighsSettings::default(), 1).is_ok());
    milp.rows.push(at_least(1.0, &[]));
    let blocks = independent_blocks(&milp);
    assert_eq!(
        solve_by_blocks(&milp, &blocks, HighsSettings::default(), 1),
        Err(MilpSolveError::Status(HighsModelStatus::Infeasible))
    );
}

#[test]
fn an_empty_milp_is_solved_with_objective_zero() {
    let milp = Milp::default();
    let blocks = independent_blocks(&milp);
    assert_eq!(
        solve_by_blocks(&milp, &blocks, HighsSettings::default(), 4),
        Ok(SolvedMilp {
            columns: vec![],
            objective: 0.0,
        })
    );
}

/// The MILP of an MPS file, read by HiGHS.
fn milp_of_mps(path: &std::path::Path) -> Milp {
    use highs_sys::*;
    use std::ffi::CString;
    let path = CString::new(path.to_str().unwrap()).unwrap();
    unsafe {
        let highs = Highs_create();
        Highs_setBoolOptionValue(highs, c"output_flag".as_ptr(), 0);
        assert_eq!(Highs_readModel(highs, path.as_ptr()), 0, "read {path:?}");
        let (n, m, nz) = (
            Highs_getNumCol(highs) as usize,
            Highs_getNumRow(highs) as usize,
            Highs_getNumNz(highs) as usize,
        );
        let (mut num_col, mut num_row, mut num_nz, mut sense) = (0, 0, 0, 0);
        let mut offset = 0.0;
        let (mut cost, mut col_lower, mut col_upper) = (vec![0.0; n], vec![0.0; n], vec![0.0; n]);
        let (mut row_lower, mut row_upper) = (vec![0.0; m], vec![0.0; m]);
        let (mut start, mut index, mut value) = (vec![0; n + 1], vec![0; nz], vec![0.0; nz]);
        let mut integrality = vec![0; n];
        // Column-wise matrix (a_format 1).
        Highs_getLp(
            highs,
            1,
            &mut num_col,
            &mut num_row,
            &mut num_nz,
            &mut sense,
            &mut offset,
            cost.as_mut_ptr(),
            col_lower.as_mut_ptr(),
            col_upper.as_mut_ptr(),
            row_lower.as_mut_ptr(),
            row_upper.as_mut_ptr(),
            start.as_mut_ptr(),
            index.as_mut_ptr(),
            value.as_mut_ptr(),
            integrality.as_mut_ptr(),
        );
        Highs_destroy(highs);
        assert_eq!(offset, 0.0);
        start[n] = nz as HighsInt;
        let mut rows: Vec<MilpRow> = (0..m)
            .map(|row| MilpRow {
                lower: row_lower[row],
                upper: row_upper[row],
                entries: Vec::new(),
            })
            .collect();
        for column in 0..n {
            for k in start[column] as usize..start[column + 1] as usize {
                rows[index[k] as usize].entries.push((column, value[k]));
            }
        }
        Milp {
            columns: (0..n)
                .map(|column| MilpColumn {
                    cost: cost[column],
                    lower: col_lower[column],
                    upper: col_upper[column],
                    integer: integrality[column] == 1,
                })
                .collect(),
            rows,
        }
    }
}

/// The MILPs the planner built for paper workloads (dumped as MPS by a
/// diagnostic build, `ASAP_STAGE3_MPS_DIR` holding `n100.mps`, `m8u.mps`,
/// `b100.mps`): solved block by block, the optimum equals the whole
/// model's to 1e-9 (relative). Slow (about a minute per model solved
/// whole); run with
/// `ASAP_STAGE3_MPS_DIR=<dir> cargo test --release -p asap-stage3-plan-selection --lib dumped -- --ignored --nocapture`.
#[test]
#[ignore = "needs ASAP_STAGE3_MPS_DIR and minutes of HiGHS time"]
fn dumped_planner_milps_have_the_whole_models_optimum() {
    let directory = std::path::PathBuf::from(
        std::env::var("ASAP_STAGE3_MPS_DIR").expect("ASAP_STAGE3_MPS_DIR"),
    );
    for (name, blocks_with_rows_over_one_column) in
        [("n100.mps", 3), ("m8u.mps", 3), ("b100.mps", 16)]
    {
        let milp = milp_of_mps(&directory.join(name));
        let started = Instant::now();
        let blocks = independent_blocks(&milp);
        let split_ms = started.elapsed().as_millis();
        assert_eq!(
            blocks
                .blocks
                .iter()
                .filter(|block| block.columns.len() > 1)
                .count(),
            blocks_with_rows_over_one_column,
            "{name}"
        );
        let started = Instant::now();
        let split = solve_by_blocks(
            &milp,
            &blocks,
            HighsSettings::default(),
            MOST_BLOCK_SOLVER_THREADS,
        )
        .unwrap();
        let split_solve_ms = started.elapsed().as_millis();
        let started = Instant::now();
        let whole = solve_whole(&milp, HighsSettings::default()).unwrap();
        let whole_solve_ms = started.elapsed().as_millis();
        eprintln!(
            "{name}: {} columns, {} rows, {} blocks ({split_ms} ms to find); \
             whole {} in {whole_solve_ms} ms, by blocks {} in {split_solve_ms} ms",
            milp.columns.len(),
            milp.rows.len(),
            blocks.blocks.len(),
            whole.objective,
            split.objective,
        );
        assert!(
            close(split.objective, whole.objective, 1e-9),
            "{name}: {} vs {}",
            split.objective,
            whole.objective
        );
    }
}
