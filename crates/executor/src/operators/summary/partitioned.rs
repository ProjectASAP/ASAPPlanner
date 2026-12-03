//! Grouped summary builds and merges split by group key over rayon's
//! worker threads ([`RunContext::with_parallelism`]).
//!
//! Each input batch is split into `P` parts by a hash of its rows' group
//! keys (order kept), and worker `i` folds part `i` of every batch, in input
//! order, into its own group table and states. A group's rows all land in
//! one part and are folded in their input order, so its state is the state
//! one thread builds (a compensated sum adds in the same order; a sketch
//! sees the same items in the same order). The parts' groups are disjoint;
//! they are combined into the order one thread emits (groups by key) and
//! sealed once.
use super::*;
use crate::operators::group_table::label_arrays_of;
use crate::values::arrow_columns::text_dictionary_array;
use arrow::array::{Int64Array, StringArray, TimestampMillisecondArray};
use rayon::prelude::*;
use std::collections::BinaryHeap;
use std::hash::{BuildHasher, Hash, Hasher};

/// Rows of input folded per round of partition tasks: memory is checked
/// and cancellation seen after each.
pub(super) const WAVE_ROWS: usize = 1 << 18;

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
            let entries: Vec<u64> = (0..texts.len())
                .map(|entry| state.hash_one(texts.value(entry).as_bytes()))
                .collect();
            let keys = dictionary.keys();
            for row in 0..rows {
                mix(
                    row,
                    if keys.is_null(row) {
                        1
                    } else {
                        entries[keys.value(row) as usize]
                    },
                );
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
                let mut h = state.build_hasher();
                value.key()?.hash(&mut h);
                mix(row, h.finish());
            }
        }
    }
    Ok(hashes)
}

