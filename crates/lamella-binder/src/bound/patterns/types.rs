//! Resolve an ambiguous name before choosing the test for a pattern.

use crate::bound::{
    Binder, BoundExpr, BoundExprKind, Diagnostic, DiagnosticKind, Expr, ExprKind, Feature, Pattern,
    Span, SpecialType, TypeSymbol, TypeTestOperation, dotted_name_parts, error_expr,
    without_parentheses,
};
use crate::conversion::{ReferenceConversions, is_reference_type, nullable_underlying};
use crate::symbols::TypeKind;
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::vec::Vec;
use lamella_syntax::ast::{Identifier, SwitchLabel, SwitchSection, TypeNamePart, TypeRef, TypeRefKind};

/// Rebuild the expression only when a name fails type lookup. Each
/// qualifier keeps its own type arguments, as in `A<int>.B<string>.K`.
fn pattern_name_expression(ty: &TypeRef) -> Option<Expr> {
    let mut value = None;
    let mut append = |name: &str, arguments: &[TypeRef]| {
        let kind = match value.take() {
            None => ExprKind::Name { name: name.into(), verbatim: ty.verbatim_name },
            Some(receiver) => ExprKind::MemberAccess {
                receiver: Box::new(receiver),
                name: Identifier {
                    text: name.into(),
                    span: crate::bound::member_name_span(ty.span, name),
                },
            },
        };
        let name = Expr::new(kind, ty.span);
        value = Some(if arguments.is_empty() {
            name
        } else {
            Expr::new(ExprKind::ConstructedType {
                name: Box::new(name),
                type_arguments: arguments.to_vec(),
            }, ty.span)
        });
    };
    match &ty.kind {
        TypeRefKind::Name(parts) => {
            for name in parts {
                append(name, &[]);
            }
        }
        TypeRefKind::Generic { parts } => {
            for part in parts {
                append(&part.name, &part.arguments);
            }
        }
        _ => return None,
    }
    value
}

fn pattern_name_parts(name: &Expr, parts: &mut Vec<TypeNamePart>) -> Option<()> {
    let text = match &name.kind {
        ExprKind::Name { name, .. } => name,
        ExprKind::MemberAccess { receiver, name } => {
            pattern_name_parts(receiver, parts)?;
            &name.text
        }
        ExprKind::ConstructedType {
            name,
            type_arguments,
        } => {
            pattern_name_parts(name, parts)?;
            parts.last_mut()?.arguments = type_arguments.clone();
            return Some(());
        }
        _ => return None,
    };
    parts.push(TypeNamePart {
        name: text.clone(),
        arguments: Vec::new(),
    });
    Some(())
}

impl Binder {
    /// Try a qualified identifier as a type before looking for a
    /// constant (ECMA-334 7th ed 6.2.5, Grammar ambiguities). Preserve
    /// the type diagnostic if neither lookup succeeds.
    pub(super) fn bind_named_pattern_constant(
        &mut self,
        operand: &Expr,
        ty: &TypeRef,
    ) -> Option<BoundExpr> {
        match &ty.kind {
            TypeRefKind::Name(parts) => {
                if matches!(parts.as_slice(), [name] if &**name == "_") {
                    return self.bind_underscore_test(operand, ty);
                }
            }
            TypeRefKind::Generic { parts }
                if parts.last().is_some_and(|part| part.arguments.is_empty()) => {}
            _ => return None,
        }
        let target = self.quietly(|b| b.resolve_type_ref(ty));
        if self.names_a_known_type(&target) {
            return None;
        }
        let value = pattern_name_expression(ty)?;
        if self.language_version.supports(Feature::ConstantPattern) {
            let bound = self.quietly(|b| b.bind_expression(&value));
            if !bound.ty.is_error() {
                return Some(self.bind_is_constant(operand, &value));
            }
        }
        match &value.kind {
            ExprKind::Name { name, .. } if self.local_is_visible(name) => {
                self.report(Diagnostic::new(DiagnosticKind::VariableUsedLikeType(name.clone()), ty.span));
            }
            ExprKind::MemberAccess { receiver, name } => {
                let prefix = self.quietly(|b| b.bind_expression(receiver));
                let BoundExprKind::TypeReference(container) = prefix.kind else { return None };
                self.report(Diagnostic::new(
                    DiagnosticKind::MissingPatternType {
                        name: name.text.clone(),
                        container: self.short_type_display(&container),
                    },
                    name.span,
                ));
            }
            _ => return None,
        }
        Some(error_expr())
    }

