//! A written constructor call supplies caller information. The compiler
//! uses the location of the opening parenthesis for a constructor initializer,
//! the attribute name for an attribute and the new keyword for a creation
//! (ECMA-334 5th ed 22.5.5.1, General, and 22.5.5.2, The CallerLineNumber
//! attribute).

use super::super::{
    Binder, BoundExpr, MethodSymbol, WrittenArguments, attribute_arguments::AttributeActuals,
};
use super::substitution::argument_span;
use alloc::{borrow::Cow, vec};
use lamella_syntax::ast::{Attribute, ConstructorInitializer};

impl Binder {
    pub(in crate::bound) fn caller_chain_defaults<'a>(
        &self,
        method: &'a MethodSymbol,
        initializer: &ConstructorInitializer,
        names: &WrittenArguments<'_>,
        arguments: &[BoundExpr],
    ) -> Cow<'a, MethodSymbol> {
        // A synthesized base call has only the declaration's span. An
        // explicit initializer has a separate span for the keyword.
        if initializer.span == initializer.call_span {
            return Cow::Borrowed(method);
        }
        self.parenthesized_defaults(method, names, arguments, initializer.call_span)
    }

    pub(in crate::bound) fn caller_attribute_defaults(
        &self,
        constructor: MethodSymbol,
        attribute: &Attribute,
        actuals: &AttributeActuals<'_>,
        arguments: &[BoundExpr],
    ) -> MethodSymbol {
        if !constructor
            .parameter_info
            .iter()
            .any(|p| p.caller.is_some())
        {
            return constructor;
        }
        // AttributeActuals omits field and property assignments and stores
        // no names at all when every constructor argument is positional.
        let positional;
        let names = if actuals.names.is_empty() {
            positional = vec![None; actuals.values.len()];
            &positional
        } else {
            &actuals.names
        };
        let result = self.caller_defaults(
            &constructor,
            names,
            arguments,
            attribute.span,
            attribute.span.start,
            |index| Some(argument_span(actuals.values.get(index)?)),
        );
        match result {
            Cow::Owned(updated) => updated,
            Cow::Borrowed(_) => constructor,
        }
    }
}
