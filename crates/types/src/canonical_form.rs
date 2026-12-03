//! A value's canonical form: a compact binary encoding of its serde data
//! model, written straight into a hasher ([`canonical_hash`]) or a reused
//! byte buffer ([`same_canonical_form`]), with no text in between.
//!
//! Memo hash-consing compares expressions by typed equality confirmed by
//! equal canonical forms, and hashes their canonical forms
//! (`stages::logical::memo::hash_consing`). It used to compare and hash
//! their JSON text: the canonical form makes the same decisions without
//! escaping strings or formatting floats.
//!
//! # Equality policy
//!
//! The encoding is injective over values of one type: every serde event
//! (unit, variant index, field name, sequence and map start and end, string
//! length) is written with its own tag, so two values of one type have equal
//! canonical forms iff they serialize to the same event sequence. Floats are
//! written as bit patterns, under a [`FloatBits`] policy:
//!
//! - [`FloatBits::SignedZeros`]: `0.0` and `-0.0` differ, as their JSON
//!   texts (`0.0`, `-0.0`) did; every NaN is one bit pattern. Used for
//!   hash-consing, always together with typed `==`, which already rejects
//!   NaN (`NaN != NaN`), so "typed `==` and equal canonical forms" is
//!   exactly "typed `==` and equal JSON": JSON wrote ±∞ and NaN as `null`,
//!   and typed `==` tells ±∞ apart and never accepts a NaN.
//! - [`FloatBits::NumericEquality`]: `0.0` and `-0.0` are one value, every
//!   NaN one bit pattern: a hash consistent with numeric `==`, for a
//!   `Hash` impl next to a derived `PartialEq`.

use std::hash::Hasher;

use serde::ser::Serialize;

/// How a float is written to the canonical form (module documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatBits {
    /// `0.0` and `-0.0` differ; every NaN is one value.
    SignedZeros,
    /// `0.0` and `-0.0` are one value; every NaN is one value.
    NumericEquality,
}

/// Feeds `value`'s canonical form to `hasher`, floats under `floats`.
pub fn canonical_hash<T: Serialize + ?Sized, H: Hasher>(
    _value: &T,
    _floats: FloatBits,
    _hasher: &mut H,
) {
    todo!("the canonical form")
}

/// Whether `left` and `right` have one canonical form, floats under
/// `floats` (module documentation).
pub fn same_canonical_form<T: Serialize + ?Sized>(
    _left: &T,
    _right: &T,
    _floats: FloatBits,
) -> bool {
    todo!("the canonical form")
}

#[cfg(test)]
mod tests;