    /// Try the type first, even when a local constant has the same name (ECMA-334 7th
    /// ed 6.2.5, Grammar ambiguities). The span distinguishes a plain underscore from
    /// an escaped name with the same decoded spelling (ECMA-334 7th ed 6.4.3,
    /// Identifiers). A discard cannot stand alone after `is` (C# 8.0 proposal,
    /// Recursive Pattern Matching, Discard Pattern). From C# 8, accept a plain `_`
    /// there only as a type, as .NET's compilers do.
    pub(super) fn bind_underscore_test(&mut self, operand: &Expr, ty: &TypeRef) -> Option<BoundExpr> {
        let TypeRefKind::Name(parts) = &ty.kind else { return None };
        let [name] = parts.as_slice() else { return None };
        if &**name != "_" {
            return None;
        }
        let plain = ty.span.len() == 1;
        let target = self.quietly(|b| b.resolve_type_ref(ty));
        if self.names_a_known_type(&target) {
            if plain && self.language_version >= super::LanguageVersion::CSharp8 {
                let display = if self.visible_alias_target(name).is_some() {
                    name.clone()
                } else {
                    self.short_type_display(&target)
                };
                self.report(Diagnostic::new(DiagnosticKind::UnderscoreType(display), ty.span));
            }
            return None;
        }
        if self.language_version >= super::LanguageVersion::CSharp7
            && (!plain || self.language_version < super::LanguageVersion::CSharp8)
        {
            let value = Expr::new(
                ExprKind::Name { name: name.clone(), verbatim: ty.verbatim_name },
                ty.span,
            );
            let bound = self.quietly(|b| b.bind_expression(&value));
            if self.constant_value(&bound).is_some() {
                return Some(self.bind_is_constant(operand, &value));
            }
            if !plain && !bound.ty.is_error() {
                let input = self.bind_expression(operand);
                self.report(Diagnostic::new(self.relation_expected(&input.ty), ty.span));
                return Some(error_expr());
            }
        }
        if self.local_is_visible(name) {
            self.report(Diagnostic::new(DiagnosticKind::VariableUsedLikeType(name.clone()), ty.span));
            return Some(error_expr());
        }
        None
    }

    /// Preserve the arguments on each qualifier of a nested type.
    /// If the full name has no type, leave the member access intact
    /// so that the constant binder can resolve it.
    pub(super) fn constructed_pattern_type(&mut self, value: &Expr) -> Option<TypeRef> {
        let name = without_parentheses(value);
        let mut head = name;
        while let ExprKind::MemberAccess { receiver, .. } = &head.kind {
            head = receiver;
        }
        if !matches!(head.kind, ExprKind::ConstructedType { .. }) {
            return None;
        }
        let mut parts = Vec::new();
        pattern_name_parts(name, &mut parts)?;
        let ty = TypeRef::new(TypeRefKind::Generic { parts }, value.span);
        let before = self.diagnostics().len();
        let target = self.resolve_type_ref(&ty);
        self.truncate_diagnostics(before);
        if !self.names_a_known_type(&target) {
            return None;
        }
        self.gate_feature(Feature::TypePattern, value.span);
        Some(ty)
    }

