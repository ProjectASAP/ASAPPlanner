//! Holes in the IR: a part of a query whose value is fixed only when the
//! query is asked, with a domain the planner knows at planning time.
//!
//! Two representations, by what the hole parameterizes:
//! - an operator field (window range, quantile level, top-k size, limit) is
//!   a [`Slot`]: `Slot::Value(v)` or `Slot::Hole(id)`;
//! - rows (`host IN $Y`, `bytes > $T`) are a semi- or anti-join with a
//!   hole relation leaf (`NonASAPOp::HoleRelation`), whose rows
//!   arrive at binding time.
//!
//! The domain of each hole is declared once in the workload
//! (`asap_types::workload::Hole`), never in the IR: two queries
//! that differ only in what a hole holds at run time are one memo group.
//!

use std::collections::{BTreeSet, HashSet};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::operator::node::{Operator, OperatorNode};
use super::operator::AggIntent;
use super::schema::Schema;
use super::NonASAPOp;
use crate::workload::{HoleDomain, HoleValue};

/// The identity of one hole: `"{intent}.{variable}"` for a row hole
/// (`"triage.Y"`), `"{written_query_id}.c{n}"` for the `n`-th distinct
/// choice of a written query, in text order (`"q5.c0"`). Serialized as the
/// bare string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HoleId(pub String);

impl HoleId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

/// An operator field that is either a value or a hole. `Value(v)`
/// serializes, compares and hashes like `v`, so an IR without holes keeps
/// its JSON and its memo; `Hole(id)` serializes as `{"hole": "<id>"}`.
#[derive(Debug, Clone, PartialEq)]
pub enum Slot<T> {
    Value(T),
    Hole(HoleId),
}

impl<T> Slot<T> {
    /// The value, or `None` for a hole.
    pub fn value(&self) -> Option<&T> {
        match self {
            Slot::Value(value) => Some(value),
            Slot::Hole(_) => None,
        }
    }

    /// The value. Panics on a hole: planning and execution read only IR
    /// without holes, since `optimize` refuses a query that reads one.
    pub fn expect_value(&self) -> &T {
        match self {
            Slot::Value(value) => value,
            Slot::Hole(hole) => panic!("hole {} read where a value is required", hole.0),
        }
    }

    /// The hole, or `None` for a value.
    pub fn hole(&self) -> Option<&HoleId> {
        match self {
            Slot::Value(_) => None,
            Slot::Hole(hole) => Some(hole),
        }
    }

    /// The slot with `f` applied to its value; a hole stays the same hole.
    pub fn map<U>(&self, f: impl FnOnce(&T) -> U) -> Slot<U> {
        match self {
            Slot::Value(value) => Slot::Value(f(value)),
            Slot::Hole(hole) => Slot::Hole(hole.clone()),
        }
    }
}

/// A slot equals a value when it holds that value; a hole equals no value.
impl<T: PartialEq> PartialEq<T> for Slot<T> {
    fn eq(&self, other: &T) -> bool {
        self.value() == Some(other)
    }
}

impl<T> From<T> for Slot<T> {
    fn from(value: T) -> Self {
        Slot::Value(value)
    }
}

/// The serialized form of `Slot::Hole`: `{"hole": "<id>"}`, no other key.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HoleObject {
    hole: HoleId,
}

/// `Slot`'s serialized form: a hole object, else the bare value.
#[derive(Deserialize)]
#[serde(untagged)]
enum SlotForm<T> {
    Hole(HoleObject),
    Value(T),
}

impl<T: Serialize> Serialize for Slot<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Slot::Value(value) => value.serialize(serializer),
            Slot::Hole(hole) => HoleObject { hole: hole.clone() }.serialize(serializer),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Slot<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match SlotForm::deserialize(deserializer)? {
            SlotForm::Hole(object) => Slot::Hole(object.hole),
            SlotForm::Value(value) => Slot::Value(value),
        })
    }
}

/// `Slot<f64>` in the form of [`crate::serde_f64`]: a finite value as a
/// number, a non-finite one as a string, a hole as `{"hole": "<id>"}`.
pub(crate) mod slot_f64 {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{HoleObject, Slot};

