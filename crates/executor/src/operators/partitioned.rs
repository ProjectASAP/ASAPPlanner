//! Splitting a grouped operator's input rows by group key over rayon's
//! worker threads ([`RunContext::with_parallelism`]): grouped summary
//! builds and merges ([`super::summary`]) and the exact `Aggregate`
//! ([`super::aggregate`]).
//!
//! Each input batch is split into `P` parts by a hash of its rows' group
//! keys (order kept), and worker `i` folds part `i` of every batch, in input
//! order, into its own group table and states. A group's rows all land in
//! one part and are folded in their input order, so its state is the state
//! one thread computes. The parts' groups are disjoint; they are combined
//! in the order one thread emits (groups by key).
use super::group_table::GroupTable;
use crate::runtime::RunContext;
use crate::values::arrow_columns::{float64_array, text_dictionary_array, ColumnDepth};
use crate::values::Batch;
use crate::Error;
use arrow::array::{Array, Int64Array, StringArray, TimestampMillisecondArray, UInt32Array};
use futures::StreamExt;
use planner_types::ir::schema::FieldDataType as SummaryFamilyType;
use rayon::prelude::*;
use std::collections::BinaryHeap;

fn invalid(message: &str) -> Error {
    Error::Invalid(message.into())
}

/// Rows of input folded per round of partition tasks: memory is checked
/// and cancellation seen after each.
const WAVE_ROWS: usize = 1 << 18;

/// Bytes of input held per wave (as the run charges them: a batch whose
/// dictionary is shared with other batches is charged it in full each
/// time), so a wave never holds much more than one thread's fold does.
const WAVE_BYTES: usize = 64 << 20;

fn hasher() -> ahash::RandomState {
    ahash::RandomState::with_seeds(0x51_7cc1_b727_220a, 0x95ef_d7a0_1c2b_3e44, 7, 11)
}

