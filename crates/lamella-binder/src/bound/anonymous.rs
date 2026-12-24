//! Bind the members of an anonymous object in source order.

use super::{Binder, BoundExpr, BoundExprKind, MemberResolution, error_expr, without_parentheses};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::special::SpecialType;
use crate::symbols::{AnonymousShape, GeneratedDefinition};
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::vec::Vec;
use lamella_syntax::ast::{AnonymousMember, Expr, ExprKind, WithInitializer};
use lamella_syntax::span::Span;
use lamella_syntax::version::{Feature, LanguageVersion};

#[derive(Debug)]
pub(super) struct InferredInitializer {
    name: Box<str>,
    scope_count: usize,
    member_depth: usize,
}

fn anonymous_member_span(member: &AnonymousMember) -> Span {
    let value = member.value.span;
    let start = member.name.as_ref().map_or(value.start, |name| name.span.start);
    Span::new(start, value.end)
}

/// A projection takes its name from the last identifier (C# 3.0 spec,
/// 7.5.10.6, Anonymous object creation expressions). Base access joins the
/// grammar in the C# 4.0 spec, 7.6.10.6, Anonymous object creation expressions.
/// For a conditional access, inspect the access without evaluating the receiver
/// (ECMA-334 6th ed 11.7.7, Null Conditional Member Access).
fn anonymous_projection_name(mut value: &Expr, version: LanguageVersion) -> Option<Box<str>> {
    while let ExprKind::ConditionalAccess { access, .. } = &value.kind {
        value = access;
    }
    match &value.kind {
        ExprKind::Name { name, .. } => Some(name.clone()),
        ExprKind::MemberAccess { receiver, name } => match receiver.kind {
            ExprKind::Base if version < LanguageVersion::CSharp4 => None,
            // The parser expands an arrow into a dereference and a dot.
            ExprKind::Dereference(_) => None,
            _ => Some(name.text.clone()),
        },
        _ => None,
    }
}

impl Binder {
    pub(crate) fn bind_inferred_value(&mut self, name: &str, expr: &Expr) -> BoundExpr {
        // The initializer must supply its own type (C# 3.0 spec, 8.5.1,
        // Local variable declarations). An anonymous method without a
        // parameter list lacks the explicit parameter types needed for
        // inference (C# 10.0 proposal, Lambda improvements, Natural
        // (function) type).
        if let Some(method) = super::anonymous_method(expr) {
            if self.language_version >= LanguageVersion::CSharp10
                && matches!(method.kind, ExprKind::AnonymousMethod { parameters: None, .. })
            {
                self.report(Diagnostic::new(DiagnosticKind::LambdaTypeNotInferred, method.span));
            } else {
                self.gate_feature(Feature::InferredDelegateType, method.span);
            }
            return error_expr();
        }
        self.inferred_initializers.push(InferredInitializer {
            name: name.into(),
            scope_count: self.scopes.len(),
            member_depth: self.anonymous_member_depth,
        });
        let value = self.bind_initializer_expression(expr);
        self.inferred_initializers.pop();
        value
    }

    /// An implicitly typed local cannot occur in its own initializer
    /// (C# 3.0 spec, 8.5.1, Local variable declarations). A declaration in
    /// a nested scope can give the same spelling a different meaning.
    pub(super) fn anonymous_self_reference(&mut self, name: &str, span: Span) -> bool {
        if self.anonymous_member_depth == 0 {
            return false;
        }
        let Some(local) = self.inferred_initializers.iter().rev().find(|v| &*v.name == name) else {
            return false;
        };
        if self.anonymous_member_depth <= local.member_depth
            || self.local_declaration(name).is_some_and(|(depth, _)| depth >= local.scope_count)
            || self.local_function_in_scope(name).is_some_and(|(depth, _)| depth >= local.scope_count)
        {
            return false;
        }
        self.report(Diagnostic::new(DiagnosticKind::LocalBeforeDeclaration(name.into()), span));
        true
    }

