//! The one equality that makes two expressions one memo group, and two
//! candidates of a group one candidate: typed equality of the operator, its
//! arguments and input groups, confirmed by equal canonical forms
//! ([`same_value`], [`same_expression`]). [`Memo::find_or_add_group`] looks a group up
//! by it, Stage 0 included, and [`Memo::add_candidate`] finds a duplicate by
//! it. Parameters θ are not an argument of any operator (they are a
//! candidate's `LogicalProperties`), so builds of one family over one input
//! that differ only in θ are one group.
//!
//! [`Memo::find_or_add_group`]: super::Memo::find_or_add_group
//! [`Memo::add_candidate`]: super::Memo::add_candidate

use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;

use super::MemoGroupId;
use crate::ir::Operator;
use crate::stages::CandidateForMemoGroup;

/// A hash consistent with [`same_expression`], used only to narrow the
/// groups compared: SipHash over the expression's canonical form
/// (`crate::canonical_form`, signed zeros apart, every NaN one value).
pub(super) fn expression_hash(expression: &Operator<MemoGroupId>) -> u64 {
    let mut hasher = DefaultHasher::new();
    std::hash::Hash::hash(
        &serde_json::to_string(expression).expect("an expression over memo groups serializes"),
        &mut hasher,
    );
    hasher.finish()
}

/// Whether `left` and `right` are one expression (operator, arguments and
/// input groups), as [`same_value`] decides it.
pub(super) fn same_expression(left: &Operator<MemoGroupId>, right: &Operator<MemoGroupId>) -> bool {
    same_value(left, right)
}

/// Typed equality, confirmed by equal canonical forms
/// (`crate::canonical_form`, [`FloatBits::SignedZeros`]): numeric
/// `PartialEq` alone conflates signed zeros. The canonical form is
/// additional evidence, never a replacement for typed equality, which
/// rejects every NaN. Together they decide exactly as typed equality
/// confirmed by equal JSON texts did (`crate::canonical_form`'s policy),
/// without writing JSON.
pub(super) fn same_value<T: PartialEq + serde::Serialize>(left: &T, right: &T) -> bool {
    left == right
        && match (serde_json::to_string(left), serde_json::to_string(right)) {
            (Ok(left), Ok(right)) => left == right,
            _ => false,
        }
}

/// Whether `left` and `right` are one candidate of a group: the same
/// input requirements, so two readouts of one state with different required
/// accuracy are two candidates, and the same expression and logical
/// properties (parameters), each by [`same_value`]. Every typed comparison
/// runs before any canonical form is written: candidates of one group
/// mostly share their operator and differ in θ, and typed `==` on θ tells
/// them apart without writing the operator's canonical form.
pub(super) fn same_candidate(left: &CandidateForMemoGroup, right: &CandidateForMemoGroup) -> bool {
    left.input_requirements == right.input_requirements
        && same_value(&left.expression.operator, &right.expression.operator)
        && same_value(
            &left.logical_properties.parameters,
            &right.logical_properties.parameters,
        )
}

#[cfg(test)]
mod tests;
