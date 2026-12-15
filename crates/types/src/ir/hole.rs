//! Holes in the IR: a part of a query whose value is fixed only when the
//! query is asked, with a domain the planner knows at planning time.
//!
//! Two representations, by what the hole parameterizes:
//! - an operator field (window range, quantile level, top-k size, limit) is
//!   a [`Slot`]: `Slot::Value(v)` as before, or `Slot::Hole(id)`;
//! - rows (`host IN $Y`, `bytes > $T`) are a semi- or anti-join with a
//!   hole relation leaf (`NonASAPOp::HoleRelation`), whose rows
//!   arrive at binding time.
//!
//! The domain of each hole is declared once in the workload
//! (`asap_types::workload::Hole`), never in the IR: two queries
//! that differ only in what a hole holds at run time are one memo group.
//!
//! STEP 2 TEST STUBS: the types are declared; the behavior (serde of
//! `Slot`, `Operator::own_holes`) is `todo!()` until the
//! implementation lands. The operator fields are not `Slot`s yet.

use std::collections::BTreeSet;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::operator::node::Operator;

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

impl<T: Serialize> Serialize for Slot<T> {
    fn serialize<S: Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        todo!("holes step 2: Value as bare T, Hole as {{\"hole\": id}}")
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Slot<T> {
    fn deserialize<D: Deserializer<'de>>(_deserializer: D) -> Result<Self, D::Error> {
        todo!("holes step 2: {{\"hole\": id}} as Hole, anything else as Value(T)")
    }
}

impl<C> Operator<C> {
    /// The holes this operator's own arguments read: every
    /// `Slot::Hole` among its fields (`TimeRange.range`, `Limit.n`,
    /// `Aggregate.reduction`, each measure, `Quantile.q`, `TopK.k`) and a
    /// `HoleRelation`'s id. Not its children's.
    ///
    /// Example: `TimeRange { range: Hole("q5.c0"), .. }` reads `{q5.c0}`;
    /// a `Join` over a `HoleRelation("triage.Y")` reads nothing
    /// itself (its right child does).
    pub fn own_holes(&self) -> BTreeSet<HoleId> {
        todo!("holes step 2: own_holes")
    }
}