    pub(super) fn anonymous_shape(&self, ty: &TypeSymbol) -> Option<&AnonymousShape> {
        let (definition, arity) = match ty {
            TypeSymbol::Named(name) => (name, 0),
            TypeSymbol::Instantiation { definition, arguments } => (definition, arguments.len()),
            _ => return None,
        };
        let [name] = definition.as_ref() else { return None };
        self.model.generated_types().iter().find_map(|definition| match definition {
            GeneratedDefinition::Anonymous(shape)
                if shape.name == *name && shape.properties.len() == arity => Some(shape),
            _ => None,
        })
    }

    pub(super) fn anonymous_conversion(&self, from: &TypeSymbol, to: &TypeSymbol) -> bool {
        self.anonymous_shape(from).is_some() || self.anonymous_shape(to).is_some()
    }

    /// Restrict the search for an earlier error to the current declaration.
    /// Two source files can have an argument at the same offset.
    pub(crate) fn anonymous_constant_context(&mut self, start: Option<usize>) -> Option<usize> {
        core::mem::replace(&mut self.anonymous_constant_start, start)
    }

    pub(crate) fn anonymous_constant_error(&self, argument: Span) -> bool {
        let Some(start) = self.anonymous_constant_start else { return false };
        self.diagnostics.iter().skip(start).any(|diagnostic| {
            matches!(diagnostic.kind, DiagnosticKind::AnonymousInConstant)
                && argument.start <= diagnostic.span.start
                && diagnostic.span.end <= argument.end
        })
    }

    /// Whether an error was reported after the diagnostics list held `before` entries, leaving out
    /// a language version's gate (as [`Binder::errors_since`] does), each anonymous object reported
    /// where a constant is required, and every error inside such an object. An anonymous object
    /// creation expression keeps its anonymous type there, so it does not keep an attribute's
    /// constructor from being chosen, and the arguments beside it are checked against that
    /// constructor.
    pub(crate) fn errors_since_outside_anonymous_constants(&self, before: usize) -> bool {
        let reported = &self.diagnostics[before..];
        let objects: Vec<Span> = reported
            .iter()
            .filter(|diagnostic| matches!(diagnostic.kind, DiagnosticKind::AnonymousInConstant))
            .map(|diagnostic| diagnostic.span)
            .collect();
        reported.iter().any(|diagnostic| {
            diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
                && !matches!(diagnostic.kind, DiagnosticKind::FeatureRequiresLaterVersion { .. })
                && !objects.iter().any(|object| {
                    object.start <= diagnostic.span.start && diagnostic.span.end <= object.end
                })
        })
    }

    /// The type an attribute's constructor is chosen by for the positional argument `value`, bound
    /// as `bound`. An anonymous object creation expression is reported and bound as an error where
    /// a constant is required, but it still has its anonymous type, a class type whose direct base
    /// class is `object` (C# 3.0 spec, 7.5.10.6, Anonymous object creation expressions). A
    /// constructor's parameter takes it exactly where it takes an `object`, so it is chosen as for
    /// an argument of that type.
    pub(crate) fn attribute_argument_type(&self, bound: &BoundExpr, value: &Expr) -> TypeSymbol {
        if bound.ty.is_error()
            && matches!(without_parentheses(value).kind, ExprKind::AnonymousObject(_))
            && self.anonymous_constant_error(value.span)
        {
            return TypeSymbol::Special(SpecialType::Object);
        }
        bound.ty.clone()
    }

    /// Takes back each failed argument conversion (CS1503) reported after the diagnostics list held
    /// `before` entries at an argument that holds an anonymous object reported where a constant is
    /// required. That argument is in error already, so a constructor with no parameter for it draws
    /// nothing more at it.
    pub(crate) fn drop_conversions_at_anonymous_constants(&mut self, before: usize) {
        let reported = self.diagnostics.split_off(before);
        for diagnostic in reported {
            let held = matches!(diagnostic.kind, DiagnosticKind::ArgumentConversion { .. })
                && self.anonymous_constant_error(diagnostic.span);
            if !held {
                self.diagnostics.push(diagnostic);
            }
        }
    }