/// Each row's group key hash, mixed over `groups`; key-equal values (zero
/// signs, NaN payloads, `Value::key`) hash alike.
fn row_hashes(batch: &Batch, groups: &[usize]) -> Result<Vec<u64>, Error> {
    let state = hasher();
    let rows = batch.num_rows();
    let mut hashes = vec![0u64; rows];
    for &column in groups {
        let array = batch.column(column);
        let mut mix = |row: usize, value: u64| {
            hashes[row] = (hashes[row].rotate_left(23) ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        };
        if let Some(dictionary) = text_dictionary_array(array) {
            let texts = dictionary
                .values()
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("batch text columns are dictionaries over strings");
            // One hash per dictionary entry the batch uses (a stored view's
            // windows share one large dictionary): a dense slot per entry, or
            // a map when the dictionary is much larger than the batch, as
            // `GroupTable` resolves entries.
            let keys = dictionary.keys();
            let dense = crate::values::arrow_columns::dense_dictionary(texts.len(), rows);
            let mut slots: Vec<Option<u64>> = if dense {
                vec![None; texts.len()]
            } else {
                Vec::new()
            };
            let mut map: ahash::AHashMap<u32, u64> = ahash::AHashMap::new();
            for row in 0..rows {
                if keys.is_null(row) {
                    mix(row, 1);
                    continue;
                }
                let entry = keys.value(row);
                let cached = if dense {
                    slots[entry as usize]
                } else {
                    map.get(&entry).copied()
                };
                let hash = match cached {
                    Some(hash) => hash,
                    None => {
                        let hash = state.hash_one(texts.value(entry as usize).as_bytes());
                        if dense {
                            slots[entry as usize] = Some(hash);
                        } else {
                            map.insert(entry, hash);
                        }
                        hash
                    }
                };
                mix(row, hash);
            }
            continue;
        }
        let any = array.as_any();
        if let Some(values) = any.downcast_ref::<Int64Array>() {
            for row in 0..rows {
                let v = if values.is_null(row) {
                    1
                } else {
                    state.hash_one(values.value(row))
                };
                mix(row, v);
            }
        } else if let Some(values) = any.downcast_ref::<TimestampMillisecondArray>() {
            for row in 0..rows {
                let v = if values.is_null(row) {
                    1
                } else {
                    state.hash_one(values.value(row))
                };
                mix(row, v);
            }
        } else if let Some(values) = float64_array(array) {
            for row in 0..rows {
                let v = if values.is_null(row) {
                    1
                } else {
                    let value = values.value(row);
                    let bits = if value == 0. {
                        0
                    } else if value.is_nan() {
                        f64::NAN.to_bits()
                    } else {
                        value.to_bits()
                    };
                    state.hash_one(bits)
                };
                mix(row, v);
            }
        } else {
            let SummaryFamilyType::Plain(dtype) = &batch.schema().fields[column].dtype else {
                return Err(invalid("group columns are plain"));
            };
            let values = crate::values::arrow_columns::decode(
                array.as_ref(),
                dtype,
                ColumnDepth::BatchColumn,
            );
            for (row, value) in values.iter().enumerate() {
                mix(row, state.hash_one(value.key()?));
            }
        }
    }
    Ok(hashes)
}

/// `batch` split into `parts` batches by group key, each keeping the input
/// order; `None` for a part with no row.
pub(crate) fn split(
    batch: &Batch,
    groups: &[usize],
    parts: usize,
) -> Result<Vec<Option<Batch>>, Error> {
    let hashes = row_hashes(batch, groups)?;
    let mut indices: Vec<Vec<u32>> = vec![Vec::new(); parts];
    for (row, hash) in hashes.into_iter().enumerate() {
        let part = (((hash >> 32) * parts as u64) >> 32) as usize;
        indices[part].push(row as u32);
    }
    indices
        .into_iter()
        .map(|rows| {
            if rows.is_empty() {
                Ok(None)
            } else if rows.len() == batch.num_rows() {
                Ok(Some(batch.clone()))
            } else {
                batch.take(&UInt32Array::from(rows)).map(Some)
            }
        })
        .collect()
}

/// Each batch of a wave split into `parts`; then `fold` runs once per part
/// on the worker threads, with that part of every batch in input order.
/// Charges the tasks and their worker threads' CPU time to `context`.
pub(crate) fn fold_wave<W: Send>(
    wave: &[&Batch],
    groups: &[usize],
    workers: &mut [W],
    context: &RunContext,
    fold: impl Fn(&mut W, &Batch) -> Result<(), Error> + Sync,
) -> Result<(), Error> {
    use crate::runtime::thread_cpu_ns;
    let parts = workers.len();
    let splits = wave
        .par_iter()
        .map(|batch| {
            let start = thread_cpu_ns();
            split(batch, groups, parts).map(|split| (split, thread_cpu_ns() - start))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let split_ns: u64 = splits.iter().map(|(_, ns)| ns).sum();
    let fold_ns = workers
        .par_iter_mut()
        .enumerate()
        .map(|(part, worker)| {
            let start = thread_cpu_ns();
            splits
                .iter()
                .filter_map(|(split, _)| split[part].as_ref())
                .try_for_each(|batch| fold(worker, batch))?;
            Ok(thread_cpu_ns() - start)
        })
        .collect::<Result<Vec<u64>, Error>>()?
        .into_iter()
        .sum::<u64>();
    context.count_parallel_tasks(wave.len() + parts, split_ns + fold_ns);
    Ok(())
}

/// Up to [`WAVE_ROWS`] rows (and about [`WAVE_BYTES`]) of `input`, whole
/// batches; `done` once the input has ended.
pub(crate) async fn next_wave<B: std::ops::Deref<Target = Batch>>(
    input: &mut (impl futures::Stream<Item = Result<B, Error>> + Unpin),
    done: &mut bool,
) -> Result<(Vec<B>, usize), Error> {
    let mut wave = Vec::new();
    let (mut rows, mut bytes) = (0, 0);
    while rows < WAVE_ROWS && bytes < WAVE_BYTES {
        match input.next().await {
            Some(batch) => {
                let batch = batch?;
                rows += batch.num_rows();
                bytes += batch.memory_bytes();
                wave.push(batch);
            }
            None => {
                *done = true;
                break;
            }
        }
    }
    Ok((wave, rows))
}

/// Parts for an input whose first wave has `rows` rows: 1 (one thread)
/// below the run's `min_split_rows`, else at most its parallelism, with
/// at least `min_split_rows / 8` rows each.
pub(crate) fn part_count(context: &RunContext, rows: usize) -> usize {
    let min_split_rows = context.min_split_rows();
    if rows == 0 || rows < min_split_rows {
        return 1;
    }
    context
        .parallelism()
        .min(rows / (min_split_rows / 8).max(1))
        .max(1)
}

/// Every part's groups, `(part, group)`, in the order one table over all
/// their rows lists them ([`GroupTable::groups_in_key_order`]): by each
/// group column's key bytes in turn. Groups of different parts never have
/// equal keys.
pub(crate) fn groups_in_key_order(tables: &[&GroupTable]) -> Vec<(usize, u32)> {
    struct Head<'a> {
        key: Vec<&'a [u8]>,
        part: usize,
        position: usize,
    }
    impl PartialEq for Head<'_> {
        fn eq(&self, other: &Self) -> bool {
            self.cmp(other).is_eq()
        }
    }
    impl Eq for Head<'_> {}
    impl PartialOrd for Head<'_> {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for Head<'_> {
        // Reversed: `BinaryHeap` pops the greatest.
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            other.key.cmp(&self.key).then(other.part.cmp(&self.part))
        }
    }
    let orders: Vec<Vec<u32>> = tables
        .par_iter()
        .map(|table| table.groups_in_key_order())
        .collect();
    let keys: Vec<Vec<Vec<&[u8]>>> = tables.iter().map(|table| table.part_keys()).collect();
    let key_of = |part: usize, group: u32| -> Vec<&[u8]> {
        tables[part]
            .parts_of(group)
            .iter()
            .zip(&keys[part])
            .map(|(&id, column)| column[id as usize])
            .collect()
    };
    let mut heap = BinaryHeap::with_capacity(tables.len());
    for (part, order) in orders.iter().enumerate() {
        if let Some(&group) = order.first() {
            heap.push(Head {
                key: key_of(part, group),
                part,
                position: 0,
            });
        }
    }
    let mut merged = Vec::with_capacity(orders.iter().map(Vec::len).sum());
    while let Some(Head { part, position, .. }) = heap.pop() {
        merged.push((part, orders[part][position]));
        if let Some(&group) = orders[part].get(position + 1) {
            heap.push(Head {
                key: key_of(part, group),
                part,
                position: position + 1,
            });
        }
    }
    merged
}
