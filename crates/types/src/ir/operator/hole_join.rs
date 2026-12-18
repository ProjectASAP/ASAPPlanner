//! A hole's key selection: a semi- or anti-join whose right input is a
//! hole relation. It keeps (semi) or drops (anti) its left input's rows
//! whose key the hole holds, as they are. Example: q2's `host IN $Y` is
//! `Join { Semi, host = Y.host, Scan(auth), HoleRelation(triage.Y) }`.

use std::rc::Rc;

use super::arguments::JoinKind;
use super::non_asap::NonASAPOp;
use crate::ir::scalar::{CompareOpKind, Predicate, ScalarExpr};
use crate::ir::schema::ColumnId;
use crate::ir::{Operator, OperatorNode};

/// The parts of a semi- or anti-join with a hole relation.
#[derive(Debug)]
pub struct HoleJoin<'a, C> {
    /// `Semi` or `Anti`.
    pub kind: JoinKind,
    /// Over the left input's columns, then the hole relation's.
    pub pred: &'a Predicate<C>,
    pub left: &'a C,
    /// The hole relation.
    pub right: &'a C,
}

impl<C> NonASAPOp<C> {
    /// This operator as a hole's key selection, when it is a semi- or
    /// anti-join and `is_hole_relation` says its right input is a hole
    /// relation. Children are ids (a memo group, a DAG node) the caller
    /// resolves; [`NonASAPOp::hole_join`] for a tree.
    pub fn hole_join_where(
        &self,
        is_hole_relation: impl FnOnce(&C) -> bool,
    ) -> Option<HoleJoin<'_, C>> {
        match self {
            NonASAPOp::Join {
                kind: kind @ (JoinKind::Semi | JoinKind::Anti),
                pred,
                left,
                right,
            } => is_hole_relation(right).then(|| HoleJoin {
                kind: kind.clone(),
                pred,
                left,
                right,
            }),
            _ => None,
        }
    }
}

impl<C> Operator<C> {
    /// Whether this is a hole relation leaf (`NonASAPOp::HoleRelation`).
    pub fn is_hole_relation(&self) -> bool {
        matches!(self, Operator::NonASAP(NonASAPOp::HoleRelation { .. }))
    }
}

impl NonASAPOp<Rc<OperatorNode>> {
    /// This operator as a hole's key selection
    /// ([`NonASAPOp::hole_join_where`]) in a tree.
    pub fn hole_join(&self) -> Option<HoleJoin<'_, Rc<OperatorNode>>> {
        self.hole_join_where(|right| right.operator.is_hole_relation())
    }
}

/// The keys a hole join's predicate `pred` selects: each equality between
/// a column of the left input (of `left_width` columns) and a column of
/// the hole relation, as `(left column, hole relation column)`. Example:
/// over `[host, user]`, `host = Y.host` (`Column(0) = Column(2)`) gives
/// `[(0, 0)]`; `n > Y.theta` and `host = 'a'` give none.
pub fn hole_key_columns<C>(pred: &ScalarExpr<C>, left_width: usize) -> Vec<(ColumnId, ColumnId)> {
    pred.conjuncts()
        .into_iter()
        .filter_map(|conjunct| match conjunct {
            ScalarExpr::Compare {
                left,
                op: CompareOpKind::Eq,
                right,
                ..
            } => match (left.as_ref(), right.as_ref()) {
                (ScalarExpr::Column(x), ScalarExpr::Column(y))
                    if (*x < left_width) != (*y < left_width) =>
                {
                    Some(((*x).min(*y), (*x).max(*y) - left_width))
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::scalar::ExprSemantics;
    use crate::ir::scalar::ScalarValue;
    use crate::ir::schema::{DataType, Field, Schema};

    fn compare(op: CompareOpKind, left: ScalarExpr, right: ScalarExpr) -> ScalarExpr {
        ScalarExpr::Compare {
            left: Box::new(left),
            op,
            right: Box::new(right),
            semantics: ExprSemantics::Sql,
        }
    }

    /// Over `[host, n]` and a hole of `[host, theta]`: `host = Y.host`
    /// either way round selects `(0, 0)`; `n > Y.theta`, `host = 'a'` and
    /// an equality between two left columns select nothing.
    #[test]
    fn a_hole_join_selects_the_keys_it_equates_with_the_hole() {
        let column = ScalarExpr::Column;
        let pred = ScalarExpr::conjunction(vec![
            compare(CompareOpKind::Eq, column(0), column(2)),
            compare(CompareOpKind::Eq, column(2), column(0)),
            compare(CompareOpKind::Gt, column(1), column(3)),
            compare(
                CompareOpKind::Eq,
                column(0),
                ScalarExpr::Literal(ScalarValue::Utf8("a".into())),
            ),
            compare(CompareOpKind::Eq, column(0), column(1)),
        ]);
        assert_eq!(hole_key_columns(&pred, 2), [(0, 0), (0, 0)]);
    }

    /// A semi-join with a hole relation is a hole join; one with a scan is
    /// not.
    #[test]
    fn only_a_join_with_a_hole_relation_is_a_hole_join() {
        let schema = Schema::new(vec![Field::plain("host", DataType::Utf8, false)]);
        let hole = crate::test_support::holes::hole_relation("triage.Y", &schema);
        let values = Rc::new(OperatorNode::with_schema(
            Operator::NonASAP(NonASAPOp::Values {
                rows: vec![],
                schema: schema.clone(),
            }),
            schema.clone(),
        ));
        let join = |right: &Rc<OperatorNode>| NonASAPOp::Join {
            kind: JoinKind::Semi,
            pred: Predicate(compare(
                CompareOpKind::Eq,
                ScalarExpr::Column(0),
                ScalarExpr::Column(1),
            )),
            left: values.clone(),
            right: right.clone(),
        };
        assert!(join(&hole).hole_join().is_some());
        assert!(join(&values).hole_join().is_none());
    }
}
