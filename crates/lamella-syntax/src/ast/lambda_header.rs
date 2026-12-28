//! The parts of a lambda header used in signature inference.

use super::{Box, TypeRef};

/// A lambda can supply its own return type (C# 10 proposal, Lambda improvements).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LambdaHeader {
    /// The type before the parameter list, including the span of the type itself.
    pub result: Option<Box<TypeRef>>,
}
