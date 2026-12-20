//! Match a span of characters by passing both spans to SequenceEqual.

use super::{
    Binder, BoundExpr, BoundExprKind, Box, Diagnostic, DiagnosticKind, Feature, Literal, Span,
    SpecialType, TypeSymbol, error_expr,
};
use crate::bound::{MethodInstantiation, span_element_type};
use crate::symbols::MethodSymbol;
use alloc::vec;

impl Binder {
    /// The names of the two spans are independent of their assembly
    /// (C# 11.0 proposal, Pattern match `Span<char>` on a constant string,
    /// Well-known members).
    pub(in crate::bound) fn is_char_span(&self, input: &TypeSymbol) -> bool {
        span_element_type(input) == Some(TypeSymbol::Special(SpecialType::Char))
    }

    /// Check the members at the constant's source position, before
    /// the comparison loses the separate spans of its operands.
    pub(super) fn check_span_constant(&mut self, input: &TypeSymbol, value: &BoundExpr, at: Span) -> bool {
        self.gate_feature(Feature::SpanStringPattern, at);
        match self.constant_value(value) {
            Some(Literal::String(_)) => {}
            Some(Literal::Null) => {
                self.report(Diagnostic::new(DiagnosticKind::NullStringPattern {
                    ty: self.short_type_display(input),
                }, at));
                return false;
            }
            _ => {
                self.report(Diagnostic::new(self.relation_expected(input), at));
                return false;
            }
        }
        if !self.language_version().supports(Feature::SpanStringPattern) {
            return false;
        }
        let (sequence, as_span) = self.span_pattern_methods(input);
        let found = sequence.is_some();
        if !found {
            self.missing_span_member("System.MemoryExtensions.SequenceEqual", at);
        }
        if !as_span {
            self.missing_span_member("System.MemoryExtensions.AsSpan", at);
        }
        if !self.span_has_length(input) {
            let name = if *input == read_only_span_of(TypeSymbol::Special(SpecialType::Char)) {
                "System.ReadOnlySpan`1.get_Length"
            } else {
                "System.Span`1.get_Length"
            };
            self.missing_span_member(name, at);
            return false;
        }
        found && as_span
    }

    fn missing_span_member(&mut self, name: &str, at: Span) {
        self.report(Diagnostic::new(
            DiagnosticKind::MissingCompilerMember { member: name.into() },
            at,
        ));
    }

    fn span_has_length(&self, input: &TypeSymbol) -> bool {
        self.type_info_of(input).is_some_and(|info| {
            info.find_property("Length").is_some_and(|property| {
                !property.is_static
                    && property.has_getter
                    && property.ty == TypeSymbol::Special(SpecialType::Int32)
                    && self.is_accessible(input, property.getter_accessibility.unwrap_or(property.accessibility))
            })
        })
    }

    /// Compare the open signature. Substituting char first would also
    /// accept a method with a fixed second parameter of ReadOnlySpan<char>
    /// (C# 11.0 proposal, Pattern match `Span<char>` on a constant string,
    /// Well-known members).
    fn span_pattern_methods(&self, input: &TypeSymbol) -> (Option<&MethodSymbol>, bool) {
        let Some(info) = self.model().get("System", "MemoryExtensions") else {
            return (None, false);
        };
        let declaring = TypeSymbol::Named(Box::new(["System".into(), "MemoryExtensions".into()]));
        let callable = |method: &MethodSymbol| {
            method.is_static && !method.is_vararg && self.is_accessible(&declaring, method.accessibility)
        };
        let TypeSymbol::Instantiation { definition, .. } = input else {
            return (None, false);
        };
        let sequence = info.methods_named("SequenceEqual").find(|method| {
            let [parameter] = method.type_parameters.as_slice() else {
                return false;
            };
            callable(method)
                && method.return_type == TypeSymbol::Special(SpecialType::Boolean)
                && method.parameters == [
                    TypeSymbol::Instantiation {
                        definition: definition.clone(),
                        arguments: [parameter.as_type()].into(),
                    },
                    read_only_span_of(parameter.as_type()),
                ]
        });
        let as_span = info.methods_named("AsSpan").any(|method| {
            callable(method)
                && !method.is_generic()
                && method.parameters == [TypeSymbol::Special(SpecialType::String)]
                && method.return_type == read_only_span_of(TypeSymbol::Special(SpecialType::Char))
        });
        (sequence, as_span)
    }

    /// Pass the input unchanged. Only the string goes through AsSpan
    /// (C# 11.0 proposal, Pattern match `Span<char>` on a constant string,
    /// Detailed design).
    pub(in crate::bound) fn bind_span_constant_pattern(&mut self, input: BoundExpr, value: BoundExpr) -> BoundExpr {
        let Some(method) = self.span_pattern_methods(&input.ty).0 else {
            return error_expr();
        };
        let element = TypeSymbol::Special(SpecialType::Char);
        let instantiation = Box::new(MethodInstantiation {
            arguments: vec![element.clone()],
            type_parameters: method.type_parameters.clone(),
            parameters: method.parameters.clone(),
            return_type: method.return_type.clone(),
        });
        let declaring = TypeSymbol::Named(Box::new(["System".into(), "MemoryExtensions".into()]));
        let read_only = read_only_span_of(element);
        let other = self.bcl_call(
            &declaring, "AsSpan", vec![value.ty.clone()], vec![value], &read_only,
        );
        let mut test = self.bcl_call(
            &declaring, "SequenceEqual", vec![input.ty.clone(), read_only], vec![input, other],
            &TypeSymbol::Special(SpecialType::Boolean),
        );
        if let BoundExprKind::Call { method: Some(reference), .. } = &mut test.kind {
            reference.instantiation = Some(instantiation);
        }
        test
    }
}

fn read_only_span_of(element: TypeSymbol) -> TypeSymbol {
    TypeSymbol::Instantiation {
        definition: Box::new(["System".into(), "ReadOnlySpan".into()]),
        arguments: [element].into(),
    }
}