    /// In a switch, a name such as `E.B` can denote a constant or a type
    /// (C# 9.0 proposal, Pattern-matching changes for C# 9.0, Type Patterns).
    /// Probe only names. Binding an arbitrary expression twice could
    /// declare its variables twice.
    pub(in crate::bound) fn named_type_pattern(&mut self, value: &Expr) -> Option<Pattern> {
        self.classify_named_pattern(value, false)
    }

    fn classify_named_pattern(&mut self, value: &Expr, case_label: bool) -> Option<Pattern> {
        if let Some(ty) = self.constructed_pattern_type(value) {
            return Some(Pattern::Type(ty));
        }
        let name = without_parentheses(value);
        let parts = dotted_name_parts(name)?;
        let before = self.diagnostics().len();
        let bound = self.bind_expression(name);
        self.truncate_diagnostics(before);
        if !matches!(bound.kind, BoundExprKind::TypeReference(_)) {
            if case_label && self.language_version >= super::LanguageVersion::CSharp8
                && value.span.len() == 1
                && matches!(&value.kind, ExprKind::Name { name, .. } if &**name == "_")
                && self.constant_value(&bound).is_some()
            {
                self.report(Diagnostic::new(DiagnosticKind::UnderscoreConstant, value.span));
            }
            return None;
        }
        self.gate_feature(Feature::TypePattern, value.span);
        let mut ty = TypeRef::new(TypeRefKind::Name(parts), value.span);
        ty.verbatim_name = matches!(name.kind, ExprKind::Name { verbatim: true, .. });
        Some(Pattern::Type(ty))
    }

