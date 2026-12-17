//! `SummaryJoin`, the per-binding readout: one estimate per row of its
//! outer input (the rows bound to a hole), read from the state its
//! partition keys select at the row's parameter.
//!
//! Example: `count(*) … WHERE host = $H` over one Count-Min over `host`:
//! for the bound row `(h0)`, the state's point count of item `h0`.

use super::*;
use crate::summary_kernels::state_column_updater::item_text;
use planner_types::summary_type::{SketchStatistic, StatisticKind};

impl Operator {
    /// The per-binding readout of `inner`'s states (one per value of its
    /// partition columns, the state its first summary column) for each row
    /// of `outer`: `partition_keys` pairs an outer column with an inner
    /// partition column (empty when `inner` holds one state); `query` is
    /// read at the outer row's `parameter` column: `ItemFrequency` the
    /// count of the row's item, `Rank` the count of values above the row's
    /// threshold (the state's count minus its rank there). The output is
    /// the outer row, then the estimate.
    pub fn summary_join(
        inner: SchemaRef,
        outer: SchemaRef,
        partition_keys: Vec<(usize, usize)>,
        query: StatisticKind,
        parameter: usize,
        output: SchemaRef,
    ) -> Result<Self, Error> {
        let state = inner
            .fields
            .iter()
            .position(|field| !matches!(field.dtype, SummaryFamilyType::Plain(_)))
            .ok_or_else(|| {
                invalid(&format!(
                    "a per-binding readout reads states: {:?} | {:?}",
                    inner.fields, outer.fields
                ))
            })?;
        if !matches!(query, StatisticKind::ItemFrequency | StatisticKind::Rank) {
            return Err(invalid("a per-binding readout reads ItemFrequency or Rank"));
        }
        for &(o, i) in &partition_keys {
            plain(&outer, o)?;
            plain(&inner, i)?;
        }
        plain(&outer, parameter)?;
        if output.fields.len() != outer.fields.len() + 1
            || output.fields[..outer.fields.len()] != outer.fields[..]
            || !matches!(
                output.fields.last().map(|field| &field.dtype),
                Some(SummaryFamilyType::Plain(
                    DataType::Float64 | DataType::Int64
                ))
            )
        {
            return Err(invalid(
                "a per-binding readout outputs its outer row and one number",
            ));
        }
        Ok(Self {
            kind: Kind::SummaryJoin {
                state,
                partition_keys,
                query,
                parameter,
            },
            inputs: vec![inner, outer],
            output,
        })
    }
}

/// Runs a `SummaryJoin`: its inputs are the states, then the outer rows.
pub(in crate::operators) fn execute<'a>(
    operator: &'a Operator,
    mut inputs: Vec<Input<'a, Batch>>,
    context: RunContext,
) -> Result<OutputStream<'a, Batch>, Error> {
    let Kind::SummaryJoin {
        state,
        partition_keys,
        query,
        parameter,
    } = &operator.kind
    else {
        unreachable!("a SummaryJoin")
    };
    let outer = inputs.pop().ok_or_else(|| invalid("outer input missing"))?;
    let inner = inputs.pop().ok_or_else(|| invalid("inner input missing"))?;
    Ok(futures::stream::once(async move {
        let (inner, outer) = futures::try_join!(
            collect_batch(inner, &operator.inputs[0], &context),
            collect_batch(outer, &operator.inputs[1], &context)
        )?;
        let (inner, outer) = (&inner.batch, &outer.batch);
        let (states, indices) = state_indices(inner, *state)?;
        // Each state row by its partition key's text.
        let key = |batch: &Batch, row: usize, columns: &mut dyn Iterator<Item = usize>| {
            columns
                .map(|column| {
                    let SummaryFamilyType::Plain(dtype) = &batch.schema().fields[column].dtype
                    else {
                        unreachable!("validated plain key column")
                    };
                    let value = crate::values::arrow_columns::decode_cell(
                        batch.column(column).as_ref(),
                        dtype,
                        row,
                    )
                    .unwrap_or(Value::Null);
                    item_text(&value)
                })
                .collect::<Result<Vec<_>, Error>>()
        };
        let mut state_of_key = std::collections::HashMap::new();
        for row in 0..inner.num_rows() {
            let key = key(inner, row, &mut partition_keys.iter().map(|&(_, i)| i))?;
            state_of_key.insert(key, indices.value(row) as usize);
        }
        let integral = matches!(
            operator.output.fields.last().map(|field| &field.dtype),
            Some(SummaryFamilyType::Plain(DataType::Int64))
        );
        let mut rows = outer.to_rows();
        for (row, values) in rows.iter_mut().enumerate() {
            let key = key(outer, row, &mut partition_keys.iter().map(|&(o, _)| o))?;
            let parameter = values[*parameter].clone();
            // No state for the row's key: no row was counted for it.
            let estimate = match state_of_key.get(&key) {
                None => 0.0,
                Some(&index) => {
                    let summary = states.state(index);
                    let estimate = |statistic: &SketchStatistic| {
                        summary
                            .estimate(statistic)
                            .map_err(|e| Error::Operator(e.to_string()))
                    };
                    let total = SketchStatistic::PointCount {
                        key: planner_types::ir::scalar::ColumnRef::SampleValue,
                        value: None,
                    };
                    match query {
                        StatisticKind::ItemFrequency => estimate(&SketchStatistic::PointCount {
                            key: planner_types::ir::scalar::ColumnRef::SampleValue,
                            value: Some(item_text(&parameter)?),
                        })?,
                        _ => {
                            let threshold = match &parameter {
                                Value::Float64(x) => *x,
                                Value::Int64(n) => *n as f64,
                                other => {
                                    return Err(invalid(&format!(
                                        "a rank threshold cannot be {other:?}"
                                    )))
                                }
                            };
                            estimate(&total)?
                                - estimate(&SketchStatistic::Rank { value: threshold })?
                        }
                    }
                }
            };
            values.push(match integral {
                true => Value::Int64(estimate.round() as i64),
                false => Value::Float64(estimate),
            });
        }
        let batch = Batch::try_new(operator.output.clone(), rows)?;
        let _reservation = context.reserve(batch.memory_bytes())?;
        Ok(batch)
    })
    .boxed_local())
}