    pub fn serialize<S: Serializer>(slot: &Slot<f64>, serializer: S) -> Result<S::Ok, S::Error> {
        match slot {
            Slot::Value(value) => crate::serde_f64::serialize(value, serializer),
            Slot::Hole(hole) => HoleObject { hole: hole.clone() }.serialize(serializer),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Slot<f64>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Form {
            Hole(HoleObject),
            Value(#[serde(deserialize_with = "crate::serde_f64::deserialize")] f64),
        }
        Ok(match Form::deserialize(deserializer)? {
            Form::Hole(object) => Slot::Hole(object.hole),
            Form::Value(value) => Slot::Value(value),
        })
    }
}

/// What a hole fills where an operator reads it: the kind of value a
/// `Slot` holds, or the rows of a hole relation of `schema`. A hole's
/// declared domain must be of this kind (`MemoGroupError::HoleKindMismatch`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum HoleUse<'a> {
    Range,
    Reduction,
    Measure,
    QuantileLevel,
    RowCount,
    Relation(&'a Schema),
}

impl HoleUse<'_> {
    /// Whether a hole of `domain` may fill this use: a choice of values of
    /// the slot's kind, or a relation of the same schema.
    pub(crate) fn fits(&self, domain: &HoleDomain) -> bool {
        match (self, domain) {
            (
                HoleUse::Relation(schema),
                HoleDomain::Relation {
                    schema: declared, ..
                },
            ) => *schema == declared,
            (HoleUse::Relation(_), HoleDomain::Choice { .. }) => false,
            (_, HoleDomain::Relation { .. }) => false,
            (slot, HoleDomain::Choice { alternatives }) => alternatives.iter().all(|alternative| {
                matches!(
                    (slot, &alternative.value),
                    (HoleUse::Range, HoleValue::Range(_))
                        | (HoleUse::Reduction, HoleValue::Reduction(_))
                        | (HoleUse::Measure, HoleValue::Measure(_))
                        | (HoleUse::QuantileLevel, HoleValue::QuantileLevel(_))
                        | (HoleUse::RowCount, HoleValue::RowCount(_))
                )
            }),
        }
    }
}

impl<C> Operator<C> {
    /// The holes this operator's own arguments read: every `Slot::Hole`
    /// among its fields (`TimeRange.range`, `Limit.n`,
    /// `Aggregate.reduction`, each measure, `Quantile.q`, `TopK.k`) and a
    /// `HoleRelation`'s id. Not its children's.
    ///
    /// Example: `TimeRange { range: Hole("q5.c0"), .. }` reads `{q5.c0}`;
    /// a `Join` over a `HoleRelation("triage.Y")` reads nothing
    /// itself (its right child does).
    pub fn own_holes(&self) -> BTreeSet<HoleId> {
        self.hole_uses()
            .into_iter()
            .map(|(hole, _)| hole.clone())
            .collect()
    }

    /// Each hole this operator's own arguments read, with what it fills.
    pub(crate) fn hole_uses(&self) -> Vec<(&HoleId, HoleUse<'_>)> {
        use NonASAPOp::*;
        let Operator::NonASAP(op) = self else {
            return Vec::new();
        };
        let mut uses = Vec::new();
        match op {
            HoleRelation { id, schema } => uses.push((id, HoleUse::Relation(schema))),
            TimeRange { range, .. } => uses.extend(range.hole().map(|h| (h, HoleUse::Range))),
            Limit { n, .. } => uses.extend(
                n.iter()
                    .filter_map(Slot::hole)
                    .map(|h| (h, HoleUse::RowCount)),
            ),
            Aggregate {
                reduction,
                measures,
                ..
            } => {
                uses.extend(reduction.hole().map(|h| (h, HoleUse::Reduction)));
                for measure in measures {
                    match measure {
                        Slot::Hole(h) => uses.push((h, HoleUse::Measure)),
                        Slot::Value(AggIntent::Quantile { q, .. }) => {
                            uses.extend(q.hole().map(|h| (h, HoleUse::QuantileLevel)))
                        }
                        Slot::Value(AggIntent::TopK { k }) => {
                            uses.extend(k.hole().map(|h| (h, HoleUse::RowCount)))
                        }
                        Slot::Value(_) => {}
                    }
                }
            }
            Scan { .. }
            | Values { .. }
            | Filter { .. }
            | Project { .. }
            | Join { .. }
            | SetOp { .. }
            | Concat { .. }
            | Dedup { .. }
            | Sort { .. }
            | BinaryOp { .. }
            | SQLWindowFunc { .. }
            | TimeShift { .. }
            | TimeRangeCover { .. }
            | PromqlVectorFromScalar(_)
            | PromqlRelabel { .. }
            | PromqlInfoEnrich { .. }
            | PromqlSeriesSample { .. }
            | PromqlSubquery { .. } => {}
        }
        uses
    }
}

impl OperatorNode {
    /// The holes the tree under this node reads: every node's own holes
    /// (`Operator::own_holes`), each shared node visited once.
    pub fn reads_holes(&self) -> BTreeSet<HoleId> {
        let mut holes = BTreeSet::new();
        let mut visited = HashSet::new();
        let mut pending = vec![self];
        while let Some(node) = pending.pop() {
            if !visited.insert(node as *const OperatorNode) {
                continue;
            }
            holes.extend(node.operator.own_holes());
            pending.extend(
                node.operator
                    .children()
                    .into_iter()
                    .map(|child| child.as_ref()),
            );
        }
        holes
    }
}
