//! Fill omitted arguments of a collection element after selecting Add
//! (ECMA-334 5th ed 12.7.11.4, Collection initializers, and 22.5.5.1,
//! General).

use super::super::{Binder, BoundExpr, MethodSymbol, WrittenArguments};
use super::substitution::argument_span;
use super::{LanguageVersion, Span};
use alloc::borrow::Cow;

impl Binder {
    pub(in crate::bound) fn caller_add_defaults(
        &self,
        method: MethodSymbol,
        names: &WrittenArguments<'_>,
        arguments: &[BoundExpr],
        element: Span,
    ) -> MethodSymbol {
        // The initializer calls Add implicitly. The rule for explicit
        // invocations leaves its defaults in place through C# 7.3.
        if self.language_version() < LanguageVersion::CSharp8 {
            return method;
        }
        let result =
            self.caller_defaults(&method, names, arguments, element, element.start, |index| {
                let span = argument_span(&names.syntax.get(index)?.value);
                // An extension can ask for the text of its receiver (C# 10
                // proposal, CallerArgumentExpression).
                if method.is_static && index == 0 {
                    let unit = self.model.caller_units.get(self.source_unit)?;
                    return Some(unit.source.as_ref()?.initializer_receiver(span));
                }
                Some(span)
            });
        match result {
            Cow::Owned(updated) => updated,
            Cow::Borrowed(_) => method,
        }
    }
}
