//! The lift rule's cut with key selection (holes design, rules R1 and R4):
//! a summary state group over rows that a semi- or anti-join with a hole
//! relation selects is also computed from the same state kept per value of
//! the hole's columns over the static rows below the join, by selecting the
//! bound partitions at query time and, when the hole's columns are not
//! among the state's keys, merging them.
//!
//! Example: the exact count by `user` over `TimeRange(10m, auth ⋉ Y on
//! host)` gets the candidate `SummaryMerge { group_by: [user] }(Semi(F, Y
//! on host))`, where `F` is the exact count by `(host, user)` over
//! `TimeRange(10m, auth)`. `F` reads no hole, so it may be kept across
//! evaluations; the selection and the merge read `Y` at query time.

use std::collections::BTreeSet;

use crate::rules::candidates::{
    add_candidate_if_output_matches, add_candidates_per_input_parameters,
    add_group_computing_itself,
};
use crate::Pass2RuleError;
use asap_types::ir::operator::arguments::JoinKind;
use asap_types::ir::operator::Reduction;
use asap_types::ir::scalar::expr_ir::CompareOpKind;
use asap_types::ir::scalar::ColumnRef;
use asap_types::ir::schema::ColumnId;
use asap_types::ir::{ASAPOp, HoleId, NonASAPOp, Operator, Predicate, ScalarExpr};
use asap_types::stages::{
    listed_build_parameters, Memo, MemoGroupId, OriginOfCandidateForMemoGroup,
};
use asap_types::summary_type::{absorbed_holes, HoleRead, HoleShape, StateAtCut, SummaryInputExpr};

/// One semi- or anti-join with a hole relation between a state and its
/// static rows: its kind, its equi-join pairs (column of its left input,
/// column of the hole relation), and the hole relation's group and id.
struct HoleJoin {
    kind: JoinKind,
    pairs: Vec<(ColumnId, ColumnId)>,
    relation: MemoGroupId,
    hole: HoleId,
}

/// The rows below a state group, split at its hole joins: the row-wise
/// layers (`TimeRange`, `TimeShift`, a `Filter` reading no hole) above the
/// static rows, outermost first, and the hole joins, innermost first.
struct LiftedRows {
    row_wise_layers: Vec<Operator<MemoGroupId>>,
    joins: Vec<HoleJoin>,
    static_rows: MemoGroupId,
}

/// Adds, to every summary state group whose rows reach static rows through
/// row-wise layers and equi semi- or anti-joins with hole relations only,
/// the key-selection candidate over the fine state the capability check
/// (`absorbed_holes`) accepts: one build per listed θ of the fine state,
/// origin `Lift`.
pub(crate) fn add_key_selection_candidates(memo: &mut Memo) -> Result<(), Pass2RuleError> {
    for index in 0..memo.groups().len() {
        let state = MemoGroupId(index as u32);
        let Operator::ASAP(ASAPOp::SummaryAgg {
            child,
            summary_type,
            input,
            reduction: Reduction::Reduce(by),
            filter,
        }) = memo.groups()[index].expression.clone()
        else {
            continue;
        };
        if by.is_without() || reads_no_hole(memo, child) {
            continue;
        }
        let Some(lifted) = lifted_rows(memo, child) else {
            continue;
        };
        let group_keys: Vec<ColumnId> = by.keys().to_vec();
        let hole_columns: BTreeSet<ColumnId> = lifted
            .joins
            .iter()
            .flat_map(|join| join.pairs.iter().map(|&(left, _)| left))
            .collect();
        let mut partitions: Vec<ColumnId> = group_keys.to_vec();
        partitions.extend(hole_columns.iter().copied());
        partitions.sort_unstable();
        partitions.dedup();
        let names = column_names(memo, child);
        let name_of = |columns: &mut dyn Iterator<Item = ColumnId>| -> BTreeSet<String> {
            columns.map(|column| names[column].clone()).collect()
        };
        let state_at_cut = StateAtCut {
            summary_type: summary_type.clone(),
            partition_columns: name_of(&mut partitions.iter().copied()),
            item_columns: input.item.as_ref().map(named_columns).unwrap_or_default(),
            value_column: named_columns(&input.weight).into_iter().next(),
        };
        let holes: Vec<HoleRead> = lifted
            .joins
            .iter()
            .map(|join| HoleRead {
                hole: join.hole.clone(),
                shape: HoleShape::KeyValue,
                columns: join
                    .pairs
                    .iter()
                    .map(|&(left, _)| names[left].clone())
                    .collect(),
            })
            .collect();
        let absorbed = absorbed_holes(
            &state_at_cut,
            &name_of(&mut group_keys.iter().copied()),
            &holes,
            None,
        );
        if !holes.iter().all(|hole| absorbed.contains(&hole.hole)) {
            continue;
        }
        // The static rows `s`: the row-wise layers over the rows below the
        // joins. Every layer and join keeps its input's schema, so the
        // columns keep their positions.
        let mut rows = lifted.static_rows;
        for layer in lifted.row_wise_layers.iter().rev() {
            rows = add_group_computing_itself(
                memo,
                layer.clone().map_children(|_| rows),
                OriginOfCandidateForMemoGroup::Lift,
            )?;
        }
        let fine_expression = Operator::ASAP(ASAPOp::SummaryAgg {
            child: rows,
            summary_type: summary_type.clone(),
            input: input.clone(),
            reduction: Reduction::by(partitions.clone()),
            filter: filter.clone(),
        });
        let fine = memo.find_or_add_group(fine_expression.clone())?;
        let listed = listed_build_parameters(
            &fine_expression,
            &memo.groups()[fine.0 as usize].group_properties,
        );
        if memo.groups()[fine.0 as usize].candidates.is_empty() {
            for theta in listed {
                add_candidate_if_output_matches(
                    memo,
                    fine,
                    fine_expression.clone(),
                    theta,
                    OriginOfCandidateForMemoGroup::Lift,
                )?;
            }
        }
        if memo.groups()[fine.0 as usize].candidates.is_empty() {
            continue;
        }
        let merge_by = (partitions != group_keys).then(|| {
            group_keys
                .iter()
                .map(|key| partitions.iter().position(|p| p == key).expect("a key"))
                .collect::<Vec<_>>()
        });
        add_selection(memo, state, fine, &partitions, &lifted.joins, merge_by)?;
    }
    Ok(())
}

