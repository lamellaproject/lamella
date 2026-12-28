//! Diagnostics for conversions between constructions of a variant type.

use super::{Binder, Diagnostic, DiagnosticKind, Span, TypeSymbol, can_cast};
use alloc::string::ToString;

impl Binder {
    /// An open type allows a run-time check. Closed delegates need a
    /// conversion even when a failed check would return null (ECMA-334
    /// 4th ed 14.9.11, as operator).
    pub(super) fn invalid_variant_as(
        &mut self,
        from: &TypeSymbol,
        to: &TypeSymbol,
        span: Span,
    ) -> bool {
        if !crate::symbols::same_type_definition(from, to)
            || !self.is_delegate_type(from)
            || self.has_open_type_parameter(from)
            || self.has_open_type_parameter(to)
            || self.variant_cast(from, to) != Some(false)
        {
            return false;
        }
        self.report(Diagnostic::new(
            DiagnosticKind::AsConversionMissing {
                from: from.to_string().into(),
                to: to.to_string().into(),
            },
            span,
        ));
        true
    }

    // An assignment identifies the value being converted. A written cast
    // identifies the entire cast, starting at the opening parenthesis.
    fn variant_operand_span(&self, span: Span) -> Span {
        [self.assignment_value_span, self.delegate_operand_span]
            .into_iter()
            .flatten()
            .find_map(|(context, value)| (context == span).then_some(value))
            .unwrap_or(span)
    }

    pub(super) fn failed_cast_site(
        &self,
        from: &TypeSymbol,
        to: &TypeSymbol,
        span: Span,
    ) -> Option<Span> {
        match self.variant_cast(from, to) {
            Some(true) => None,
            Some(false) => Some(self.variant_operand_span(span)),
            None => (!can_cast(&self.model, from, to)).then_some(span),
        }
    }

    pub(super) fn report_variant_assignment(
        &mut self,
        from: &TypeSymbol,
        to: &TypeSymbol,
        span: Span,
    ) -> bool {
        let Some(explicit) = self.variant_cast(from, to) else {
            return false;
        };
        let mut from = from.to_string().into();
        let mut to = to.to_string().into();
        Self::show_reference(&self.model, &mut from);
        Self::show_reference(&self.model, &mut to);
        let kind = if explicit {
            DiagnosticKind::ExplicitConversionExists { from, to }
        } else {
            DiagnosticKind::NoImplicitConversion { from, to }
        };
        self.report(Diagnostic::new(kind, self.variant_operand_span(span)));
        true
    }
}
