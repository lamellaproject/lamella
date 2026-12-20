//! Track the possible inputs to a logical pattern across runtime types.

use super::{Relation, SpecialType, TypeSymbol};
use crate::conversion::nullable_underlying;
use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;

/// Each ordered type has its own intervals. A type without an entry takes the
/// default answer. For example, negating a test for positive boxed integers
/// accepts every other type as well as null (C# 9.0 proposal, Pattern-matching
/// changes for C# 9.0, Pattern Combinators).
#[derive(Default)]
pub(crate) struct PatternValues {
    ranges: Vec<Relation>,
    other_types: bool,
    null: bool,
    // Only strings whose answer differs from the default need an entry.
    strings: BTreeSet<Box<[u16]>>,
    other_strings: bool,
}

impl PatternValues {
    pub(crate) fn ordered(range: Relation) -> Self {
        Self {
            ranges: alloc::vec![range],
            ..Self::default()
        }
    }

    pub(crate) fn null() -> Self {
        Self {
            null: true,
            ..Self::default()
        }
    }

    pub(crate) fn strings() -> Self {
        Self {
            other_strings: true,
            ..Self::default()
        }
    }

    pub(crate) fn string(value: Box<[u16]>) -> Self {
        Self {
            strings: BTreeSet::from([value]),
            ..Self::default()
        }
    }

    pub(crate) fn complement(mut self) -> Self {
        self.ranges = self.ranges.into_iter().map(Relation::complement).collect();
        self.other_types = !self.other_types;
        self.null = !self.null;
        self.other_strings = !self.other_strings;
        self
    }

    pub(crate) fn intersect(mut self, mut other: Self) -> Option<Self> {
        let mut ranges = Vec::new();
        for a in self.ranges {
            if let Some(index) = other.ranges.iter().position(|b| b.target == a.target) {
                ranges.push(a.intersect(other.ranges.swap_remove(index))?);
            } else if other.other_types {
                ranges.push(a);
            }
        }
        if self.other_types {
            ranges.extend(other.ranges);
        }
        self.ranges = ranges;
        self.other_types &= other.other_types;
        self.null &= other.null;
        match (self.other_strings, other.other_strings) {
            (false, false) => self.strings.retain(|s| other.strings.contains(s)),
            (false, true) => self.strings.retain(|s| !other.strings.contains(s)),
            (true, false) => {
                other.strings.retain(|s| !self.strings.contains(s));
                self.strings = other.strings;
            }
            (true, true) => self.strings.extend(other.strings),
        }
        self.other_strings &= other.other_strings;
        Some(self)
    }

    pub(crate) fn alternatives(parts: Vec<Self>) -> Option<Self> {
        // Sort a long list of constants of one type just once.
        if let Some(first) = parts.first()?.only_range()
            && parts
                .iter()
                .all(|p| p.only_range().is_some_and(|r| r.target == first.target))
        {
            let ranges = parts.into_iter().flat_map(|p| p.ranges).collect();
            return Relation::alternatives(ranges).map(Self::ordered);
        }
        let mut gaps = parts.into_iter().map(Self::complement);
        let first = gaps.next()?;
        gaps.try_fold(first, Self::intersect).map(Self::complement)
    }

    fn only_range(&self) -> Option<&Relation> {
        if self.null || self.other_types || self.other_strings || !self.strings.is_empty() {
            return None;
        }
        match &*self.ranges {
            [range] => Some(range),
            _ => None,
        }
    }

    /// A switch can use a single interval list only if it accounts
    /// for every possible match on this input.
    pub(crate) fn into_relation(mut self, input: &TypeSymbol) -> Option<Relation> {
        if self.only_range().is_some() {
            return self.ranges.pop();
        }
        self.ranges.into_iter().find(|r| r.target == *input)
    }

    pub(crate) fn known(&self, input: &TypeSymbol) -> Option<bool> {
        let underlying = nullable_underlying(input);
        let ty = underlying.unwrap_or(input);
        let result = if let Some(range) = self.ranges.iter().find(|r| r.target == *ty) {
            if !range.is_empty() && !range.is_full() {
                return None;
            }
            range.is_full()
        } else if *ty == TypeSymbol::Special(SpecialType::String) {
            return (self.strings.is_empty() && self.null == self.other_strings)
                .then_some(self.null);
        } else {
            let all = self.other_types;
            return (self.null == all
                && self.other_strings == all
                && self.strings.is_empty()
                && self
                    .ranges
                    .iter()
                    .all(|r| if all { r.is_full() } else { r.is_empty() }))
            .then_some(all);
        };
        (underlying.is_none() || self.null == result).then_some(result)
    }
}