    /// Keep constant switches on their own lowering path. Copy the
    /// sections only when a name in a label turns out to denote a type.
    pub(crate) fn classify_pattern_switch<'a>(
        &mut self,
        sections: &'a [SwitchSection],
    ) -> Option<Cow<'a, [SwitchSection]>> {
        let mut result = Cow::Borrowed(sections);
        let mut uses_patterns = false;
        for (i, section) in sections.iter().enumerate() {
            for (j, label) in section.labels.iter().enumerate() {
                let (value, guard, span) = match label {
                    SwitchLabel::Default => continue,
                    SwitchLabel::Case(value) => (value, None, value.span),
                    SwitchLabel::Pattern {
                        pattern,
                        guard,
                        span,
                        ..
                    } => {
                        uses_patterns = true;
                        let Pattern::Constant(value) = pattern else {
                            continue;
                        };
                        (value.as_ref(), guard.as_ref(), *span)
                    }
                };
                if let Some(pattern) = self.classify_named_pattern(value, true) {
                    uses_patterns = true;
                    result.to_mut()[i].labels[j] = SwitchLabel::Pattern {
                        pattern,
                        pattern_span: value.span,
                        guard: guard.cloned(),
                        span,
                    };
                }
            }
        }
        uses_patterns.then_some(result)
    }

    pub(in crate::bound) fn bind_type_pattern(
        &mut self,
        subject: &Expr,
        ty: &TypeRef,
    ) -> BoundExpr {
        self.bind_type_pattern_at(subject, ty, ty.span)
    }

    pub(super) fn bind_type_pattern_at(
        &mut self,
        subject: &Expr,
        ty: &TypeRef,
        pattern: Span,
    ) -> BoundExpr {
        let Some(input) = self.bind_pattern_operand(subject, pattern, None) else {
            return error_expr();
        };
        let target = self.resolve_type_ref(ty);
        self.bind_resolved_type_pattern(
            input,
            target,
            matches!(ty.kind, TypeRefKind::Nullable(_)),
            ty.span,
        )
    }

    pub(super) fn bind_resolved_type_pattern(
        &mut self,
        input: BoundExpr,
        target: TypeSymbol,
        annotated: bool,
        at: Span,
    ) -> BoundExpr {
        if target.is_error() || input.ty.is_error() {
            return error_expr();
        }
        let underlying = nullable_underlying(&target);
        let error = if annotated || underlying.is_some() {
            let value = underlying.unwrap_or(&target);
            DiagnosticKind::NullableTypeInPattern {
                nullable: alloc::format!("{value}?").into(),
                underlying: value.to_string().into(),
            }
        } else if self.type_info_of(&target).is_some_and(|info| {
            info.declared_static
                || info.is_external
                    && info.kind == TypeKind::Class
                    && info.is_abstract
                    && info.is_sealed
        }) {
            DiagnosticKind::StaticPatternType(self.short_type_display(&target))
        } else if matches!(input.ty, TypeSymbol::Pointer(_))
            || matches!(target, TypeSymbol::Pointer(_))
        {
            DiagnosticKind::TypeTestOnPointer
        } else if let Some(error) = self.pattern_type_error(&input.ty, &target) {
            error
        } else {
            return BoundExpr {
                kind: BoundExprKind::TypeTest {
                    operation: TypeTestOperation::Is,
                    operand: Box::new(input),
                    target,
                    declares: None,
                },
                ty: TypeSymbol::Special(SpecialType::Boolean),
            };
        };
        self.report(Diagnostic::new(error, at));
        error_expr()
    }

    /// Check the ordinary conversions first. An open type needs the
    /// additional rule only if none of those conversions applies
    /// (ECMA-334 7th ed 11.2.2, Declaration pattern).
    pub(in crate::bound) fn pattern_type_error(
        &self,
        input: &TypeSymbol,
        target: &TypeSymbol,
    ) -> Option<DiagnosticKind> {
        if input.is_error() || target.is_error() || self.pattern_conversion(input, target) {
            return None;
        }
        if self.has_open_type_parameter(input) || self.has_open_type_parameter(target) {
            let enabled = self.language_version.supports(Feature::OpenTypePattern);
            if enabled && self.language_version < super::LanguageVersion::CSharp8 {
                return None;
            }
            // The open type rule allows the pair in principle (C# 8.0 proposal, Recursive
            // Pattern Matching, Declaration Pattern). From C# 8, exclude a value type paired
            // with an unrelated class even for an open type, as .NET's compilers do.
            let class = |ty: &TypeSymbol| {
                !crate::bound::is_reference_base_class(ty)
                    && (matches!(ty, TypeSymbol::Special(SpecialType::String))
                        || matches!(self.declared_kind(ty), Some(TypeKind::Class | TypeKind::Delegate)))
            };
            let value = nullable_underlying(input).unwrap_or(input);
            if !(self.satisfies_value_type_constraint(value) && class(target)
                || self.satisfies_value_type_constraint(target) && class(value))
            {
                if enabled {
                    return None;
                }
                return Some(DiagnosticKind::OpenTypePattern {
                    from: self.short_type_display(input),
                    to: self.short_type_display(target),
                    current: self.language_version,
                });
            }
        }
        Some(DiagnosticKind::PatternTypeUnreachable {
            from: input.to_string().into(),
            to: target.to_string().into(),
        })
    }

    /// Identity, reference, boxing and unboxing conversions preserve
    /// the value a type test sees. A type parameter also permits an
    /// explicit conversion to or from an interface (ECMA-334 7th ed
    /// 10.3.9, Explicit conversions involving type parameters).
    pub(in crate::bound) fn pattern_conversion(&self, input: &TypeSymbol, target: &TypeSymbol) -> bool {
        let value = nullable_underlying(input).unwrap_or(input);
        let interface = |ty: &TypeSymbol| self.declared_kind(ty) == Some(TypeKind::Interface);
        self.satisfies_named_constraint(value, target)
            || self.satisfies_named_constraint(target, value)
            || self.is_bare_type_parameter(input) && interface(target)
            || self.is_bare_type_parameter(target) && interface(input)
            || is_reference_type(self.model(), value)
                && is_reference_type(self.model(), target)
                && ReferenceConversions::in_scope(self).explicit(value, target)
    }
}
