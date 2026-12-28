//! Supply caller information after overload resolution, while the selected
//! declaration still has parameter names and defaults (ECMA-334 5th ed
//! 22.5.5.1, General).

use super::super::{
    BoundExpr, DefaultLiteral, MethodSymbol, NamedSlot, WrittenArguments, integer_literal,
    map_arguments, named_slots,
};
use super::{
    Binder, CallerUnit, Kind, LanguageVersion, Literal, Parameter, Span, SpecialType, TypeSymbol,
};
use alloc::{borrow::Cow, vec::Vec};
use lamella_syntax::ast::{Expr, ExprKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallerKind {
    Line,
    File,
    Member,
    Expression(usize),
}

impl Kind {
    pub(super) fn resolve<'a>(
        self,
        argument: Option<&str>,
        mut names: impl Iterator<Item = &'a str>,
    ) -> Option<CallerKind> {
        Some(match self {
            Self::Line => CallerKind::Line,
            Self::File => CallerKind::File,
            Self::Member => CallerKind::Member,
            Self::Expression => {
                let name = argument.filter(|name| !name.is_empty())?;
                CallerKind::Expression(names.position(|p| p == name)?)
            }
        })
    }
}

// Use the original operand so that inner whitespace, comments and escapes
// survive conversion and reordering (C# 10 proposal, CallerArgumentExpression).
pub(super) fn argument_span(mut value: &Expr) -> Span {
    loop {
        match &value.kind {
            ExprKind::Parenthesized(inner)
            | ExprKind::Checked(inner)
            | ExprKind::Unchecked(inner)
            | ExprKind::RefArgument { operand: inner, .. } => value = inner,
            _ => return value.span,
        }
    }
}

impl CallerUnit {
    fn caller_literal(
        &self,
        kind: CallerKind,
        position: u32,
        argument: impl FnOnce(usize) -> Option<Span>,
    ) -> Option<(Literal, SpecialType)> {
        let text = match kind {
            CallerKind::Line => {
                let (number, _) = self.source.as_ref()?.location(position)?;
                return Some((integer_literal(i64::from(number)), SpecialType::Int32));
            }
            CallerKind::File => self.source.as_ref()?.location(position)?.1?,
            CallerKind::Member => self.member_name(position)?,
            CallerKind::Expression(parameter) => {
                self.source.as_ref()?.text(argument(parameter)?)?
            }
        };
        Some((
            Literal::String(text.encode_utf16().collect()),
            SpecialType::String,
        ))
    }
}

type Fills = (Vec<(TypeSymbol, DefaultLiteral)>, Option<Vec<NamedSlot>>);

impl Binder {
    pub(crate) fn caller_declarations(
        &mut self,
        enclosing: &TypeSymbol,
        parameters: &[Parameter],
    ) -> Vec<Option<CallerKind>> {
        if self.language_version() < LanguageVersion::CSharp5
            || parameters.iter().all(|p| p.attributes.is_empty())
        {
            return Vec::new();
        }
        let parameters = self.model.partial_methods.caller_parameters(self.source_unit, parameters);
        parameters
            .iter()
            .map(|parameter| {
                parameter.default_value.as_ref()?;
                let marker = self
                    .caller_markers(enclosing, parameter)
                    .into_iter()
                    .min_by_key(|m| m.kind)?;
                marker.kind.resolve(
                    marker.argument.as_deref(),
                    parameters.iter().map(|p| &*p.name),
                )
            })
            .collect()
    }

    // Only a call that omits an attributed parameter needs a private
    // copy. The original symbol still identifies the winning candidate
    // when the binder looks up its declaring interface.
    pub(in crate::bound) fn caller_defaults<'a>(
        &self,
        method: &'a MethodSymbol,
        names: &[Option<(&str, Span)>],
        arguments: &[BoundExpr],
        span: Span,
        position: u32,
        argument_span: impl Fn(usize) -> Option<Span>,
    ) -> Cow<'a, MethodSymbol> {
        let mut result = Cow::Borrowed(method);
        if self.language_version() < LanguageVersion::CSharp5
            || !method.parameter_info.iter().any(|p| p.caller.is_some())
        {
            return result;
        }
        let Some(unit) = self.model.caller_units.get(self.source_unit) else {
            return result;
        };
        let Some(slots) = map_arguments(method, names) else {
            return result;
        };
        let argument = |parameter: usize| {
            if self.language_version() < LanguageVersion::CSharp8 {
                return None;
            }
            let index = slots.get(parameter).copied().flatten()?;
            if method.is_params
                && parameter + 1 == method.parameters.len()
                && !self.assignable(arguments.get(index)?, &method.parameters[parameter])
            {
                return Some(span);
            }
            argument_span(index)
        };
        for (i, (slot, parameter)) in slots.iter().zip(&method.parameter_info).enumerate() {
            if slot.is_none()
                && parameter.default.is_some()
                && let Some(kind) = parameter.caller
                && let Some((literal, ty)) = unit.caller_literal(kind, position, argument)
            {
                let target = &mut result.to_mut().parameter_info[i];
                target.default = Some(literal);
                target.default_type = Some(ty);
            }
        }
        result
    }

    pub(in crate::bound) fn caller_written_defaults<'a>(
        &self,
        method: &'a MethodSymbol,
        names: &WrittenArguments<'_>,
        arguments: &[BoundExpr],
        span: Span,
        position: u32,
    ) -> Cow<'a, MethodSymbol> {
        self.caller_defaults(method, names, arguments, span, position, |index| {
            Some(argument_span(&names.syntax.get(index)?.value))
        })
    }

    pub(super) fn caller_position(&self, method: &MethodSymbol, span: Span) -> Option<u32> {
        if !method.parameter_info.iter().any(|p| p.caller.is_some()) {
            return None;
        }
        let unit = self.model.caller_units.get(self.source_unit)?;
        unit.source.as_ref()?.call_position(span).or_else(|| self.query_call_position(span))
    }

    pub(super) fn parenthesized_defaults<'a>(
        &self,
        method: &'a MethodSymbol,
        names: &WrittenArguments<'_>,
        arguments: &[BoundExpr],
        span: Span,
    ) -> Cow<'a, MethodSymbol> {
        if let Some(position) = self.caller_position(method, span) {
            self.caller_written_defaults(method, names, arguments, span, position)
        } else {
            Cow::Borrowed(method)
        }
    }

    pub(in crate::bound) fn caller_fills(
        &self,
        method: &MethodSymbol,
        names: &WrittenArguments<'_>,
        arguments: &[BoundExpr],
        written_call: Option<Span>,
    ) -> Fills {
        // An implicit Deconstruct call shares its operand's span. Even if
        // the operand ends in parentheses, they belong to the operand
        // (ECMA-334 7th ed 12.7, Deconstruction, and 22.5.5.1, General).
        let method = match written_call {
            Some(span) => self.parenthesized_defaults(method, names, arguments, span),
            None => Cow::Borrowed(method),
        };
        let named = if names.iter().any(Option::is_some) {
            named_slots(&method, names)
        } else {
            None
        };
        (method.omitted_defaults(names.len()), named)
    }
}