/// Adds to `state` the selection of `joins` over the group `states` (keyed
/// by `partitions` of the static rows' columns, then its state column) and,
/// with `merge_by`, the regrouping merge by those positions: one candidate
/// per θ of `states`.
fn add_selection(
    memo: &mut Memo,
    state: MemoGroupId,
    states: MemoGroupId,
    partitions: &[ColumnId],
    joins: &[HoleJoin],
    merge_by: Option<Vec<ColumnId>>,
) -> Result<(), Pass2RuleError> {
    let width = memo.groups()[states.0 as usize]
        .group_properties
        .schema
        .fields
        .len();
    let mut selected = states;
    let mut operator = None;
    for (index, join) in joins.iter().enumerate() {
        let pairs = join.pairs.iter().map(|&(left, right)| {
            let position = partitions
                .iter()
                .position(|p| *p == left)
                .expect("a hole column is a partition column");
            (position, width + right)
        });
        let join_operator = Operator::NonASAP(NonASAPOp::Join {
            kind: join.kind.clone(),
            pred: equi_predicate(pairs),
            left: selected,
            right: join.relation,
        });
        if index + 1 == joins.len() && merge_by.is_none() {
            operator = Some(join_operator);
        } else {
            selected = add_group_computing_itself(
                memo,
                join_operator,
                OriginOfCandidateForMemoGroup::Lift,
            )?;
        }
    }
    let operator = match (operator, merge_by) {
        (Some(join), _) => join,
        (None, merge_by) => Operator::ASAP(ASAPOp::SummaryMerge {
            children: vec![selected],
            group_by: merge_by,
        }),
    };
    add_candidates_per_input_parameters(memo, state, operator, OriginOfCandidateForMemoGroup::Lift)
}

