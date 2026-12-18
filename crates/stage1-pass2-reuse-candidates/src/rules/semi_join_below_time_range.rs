//! A semi-join with a hole relation over a `TimeRange` of a `Scan`, computed
//! below the time range: `Semi(TimeRange(Scan), H)` as
//! `TimeRange(Semi(Scan, H))`. A semi-join keeps some of its left input's
//! rows as they are, each with its time, so selecting rows and selecting a
//! window commute. The scan's consumer is then the semi-join, which a data
//! plane pushes into the scan as it does `key IN (the bound values)`: the
//! cost model charges the scan for the rows the hole selects. Example:
//! `count by user` of `auth` over 10 min where `host IN $Y`, `$Y` 5 of 20
//! hosts: the scan reads 1,500,000 of 6,000,000 rows.

use crate::rules::candidates::{add_candidates_per_input_parameters, add_group_computing_itself};
use crate::Pass2RuleError;
use asap_types::ir::operator::arguments::JoinKind;
use asap_types::ir::operator::HoleJoin;
use asap_types::ir::schema::DataType;
use asap_types::ir::{NonASAPOp, Operator, TimeRangeKind};
use asap_types::stages::{Memo, MemoGroupId, OriginOfCandidateForMemoGroup};

/// Adds to each group `Join { Semi, pred }(TimeRange(S), H)`, `S` a `Scan`
/// group and `H` a hole relation's, the candidate `TimeRange(Join { Semi,
/// pred }(S, H))`; the join's predicate reads the same columns, as the
/// time range keeps its input's. Only where the two commute: a range
/// window keeps rows by their time alone, while an instant window keeps
/// each series' latest row, so below one the predicate may read only
/// labels (Utf8 columns, the same on every row of a series). `value >
/// Y.t` keeps a series whose latest row is over the threshold above an
/// instant window, and its latest row over the threshold below it.
pub(crate) fn add_semi_joins_below_time_ranges(memo: &mut Memo) -> Result<(), Pass2RuleError> {
    if memo.holes().next().is_none() {
        return Ok(());
    }
    let expression = |group: MemoGroupId| &memo.groups()[group.0 as usize].expression;
    // (the join's group, the join over the scan, the time range over it)
    let mut additions: Vec<(MemoGroupId, Operator<MemoGroupId>, Operator<MemoGroupId>)> =
        Vec::new();
    for (index, group) in memo.groups().iter().enumerate() {
        let Operator::NonASAP(op) = &group.expression else {
            continue;
        };
        let Some(HoleJoin {
            kind: JoinKind::Semi,
            pred,
            left,
            right,
        }) = op.hole_join_where(|right| {
            matches!(
                expression(*right),
                Operator::NonASAP(NonASAPOp::HoleRelation { .. })
            )
        })
        else {
            continue;
        };
        let time_range = expression(*left);
        let Operator::NonASAP(NonASAPOp::TimeRange {
            child: scan, kind, ..
        }) = time_range
        else {
            continue;
        };
        if !matches!(expression(*scan), Operator::NonASAP(NonASAPOp::Scan { .. })) {
            continue;
        }
        let fields = &memo.groups()[left.0 as usize].group_properties.schema.fields;
        let reads_only_labels = pred.0.columns_referenced().into_iter().all(|column| {
            column >= fields.len() || fields[column].plain_dtype() == Some(&DataType::Utf8)
        });
        if *kind == TimeRangeKind::Instant && !reads_only_labels {
            continue;
        }
        let join = Operator::NonASAP(NonASAPOp::Join {
            kind: JoinKind::Semi,
            pred: pred.clone(),
            left: *scan,
            right: *right,
        });
        additions.push((MemoGroupId(index as u32), join, time_range.clone()));
    }
    for (group, join, time_range) in additions {
        let selected = add_group_computing_itself(
            memo,
            join,
            OriginOfCandidateForMemoGroup::SemiJoinBelowTimeRange,
        )?;
        add_candidates_per_input_parameters(
            memo,
            group,
            time_range.map_children(|_| selected),
            OriginOfCandidateForMemoGroup::SemiJoinBelowTimeRange,
        )?;
    }
    Ok(())
}
