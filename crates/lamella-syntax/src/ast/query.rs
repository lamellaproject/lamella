//! A query carries the locations of the names and clauses that produced
//! its method calls (C# 3.0 spec 7.15.2, Query expression translation).

use super::{Expr, Identifier, Span, Vec};

/// The expression that replaces a query, together with its source locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryExpansion {
    /// The ordinary calls and lambdas that the binder will resolve.
    pub expression: Expr,
    /// The written parts that the binder needs for diagnostics and caller information.
    pub origins: QueryOrigins,
}

/// The locations belong to one query, including all its continuations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryOrigins {
    /// Each entry identifies one generated invocation.
    pub calls: Vec<QueryCall>,
    /// These declarations include the names that disappear inside a projection.
    pub ranges: Vec<QueryRange>,
    /// These uses need checks beyond ordinary lambda binding.
    pub uses: Vec<QueryUse>,
}

/// A call takes its location from a keyword or an individual ordering key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryCall {
    /// The name to look up on the source.
    pub method: &'static str,
    /// The keyword or key that introduces the operation.
    pub at: Span,
    /// The input to the operation.
    pub source: Span,
    /// The source expressions supplied as arguments, in call order.
    pub arguments: Vec<Span>,
    /// The new member of a projection introduced by `let`.
    pub binding: Option<Identifier>,
}

/// A declaration retains its place even if translation removes the final selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryRange {
    /// The identifier that introduces the variable.
    pub name: Identifier,
    /// An earlier range variable of this name is still in scope.
    pub duplicate: bool,
}

/// Operations whose meaning depends on where they appear in the query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryUse {
    /// The range variable itself is the target of a write.
    Write(Identifier),
    /// A reference argument names the range variable itself.
    Reference {
        /// The argument after the modifier.
        name: Identifier,
        /// The modifier is `out`.
        out: bool,
    },
    /// An await expression occurs directly in a generated selector.
    Await(Span),
    /// A name that fails lookup here may belong to the opposite side of a join.
    OppositeKey {
        /// The name as it occurs in the key.
        name: Identifier,
        /// The name occurs to the right of `equals`.
        right: bool,
    },
}