/// After the chains rule: each key selection whose selected states are a
/// fine state group with a pane chain (a `SummaryMerge` over a `TimeRange`
/// over a `SummaryTumblingWindowChain` among its candidates) is added again
/// over the panes, below the pane merge, so a readout merges the panes of
/// the selected keys only (`|Y| × panes`), not every key's.
pub(crate) fn add_key_selections_over_panes(memo: &mut Memo) -> Result<(), Pass2RuleError> {
    let mut over_panes = Vec::new();
    for (index, group) in memo.groups().iter().enumerate() {
        for candidate in &group.candidates {
            if candidate.origin != OriginOfCandidateForMemoGroup::Lift {
                continue;
            }
            let Some((fine, joins, merge_by)) = selection_of(memo, &candidate.expression.operator)
            else {
                continue;
            };
            let Operator::ASAP(ASAPOp::SummaryAgg {
                reduction: Reduction::Reduce(by),
                ..
            }) = &memo.groups()[fine.0 as usize].expression
            else {
                continue;
            };
            let keys = by.keys().len();
            for fine_candidate in &memo.groups()[fine.0 as usize].candidates {
                let Operator::ASAP(ASAPOp::SummaryMerge {
                    children,
                    group_by: None,
                }) = &fine_candidate.expression.operator
                else {
                    continue;
                };
                let [panes] = children.as_slice() else {
                    continue;
                };
                let Operator::NonASAP(NonASAPOp::TimeRange { child, .. }) =
                    &memo.groups()[panes.0 as usize].expression
                else {
                    continue;
                };
                if !matches!(
                    memo.groups()[child.0 as usize].expression,
                    Operator::ASAP(ASAPOp::SummaryTumblingWindowChain { .. })
                ) {
                    continue;
                }
                over_panes.push((
                    MemoGroupId(index as u32),
                    *panes,
                    keys,
                    joins.clone(),
                    merge_by.clone(),
                ));
            }
        }
    }
    over_panes.sort_by_key(|entry| (entry.0, entry.1));
    over_panes.dedup_by_key(|entry| (entry.0, entry.1));
    for (state, panes, keys, joins, merge_by) in over_panes {
        // The panes' rows are (window_end, keys…, state): each key one
        // column right of its place in the fine state's rows.
        let joins: Vec<HoleJoin> = joins
            .into_iter()
            .map(|(kind, pairs, relation, hole)| HoleJoin {
                kind,
                pairs: pairs
                    .into_iter()
                    .map(|(left, right)| (left + 1, right))
                    .collect(),
                relation,
                hole,
            })
            .collect();
        let merge_by = match merge_by {
            Some(by) => by.iter().map(|&position| position + 1).collect(),
            None => (1..=keys).collect(),
        };
        add_pane_selection(memo, state, panes, &joins, merge_by)?;
    }
    Ok(())
}

/// Adds to `state` the selection of `joins` (left columns already the
/// panes' positions) over the pane group `panes`, merged by `merge_by`.
fn add_pane_selection(
    memo: &mut Memo,
    state: MemoGroupId,
    panes: MemoGroupId,
    joins: &[HoleJoin],
    merge_by: Vec<ColumnId>,
) -> Result<(), Pass2RuleError> {
    let width = memo.groups()[panes.0 as usize]
        .group_properties
        .schema
        .fields
        .len();
    let mut selected = panes;
    for join in joins {
        selected = add_group_computing_itself(
            memo,
            Operator::NonASAP(NonASAPOp::Join {
                kind: join.kind.clone(),
                pred: equi_predicate(
                    join.pairs
                        .iter()
                        .map(|&(left, right)| (left, width + right)),
                ),
                left: selected,
                right: join.relation,
            }),
            OriginOfCandidateForMemoGroup::Lift,
        )?;
    }
    add_candidates_per_input_parameters(
        memo,
        state,
        Operator::ASAP(ASAPOp::SummaryMerge {
            children: vec![selected],
            group_by: Some(merge_by),
        }),
        OriginOfCandidateForMemoGroup::Lift,
    )
}

/// A key-selection candidate's parts: the fine state group, each join
/// innermost first as (kind, pairs of fine position and hole relation
/// column after the fine state's columns, relation, hole), and the merge's
/// `group_by` (`None` without a merge).
#[allow(clippy::type_complexity)]
fn selection_of(
    memo: &Memo,
    operator: &Operator<MemoGroupId>,
) -> Option<(
    MemoGroupId,
    Vec<(JoinKind, Vec<(ColumnId, ColumnId)>, MemoGroupId, HoleId)>,
    Option<Vec<ColumnId>>,
)> {
    let (mut operator, merge_by) = match operator {
        Operator::ASAP(ASAPOp::SummaryMerge { children, group_by }) => {
            let [input] = children.as_slice() else {
                return None;
            };
            (
                &memo.groups()[input.0 as usize].expression,
                group_by.clone(),
            )
        }
        operator => (operator, None),
    };
    let mut joins = Vec::new();
    while let Operator::NonASAP(NonASAPOp::Join {
        kind,
        pred,
        left,
        right,
    }) = operator
    {
        let Operator::NonASAP(NonASAPOp::HoleRelation { id, .. }) =
            &memo.groups()[right.0 as usize].expression
        else {
            return None;
        };
        let left_width = memo.groups()[left.0 as usize]
            .group_properties
            .schema
            .fields
            .len();
        let pairs = equi_pairs(&pred.0, left_width)?;
        joins.push((kind.clone(), pairs, *right, id.clone()));
        operator = &memo.groups()[left.0 as usize].expression;
        if let Operator::ASAP(ASAPOp::SummaryAgg { .. }) = operator {
            joins.reverse();
            return Some((*left, joins, merge_by));
        }
    }
    None
}

