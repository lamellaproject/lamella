//! Supply caller information for the indices of the selected accessor
//! (ECMA-334 5th ed 22.5.5.1, General, and C# 10 proposal,
//! CallerArgumentExpression).

use super::super::{Binder, BoundExpr, MethodSymbol, WrittenArguments, arguments::IndexOperands};
use super::substitution::argument_span;
use super::{LanguageVersion, Span};
use alloc::{borrow::Cow, vec::Vec};
use lamella_syntax::ast::Argument;

impl Binder {
    pub(in crate::bound) fn caller_index_spans(
        &self,
        builtin: bool,
        syntax: &[Argument],
    ) -> Vec<Span> {
        if builtin || self.language_version() < LanguageVersion::CSharp8 {
            return Vec::new();
        }
        syntax
            .iter()
            .map(|index| argument_span(&index.value))
            .collect()
    }

    pub(in crate::bound) fn caller_index_defaults(
        &self,
        method: MethodSymbol,
        names: &WrittenArguments<'_>,
        arguments: &[BoundExpr],
        span: Span,
        pending: &IndexOperands,
    ) -> MethodSymbol {
        let Some(position) = self.caller_position(&method, span) else {
            return method;
        };
        // The signature here contains only indices. A setter receives its
        // value after the binder fills and reorders the index arguments.
        let result = self.caller_defaults(&method, names, arguments, span, position, |index| {
            pending.caller_spans.get(index).copied().or_else(|| {
                // A store through a ref return can retry the access as a
                // getter after the setter has consumed the pending indices.
                Some(argument_span(&names.syntax.get(index)?.value))
            })
        });
        match result {
            Cow::Owned(updated) => updated,
            Cow::Borrowed(_) => method,
        }
    }
}
