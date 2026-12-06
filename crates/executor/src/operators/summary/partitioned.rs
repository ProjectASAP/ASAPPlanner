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
use crate::operators::partitioned::{fold_wave, groups_in_key_order, next_wave, part_count};
use rayon::prelude::*;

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