/// `batch` split into `parts` batches by group key, each keeping the input
/// order; `None` for a part with no row.
fn split(batch: &Batch, groups: &[usize], parts: usize) -> Result<Vec<Option<Batch>>, Error> {
    let hashes = row_hashes(batch, groups)?;
    let mut indices: Vec<Vec<u32>> = vec![Vec::new(); parts];
    for (row, hash) in hashes.into_iter().enumerate() {
        let part = ((hash >> 32) * parts as u64 >> 32) as usize;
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
fn fold_wave<W: Send>(
    wave: &[&Batch],
    groups: &[usize],
    workers: &mut [W],
    fold: impl Fn(&mut W, &Batch) -> Result<(), Error> + Sync,
) -> Result<(), Error> {
    let parts = workers.len();
    let splits = wave
        .par_iter()
        .map(|batch| split(batch, groups, parts))
        .collect::<Result<Vec<_>, Error>>()?;
    workers
        .par_iter_mut()
        .enumerate()
        .try_for_each(|(part, worker)| {
            splits
                .iter()
                .filter_map(|split| split[part].as_ref())
                .try_for_each(|batch| fold(worker, batch))
        })
}

/// Every part's groups, `(part, group)`, in the order one table over all
/// their rows lists them ([`GroupTable::groups_in_key_order`]): by each
/// group column's key bytes in turn. Groups of different parts never have
/// equal keys.
fn groups_in_key_order(tables: &[&GroupTable]) -> Vec<(usize, u32)> {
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

/// The output batch of parts' groups `order`: labels, then the state
/// column `states` whose state `i` is row `i`'s.
fn output_batch(
    tables: &[&GroupTable],
    order: &[(usize, u32)],
    states: StateColumn,
    input: &SchemaRef,
    output: &SchemaRef,
) -> Result<Batch, Error> {
    let mut arrays = label_arrays_of(tables, order, input)?;
    let mut columns = vec![None; arrays.len()];
    arrays.push(Arc::new(UInt32Array::from_iter_values(
        0..order.len() as u32,
    )));
    columns.push(Some(Arc::new(states)));
    Batch::from_parts(output.clone(), arrays, columns, order.len())
}

/// One part of a split build: its groups and their open states.
struct BuildPart {
    table: GroupTable,
    updater: StateColumnUpdater,
}

/// Whether a build splits by group key at `context`'s parallelism.
pub(super) fn splits_build(build: &PerGroupBuild<'_>, context: &RunContext) -> Result<bool, Error> {
    if context.parallelism() < 2 || build.groups.is_empty() {
        return Ok(false);
    }
    let updater = StateColumnUpdater::new(build.family, build.parameters)?;
    Ok(updater.groups_are_independent())
}

/// [`build_per_group_summary`] split by group key over
/// `context.parallelism()` parts.
pub(super) async fn build_per_group_summary_split(
    mut input: Input<'_, Batch>,
    build: PerGroupBuild<'_>,
    input_schema: &SchemaRef,
    output: &SchemaRef,
    context: &RunContext,
) -> Result<Batch, Error> {
    let filter = build
        .filter
        .map(|filter| filter.at_evaluation_time(context));
    let filter = filter.as_deref();
    let parts = context.parallelism();
    let mut workers = (0..parts)
        .map(|_| {
            Ok(BuildPart {
                table: GroupTable::new(build.groups.to_vec()),
                updater: StateColumnUpdater::new(build.family, build.parameters)?,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let mut work = Cooperative::new(context);
    let mut workspace = Workspace::new(context)?;
    let mut done = false;
    while !done {
        let mut wave = Vec::new();
        let mut rows = 0;
        while rows < WAVE_ROWS {
            match input.next().await {
                Some(batch) => {
                    let batch = batch?;
                    rows += batch.num_rows();
                    wave.push(batch);
                }
                None => {
                    done = true;
                    break;
                }
            }
        }
        if rows == 0 {
            continue;
        }
        let batches: Vec<&Batch> = wave.iter().map(|batch| &**batch).collect();
        fold_wave(&batches, build.groups, &mut workers, |part, batch| {
            fold_build_rows(
                &mut part.table,
                &mut part.updater,
                batch,
                &build,
                filter,
                input_schema,
            )
        })?;
        context.count_parallel_tasks(parts);
        workspace.set_bytes(
            workers
                .iter()
                .map(|part| part.updater.memory_bytes() + part.table.memory_bytes())
                .sum(),
        )?;
        work.checkpoint_rows(rows).await?;
    }
    let (tables, updaters): (Vec<GroupTable>, Vec<StateColumnUpdater>) = workers
        .into_iter()
        .map(|part| (part.table, part.updater))
        .unzip();
    let table_refs: Vec<&GroupTable> = tables.iter().collect();
    let order = groups_in_key_order(&table_refs);
    let states = StateColumnUpdater::gather(updaters, &order)?.seal();
    output_batch(&table_refs, &order, states, input_schema, output)
}

/// One part of a split exact merge: its groups and their merged records.
struct MergePart {
    table: GroupTable,
    merged: Vec<Option<crate::summary_kernels::exact::ScalarState>>,
}

/// Whether every state of `batch`'s column `state_column` is an exact
/// record (not a keyed exact state, which merges as an object).
fn holds_exact_records(batch: &Batch, state_column: usize) -> Result<bool, Error> {
    use crate::summary_kernels::exact::ExactAccumulator;
    use crate::values::StateStorage;
    let (states, indices) = state_indices(batch, state_column)?;
    Ok(match states.storage() {
        StateStorage::Exact(_) => true,
        _ => indices.values().iter().all(|&index| {
            states
                .state(index as usize)
                .as_any()
                .downcast_ref::<ExactAccumulator>()
                .and_then(ExactAccumulator::scalar)
                .is_some()
        }),
    })
}

/// A grouped merge of exact records split by group key over
/// `context.parallelism()` parts, over the whole input `batches`; `None`
/// (nothing merged) when some state is not an exact record.
pub(super) fn merge_exact_split(
    batches: &[&Batch],
    state_column: usize,
    groups: &[usize],
    input_schema: &SchemaRef,
    output: &SchemaRef,
    context: &RunContext,
) -> Result<Option<Batch>, Error> {
    use crate::summary_kernels::exact::{ExactAccumulator, ScalarState};
    use crate::values::StateStorage;
    let family = &input_schema.fields[state_column].dtype;
    if !batches
        .par_iter()
        .map(|batch| holds_exact_records(batch, state_column))
        .collect::<Result<Vec<_>, Error>>()?
        .into_iter()
        .all(|exact| exact)
    {
        return Ok(None);
    }
    let parts = context.parallelism();
    let mut workers: Vec<MergePart> = (0..parts)
        .map(|_| MergePart {
            table: GroupTable::new(groups.to_vec()),
            merged: Vec::new(),
        })
        .collect();
    fold_wave(batches, groups, &mut workers, |part, batch| {
        let ids = part.table.group_ids(batch)?;
        part.merged.resize(part.table.len(), None);
        let (states, indices) = state_indices(batch, state_column)?;
        for (row, &group) in ids.iter().enumerate() {
            let index = indices.value(row) as usize;
            let record = match states.storage() {
                StateStorage::Exact(records) => records.get(index),
                _ => states
                    .state(index)
                    .as_any()
                    .downcast_ref::<ExactAccumulator>()
                    .and_then(ExactAccumulator::scalar)
                    .cloned()
                    .ok_or_else(|| invalid("exact merge input is not a record"))?,
            };
            fold_record(&mut part.merged[group as usize], record)?;
        }
        Ok(())
    })?;
    context.count_parallel_tasks(parts);
    let table_refs: Vec<&GroupTable> = workers.iter().map(|part| &part.table).collect();
    let order = groups_in_key_order(&table_refs);
    let mut merged: Vec<Vec<Option<ScalarState>>> = workers
        .iter_mut()
        .map(|part| std::mem::take(&mut part.merged))
        .collect();
    let records = order
        .iter()
        .map(|&(part, group)| {
            merged[part][group as usize]
                .take()
                .ok_or_else(|| invalid("every group has a row"))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let table_refs: Vec<&GroupTable> = workers.iter().map(|part| &part.table).collect();
    output_batch(
        &table_refs,
        &order,
        StateColumn::from_exact(family.clone(), records),
        input_schema,
        output,
    )
    .map(Some)
}
