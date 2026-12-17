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
use asap_types::ir::{NonASAPOp, Operator};
use asap_types::stages::{Memo, MemoGroupId, OriginOfCandidateForMemoGroup};

/// Adds to each group `Join { Semi, pred }(TimeRange(S), H)`, `S` a `Scan`
/// group and `H` a hole relation's, the candidate `TimeRange(Join { Semi,
/// pred }(S, H))`; the join's predicate reads the same columns, as the
/// time range keeps its input's.
pub(crate) fn add_semi_joins_below_time_ranges(memo: &mut Memo) -> Result<(), Pass2RuleError> {
    let expression = |group: MemoGroupId| &memo.groups()[group.0 as usize].expression;
    // (the join's group, the join over the scan, the time range over it)
    let mut additions: Vec<(MemoGroupId, Operator<MemoGroupId>, Operator<MemoGroupId>)> =
        Vec::new();
    for (index, group) in memo.groups().iter().enumerate() {
        let Operator::NonASAP(NonASAPOp::Join {
            kind: JoinKind::Semi,
            pred,
            left,
            right,
        }) = &group.expression
        else {
            continue;
        };
        let time_range = expression(*left);
        let Operator::NonASAP(NonASAPOp::TimeRange { child: scan, .. }) = time_range else {
            continue;
        };
        if !matches!(expression(*scan), Operator::NonASAP(NonASAPOp::Scan { .. }))
            || !matches!(
                expression(*right),
                Operator::NonASAP(NonASAPOp::HoleRelation { .. })
            )
        {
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