    pub(super) fn bind_anonymous_object(&mut self, members: &[AnonymousMember], span: Span) -> BoundExpr {
        let mut names = Vec::with_capacity(members.len());
        let mut arguments = Vec::with_capacity(members.len());
        let mut missing_name = false;
        for member in members {
            let name = member.name.as_ref().map(|id| id.text.clone())
                .or_else(|| anonymous_projection_name(&member.value, self.language_version()));
            let Some(name) = name else {
                missing_name = true;
                if let Some(value) = self.anonymous_member_value(member, false) {
                    arguments.push(value);
                }
                self.report(Diagnostic::new(DiagnosticKind::InvalidAnonymousMember, member.value.span));
                continue;
            };
            if names.contains(&name) {
                self.report(Diagnostic::new(
                    DiagnosticKind::DuplicateAnonymousProperty,
                    anonymous_member_span(member),
                ));
            } else {
                names.push(name);
            }
            if let Some(value) = self.anonymous_member_value(member, true) {
                arguments.push(value);
            }
        }
        if self.anonymous_constant_start.is_some() {
            self.report(Diagnostic::new(DiagnosticKind::AnonymousInConstant, span));
            return error_expr();
        }
        if missing_name {
            // Flow analysis still needs assignments in the initializers.
            return Self::spilling(error_expr(), arguments);
        }
        if names.len() != members.len() || arguments.len() != members.len() {
            return error_expr();
        }
        let types = arguments.iter().map(|value| value.ty.clone()).collect();
        let ty = self.model.intern_anonymous_type(names, types);
        self.anonymous_creation(ty, arguments)
    }

    /// The initializer must supply its own type because there is no declared
    /// property type for a target conversion (C# 3.0 spec, 7.5.10.6, Anonymous
    /// object creation expressions).
    fn anonymous_member_value(&mut self, member: &AnonymousMember, has_name: bool) -> Option<BoundExpr> {
        let expr = &member.value;
        let description = match &without_parentheses(expr).kind {
            ExprKind::Lambda { .. } => "lambda expression".into(),
            ExprKind::AnonymousMethod { .. } => "anonymous method".into(),
            _ => {
                self.anonymous_member_depth += 1;
                let value = self.bind_value_operand(expr);
                self.anonymous_member_depth -= 1;
                if !has_name {
                    return Some(value);
                }
                match &value.kind {
                    BoundExprKind::MethodGroup { .. } => "method group".into(),
                    _ if value.ty.is_error() => return None,
                    _ => match &value.ty {
                        TypeSymbol::Special(SpecialType::Null) => "<null>".into(),
                        TypeSymbol::Special(SpecialType::Void) => "void".into(),
                        TypeSymbol::Pointer(_) | TypeSymbol::ByRef(_) => self.short_type_display(&value.ty),
                        ty if self.type_is_by_ref_like(ty) => self.short_type_display(ty),
                        _ => return Some(value),
                    },
                }
            }
        };
        if has_name {
            self.report(Diagnostic::new(
                DiagnosticKind::InvalidAnonymousMemberValue(description),
                anonymous_member_span(member),
            ));
        }
        None
    }

