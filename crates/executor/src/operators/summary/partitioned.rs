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

/// Rows of input folded per round of partition tasks: memory is checked
/// and cancellation seen after each.
pub(super) const WAVE_ROWS: usize = 1 << 18;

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
fn split(batch: &Batch, groups: &[usize], parts: usize) -> Result<Vec<Option<Batch>>, Error> {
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
fn fold_wave<W: Send>(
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
async fn next_wave<B: std::ops::Deref<Target = Batch>>(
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
fn part_count(context: &RunContext, rows: usize) -> usize {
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

/// Whether a build may split by group key at `context`'s parallelism
/// (its input size decides: [`part_count`]).
pub(super) fn splits_build(build: &PerGroupBuild<'_>, context: &RunContext) -> Result<bool, Error> {
    if context.parallelism() < 2 || build.groups.is_empty() {
        return Ok(false);
    }
    let updater = StateColumnUpdater::new(build.family, build.parameters)?;
    Ok(updater.groups_are_independent())
}

/// [`build_per_group_summary`] split by group key over up to
/// `context.parallelism()` parts; a small input runs on one thread.
pub(super) async fn build_per_group_summary_split(
    mut input: Input<'_, Batch>,
    build: PerGroupBuild<'_>,
    input_schema: &SchemaRef,
    output: &SchemaRef,
    context: &RunContext,
) -> Result<Batch, Error> {
    let mut done = false;
    let (first, first_rows) = next_wave(&mut input, &mut done).await?;
    let parts = part_count(context, first_rows);
    if parts < 2 {
        let input = futures::stream::iter(first.into_iter().map(Ok)).chain(input);
        return fold_build_input(input, build, input_schema, output, context).await;
    }
    let filter = build
        .filter
        .map(|filter| filter.at_evaluation_time(context));
    let filter = filter.as_deref();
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
    let mut wave = Some((first, first_rows));
    loop {
        let (batches, rows) = match wave.take() {
            Some(wave) => wave,
            None if done => break,
            None => next_wave(&mut input, &mut done).await?,
        };
        if rows > 0 {
            let refs: Vec<&Batch> = batches.iter().map(|batch| &**batch).collect();
            fold_wave(&refs, build.groups, &mut workers, context, |part, batch| {
                fold_build_rows(
                    &mut part.table,
                    &mut part.updater,
                    batch,
                    &build,
                    filter,
                    input_schema,
                )
            })?;
            workspace.set_bytes(
                workers
                    .iter()
                    .map(|part| part.updater.memory_bytes() + part.table.memory_bytes())
                    .sum(),
            )?;
            work.checkpoint_rows(rows).await?;
        }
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

impl MergePart {
    fn memory_bytes(&self) -> usize {
        self.table.memory_bytes()
            + self.merged.len()
                * std::mem::size_of::<Option<crate::summary_kernels::exact::ScalarState>>()
    }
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

/// The parts' groups so far as one batch of merged records, in key order.
fn merged_batch(
    workers: &mut [MergePart],
    family: &SummaryFamilyType,
    input_schema: &SchemaRef,
    output: &SchemaRef,
) -> Result<Batch, Error> {
    let mut merged: Vec<Vec<Option<crate::summary_kernels::exact::ScalarState>>> = workers
        .iter_mut()
        .map(|part| std::mem::take(&mut part.merged))
        .collect();
    let table_refs: Vec<&GroupTable> = workers.iter().map(|part| &part.table).collect();
    let order = groups_in_key_order(&table_refs);
    let records = order
        .iter()
        .map(|&(part, group)| {
            merged[part][group as usize]
                .take()
                .ok_or_else(|| invalid("every group has a row"))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    output_batch(
        &table_refs,
        &order,
        StateColumn::from_exact(family.clone(), records),
        input_schema,
        output,
    )
}

/// A grouped merge of exact states split by group key over up to
/// `context.parallelism()` parts, wave by wave (each wave's batches are
/// held only while it is folded). A small input, and the rest of an input
/// once a state is not an exact record (a keyed exact state merges as an
/// object), run on one thread, after the groups merged so far: a group's
/// records fold in input order either way.
pub(super) async fn merge_exact_split(
    mut input: Input<'_, Batch>,
    state_column: usize,
    groups: &[usize],
    shape: MergeOutput<'_>,
    input_schema: &SchemaRef,
    output: &SchemaRef,
    context: &RunContext,
) -> Result<Batch, Error> {
    use crate::summary_kernels::exact::ExactAccumulator;
    use crate::values::StateStorage;
    let family = &input_schema.fields[state_column].dtype;
    let mut done = false;
    let (first, first_rows) = next_wave(&mut input, &mut done).await?;
    let parts = part_count(context, first_rows);
    let one_thread = |before: Vec<Batch>, wave: Vec<crate::runtime::SharedValue<Batch>>, input| {
        let shared = |batch: crate::runtime::SharedValue<Batch>| Arc::new((*batch).clone());
        futures::stream::iter(before.into_iter().map(Arc::new).map(Ok))
            .chain(futures::stream::iter(wave.into_iter().map(shared).map(Ok)))
            .chain(futures::StreamExt::map(
                input,
                move |batch: Result<_, Error>| batch.map(shared),
            ))
    };
    if parts < 2 {
        let input = one_thread(Vec::new(), first, input);
        return fold_merge_input(
            input,
            state_column,
            groups,
            shape,
            input_schema,
            output,
            context,
        )
        .await;
    }
    let mut workers: Vec<MergePart> = (0..parts)
        .map(|_| MergePart {
            table: GroupTable::new(groups.to_vec()),
            merged: Vec::new(),
        })
        .collect();
    let mut work = Cooperative::new(context);
    let mut workspace = Workspace::new(context)?;
    let mut wave = Some((first, first_rows));
    loop {
        let (batches, rows) = match wave.take() {
            Some(wave) => wave,
            None if done => break,
            None => next_wave(&mut input, &mut done).await?,
        };
        if rows == 0 {
            continue;
        }
        let refs: Vec<&Batch> = batches.iter().map(|batch| &**batch).collect();
        let all_records = refs
            .par_iter()
            .map(|batch| holds_exact_records(batch, state_column))
            .collect::<Result<Vec<_>, Error>>()?
            .into_iter()
            .all(|exact| exact);
        if !all_records {
            let so_far = merged_batch(&mut workers, family, input_schema, output)?;
            drop(workspace);
            let input = one_thread(vec![so_far], batches, input);
            return fold_merge_input(
                input,
                state_column,
                groups,
                shape,
                input_schema,
                output,
                context,
            )
            .await;
        }
        fold_wave(&refs, groups, &mut workers, context, |part, batch| {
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
        workspace.set_bytes(workers.iter().map(MergePart::memory_bytes).sum())?;
        work.checkpoint_rows(rows).await?;
    }
    if workers.iter().all(|part| part.table.len() == 0) {
        let input = one_thread(Vec::new(), Vec::new(), input);
        return fold_merge_input(
            input,
            state_column,
            groups,
            shape,
            input_schema,
            output,
            context,
        )
        .await;
    }
    merged_batch(&mut workers, family, input_schema, output)
}