/// The rows below a state ([`LiftedRows`]); `None` when anything but a
/// row-wise layer or an equi semi- or anti-join with a hole relation reads
/// a hole on the way down, or when no hole join is met.
fn lifted_rows(memo: &Memo, rows: MemoGroupId) -> Option<LiftedRows> {
    let mut row_wise_layers = Vec::new();
    let mut joins = Vec::new();
    let mut current = rows;
    while !reads_no_hole(memo, current) {
        let expression = &memo.groups()[current.0 as usize].expression;
        match expression {
            Operator::NonASAP(NonASAPOp::TimeRange { child, .. })
            | Operator::NonASAP(NonASAPOp::TimeShift { child, .. }) => {
                row_wise_layers.push(expression.clone());
                current = *child;
            }
            Operator::NonASAP(NonASAPOp::Filter { pred, child })
                if pred.0.operator_refs().is_empty() =>
            {
                row_wise_layers.push(expression.clone());
                current = *child;
            }
            Operator::NonASAP(NonASAPOp::Join {
                kind: kind @ (JoinKind::Semi | JoinKind::Anti),
                pred,
                left,
                right,
            }) => {
                let Operator::NonASAP(NonASAPOp::HoleRelation { id, .. }) =
                    &memo.groups()[right.0 as usize].expression
                else {
                    return None;
                };
                let left_width = memo.groups()[left.0 as usize]
                    .group_properties
                    .schema
                    .fields
                    .len();
                joins.push(HoleJoin {
                    kind: kind.clone(),
                    pairs: equi_pairs(&pred.0, left_width)?,
                    relation: *right,
                    hole: id.clone(),
                });
                current = *left;
            }
            _ => return None,
        }
    }
    if joins.is_empty() {
        return None;
    }
    joins.reverse();
    Some(LiftedRows {
        row_wise_layers,
        joins,
        static_rows: current,
    })
}

/// The pairs (left column, right column) of a conjunction of column
/// equalities between a left input of `left_width` columns and the right
/// one, right columns counted from the right input's first; `None` for any
/// other predicate (a threshold `bytes > Y.thresh`).
fn equi_pairs<C>(pred: &ScalarExpr<C>, left_width: usize) -> Option<Vec<(ColumnId, ColumnId)>> {
    let conjuncts: Vec<&ScalarExpr<C>> = match pred {
        ScalarExpr::BoolAnd(conjuncts) => conjuncts.iter().collect(),
        conjunct => vec![conjunct],
    };
    conjuncts
        .into_iter()
        .map(|conjunct| match conjunct {
            ScalarExpr::Compare {
                left,
                op: CompareOpKind::Eq,
                right,
                ..
            } => match (left.as_ref(), right.as_ref()) {
                (ScalarExpr::Column(a), ScalarExpr::Column(b))
                    if *a < left_width && *b >= left_width =>
                {
                    Some((*a, *b - left_width))
                }
                (ScalarExpr::Column(a), ScalarExpr::Column(b))
                    if *b < left_width && *a >= left_width =>
                {
                    Some((*b, *a - left_width))
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// `left = right` for each pair, as one conjunction.
fn equi_predicate(pairs: impl Iterator<Item = (ColumnId, ColumnId)>) -> Predicate<MemoGroupId> {
    let mut conjuncts: Vec<ScalarExpr<MemoGroupId>> = pairs
        .map(|(left, right)| ScalarExpr::Compare {
            left: Box::new(ScalarExpr::Column(left)),
            op: CompareOpKind::Eq,
            right: Box::new(ScalarExpr::Column(right)),
            semantics: asap_types::ir::ExprSemantics::Sql,
        })
        .collect();
    Predicate(match conjuncts.len() {
        1 => conjuncts.remove(0),
        _ => ScalarExpr::BoolAnd(conjuncts),
    })
}

fn reads_no_hole(memo: &Memo, group: MemoGroupId) -> bool {
    memo.groups()[group.0 as usize]
        .group_properties
        .reads_holes
        .is_empty()
}

fn column_names(memo: &Memo, group: MemoGroupId) -> Vec<String> {
    memo.groups()[group.0 as usize]
        .group_properties
        .schema
        .fields
        .iter()
        .map(|field| field.name.clone())
        .collect()
}

/// The column names `expr` reads by name: one for a named column, each of
/// a tuple's.
fn named_columns(expr: &SummaryInputExpr) -> Vec<String> {
    match expr {
        SummaryInputExpr::Column(ColumnRef::Named(name)) => vec![name.clone()],
        SummaryInputExpr::Tuple(items) => items.iter().flat_map(named_columns).collect(),
        _ => Vec::new(),
    }
}