    pub(super) fn bind_anonymous_with(
        &mut self,
        receiver: BoundExpr,
        syntax: &Expr,
        keyword: Span,
        initializers: &[WithInitializer],
    ) -> Option<BoundExpr> {
        if receiver.ty.is_error()
            && matches!(without_parentheses(syntax).kind, ExprKind::AnonymousObject(_))
        {
            return Some(receiver);
        }
        let span = syntax.span;
        let properties = self.anonymous_shape(&receiver.ty)?.properties.clone();
        if !self.language_version().supports(Feature::WithOnAnonymousTypes) {
            self.gate_feature(Feature::WithOnAnonymousTypes, span);
            if !self.language_version().supports(Feature::WithExpression) {
                self.gate_feature(Feature::WithExpression, keyword);
            }
            return Some(receiver);
        }
        let mut spilled = Vec::with_capacity(initializers.len() + 1);
        let saved = Self::spill_named_operand(receiver, &mut spilled);
        self.anonymous_member_depth += 1;
        let arguments = self.anonymous_copy_arguments(
            &saved, span, &properties, initializers, &mut spilled,
        );
        self.anonymous_member_depth -= 1;
        let copy = self.anonymous_creation(saved.ty, arguments);
        Some(Self::spilling(copy, spilled))
    }

    /// Save each converted value in lexical order (C# 9.0 proposal, Records,
    /// `with` expression). The constructor takes the properties in their
    /// original order, so each replacement records its destination slot.
    fn anonymous_copy_arguments(
        &mut self,
        receiver: &BoundExpr,
        span: Span,
        properties: &[Box<str>],
        initializers: &[WithInitializer],
        spilled: &mut Vec<BoundExpr>,
    ) -> Vec<BoundExpr> {
        let types: &[TypeSymbol] = match &receiver.ty {
            TypeSymbol::Instantiation { arguments, .. } => arguments,
            _ => &[],
        };
        let mut replacements = alloc::vec![None; properties.len()];
        for item in initializers {
            let value = &item.value;
            let (name, at) = if let Some(id) = &item.name {
                (&id.text, id.span)
            } else {
                self.report(Diagnostic::new(DiagnosticKind::InvalidInitializerDeclarator, value.span));
                let ExprKind::Name { name, .. } = &value.kind else {
                    self.bind_expression(value);
                    continue;
                };
                (name, value.span)
            };
            let Some(slot) = properties.iter().position(|p| p == name) else {
                let kind = match self.resolve_member(&receiver.ty, name) {
                    MemberResolution::MethodGroup => DiagnosticKind::InvalidInitializerMember(name.clone()),
                    _ => DiagnosticKind::MemberNotFound {
                        type_name: self.short_type_display(&receiver.ty),
                        member: name.clone(),
                    },
                };
                self.report(Diagnostic::new(kind, at));
                if item.name.is_some() && !matches!(
                    without_parentheses(value).kind,
                    ExprKind::Lambda { .. } | ExprKind::AnonymousMethod { .. }
                        | ExprKind::DefaultValue(None) | ExprKind::ObjectCreation { target: None, .. }
                ) {
                    self.bind_expression(value);
                }
                continue;
            };
            if item.name.is_none() {
                continue;
            }
            let before = self.diagnostic_count();
            let target = &types[slot];
            let converted = self.bind_target_typed(value, target).unwrap_or_else(|| {
                let bound = self.bind_expression(value);
                self.check_assignable(&bound, target, value.span);
                self.convert(bound, target)
            });
            if converted.ty.is_error() || self.errors_since(before) {
                continue;
            }
            if replacements[slot].is_some() {
                self.report(Diagnostic::new(DiagnosticKind::DuplicateMemberInitializer(name.clone()), at));
                continue;
            }
            replacements[slot] = Some(Self::spill_named_operand(converted, spilled));
        }
        properties.iter().zip(replacements).map(|(name, replacement)| {
            replacement.unwrap_or_else(|| self.member_access_of(receiver.clone(), name, span))
        }).collect()
    }

    fn anonymous_creation(&self, ty: TypeSymbol, arguments: Vec<BoundExpr>) -> BoundExpr {
        let parameters: Vec<_> = arguments.iter().map(|value| value.ty.clone()).collect();
        let constructor = self.constructor_taking(&ty, &parameters);
        BoundExpr {
            ty,
            kind: BoundExprKind::ObjectCreation { constructor, arguments, initializer: None },
        }
    }
}
