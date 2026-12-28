//! Keep the full range of an object initializer for diagnostics that
//! point to its opening brace, even when a later member causes the error.

use crate::ast::{Initializer, MemberInitializer};
use crate::span::Span;
use alloc::vec::Vec;
use core::ops::Deref;

/// The assignments in an object initializer, in source order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMembers {
    /// The initializer's range, including both braces.
    pub span: Span,
    /// The individual assignments retain their own ranges.
    pub members: Vec<MemberInitializer>,
}

pub(super) fn initializer(open: Span, end: u32, members: Vec<MemberInitializer>) -> Initializer {
    Initializer::Object(ObjectMembers { span: Span::new(open.start, end), members })
}

impl Deref for ObjectMembers {
    type Target = [MemberInitializer];

    fn deref(&self) -> &Self::Target {
        &self.members
    }
}

impl<'a> IntoIterator for &'a ObjectMembers {
    type Item = &'a MemberInitializer;
    type IntoIter = core::slice::Iter<'a, MemberInitializer>;

    fn into_iter(self) -> Self::IntoIter {
        self.members.iter()
    }
}
