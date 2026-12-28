//! Find a method group's signature before the delegate supplies any arguments
//! (C# 10 proposal, Lambda improvements).

use super::{
    Binder, BoundExpr, BoundExprKind, Diagnostic, DiagnosticKind, Expr, ExprKind, Feature,
    FunctionSignature, LanguageVersion, MethodSymbol, SpecialType, TypeSymbol, Vec, error_expr,
    explicit_group_arguments, infer3, inferred_delegate_type,
};
use crate::infer::involves;
use crate::symbols::ParameterInfo;
use core::slice;

pub(super) enum GroupFailure {
    MissingMember,
    NoSignature,
    NeedsDelegate,
}

struct GroupMethod {
    method: MethodSymbol,
    first: usize,
}

impl GroupMethod {
    /// Compare the open signatures before substituting written arguments.
    /// Substitution can make two different overloads look identical
    /// (C# 10 proposal, Lambda improvements, Natural (function) type).
    fn agrees(&self, other: &Self) -> bool {
        let left = &self.method;
        let right = &other.method;
        left.type_parameters.len() == right.type_parameters.len()
            && left.same_signature_type(&left.return_type, right, &right.return_type)
            && left.signature_parameter_modes().skip(self.first)
                .eq(right.signature_parameter_modes().skip(other.first))
            && left.parameters[self.first..].iter().zip(&right.parameters[other.first..])
                .all(|(a, b)| left.same_signature_type(a, right, b))
    }

    fn add_to(self, common: &mut Option<Self>) -> Result<(), GroupFailure> {
        if let Some(previous) = common {
            if !previous.agrees(&self) {
                return Err(GroupFailure::NoSignature);
            }
        } else {
            *common = Some(self);
        }
        Ok(())
    }

    fn into_parts(self) -> (FunctionSignature, Vec<ParameterInfo>) {
        let signature = FunctionSignature {
            modes: self.method.signature_parameter_modes().skip(self.first).collect(),
            parameters: self.method.parameters.into_iter().skip(self.first).collect(),
            result: self.method.return_type,
        };
        (signature, self.method.parameter_info)
    }

    fn delegate(self, binder: &Binder) -> Option<TypeSymbol> {
        let first = self.first;
        let is_params = self.method.is_params;
        let (signature, parameters) = self.into_parts();
        let inputs = parameters.get(first..).unwrap_or_default();
        let options = (is_params || inputs.iter().any(|p| p.default.is_some()))
            .then_some((inputs, is_params));
        binder.delegate_with_options(signature, options)
    }
}

impl Binder {
    /// Only the type arguments supplied by the receiver participate in
    /// reduction. An argument written on the group is checked when the
    /// delegate selects a method (C# 13 proposal, Method group natural
    /// type improvements, Context on method group natural type).
    fn reduces_for_group(&self, receiver: &BoundExpr, method: &MethodSymbol) -> bool {
        let Some(parameter) = infer3::inferred_receiver_parameter(self, method, &receiver.ty) else {
            return false;
        };
        if self.extension_receiver_conversion(receiver, &parameter).is_none() {
            return false;
        }
        if method.type_parameters.is_empty() {
            return true;
        }
        let input = &method.parameters[0];
        let (fixed, pending): (Vec<_>, Vec<_>) = method.type_parameters.iter().cloned()
            .partition(|p| involves(input, slice::from_ref(p)));
        if fixed.is_empty() {
            return true;
        }
        let mut reduced = method.clone();
        reduced.type_parameters = fixed;
        reduced.type_parameter_constraints = method.type_parameters.iter().enumerate()
            .filter(|(_, p)| involves(input, slice::from_ref(*p)))
            .map(|(index, _)| {
                let mut bounds = method.constraints_on(index).cloned().unwrap_or_default();
                bounds.types.retain(|ty| !involves(ty, &pending));
                bounds
            })
            .collect();
        infer3::infer_delegate_inputs(self, &reduced, slice::from_ref(&parameter))
            .is_some_and(|arguments| self.satisfies_method_constraints(&reduced, &arguments))
    }

    /// Ordinary and reduced methods in every visible scope must agree.
    /// Only the conversion to the resulting delegate chooses an overload
    /// (C# 10 proposal, Lambda improvements, Natural (function) type).
    fn common_group_method(&self, group: &BoundExpr) -> Result<GroupMethod, GroupFailure> {
        let BoundExprKind::MethodGroup { receiver, name, receiver_is_explicit } = &group.kind else {
            return Err(GroupFailure::NoSignature);
        };
        let written = explicit_group_arguments(&group.ty);
        let arity_matches = |m: &MethodSymbol| written.is_none_or(|args| args.len() == m.type_parameters.len());
        let via_type = matches!(receiver.kind, BoundExprKind::TypeReference(_));
        let imported = self.is_imported_group(group);
        let walk = self.receiver_member_walk(&receiver.ty);
        let mut common = None;
        let mut ordinary = false;
        for (owner, methods) in self.group_declarations(group, &receiver.ty, name, walk) {
            for method in methods {
                ordinary = true;
                if !arity_matches(&method)
                    || (imported && Self::is_extension_method(&method))
                    || (*receiver_is_explicit && via_type != method.is_static)
                    || !self.ordinary_method_accessible(receiver, &owner, &method)
                {
                    continue;
                }
                GroupMethod { method, first: 0 }.add_to(&mut common)?;
            }
        }
        if self.extension_group_receiver(receiver, *receiver_is_explicit) {
            for (_, methods) in self.extension_scopes(name).into_iter().flatten() {
                for method in methods {
                    if arity_matches(&method) && self.reduces_for_group(receiver, &method) {
                        GroupMethod { method, first: 1 }.add_to(&mut common)?;
                    }
                }
            }
            if common.is_none() && !ordinary && written.is_none() {
                return Err(GroupFailure::MissingMember);
            }
        }
        let mut common = common.ok_or(GroupFailure::NoSignature)?;
        if let Some(arguments) = written {
            common.method = common.method.instantiate(arguments).ok_or(GroupFailure::NoSignature)?;
        } else if !common.method.type_parameters.is_empty() {
            return Err(GroupFailure::NoSignature);
        }
        Ok(common)
    }

    pub(super) fn natural_group_signature(&self, group: &BoundExpr) -> Option<FunctionSignature> {
        self.common_group_method(group).ok().map(|candidate| candidate.into_parts().0)
    }

    pub(super) fn group_delegate(&self, group: &BoundExpr) -> Result<TypeSymbol, GroupFailure> {
        self.common_group_method(group)?.delegate(self).ok_or(GroupFailure::NeedsDelegate)
    }

    pub(super) fn realize_group(&mut self, syntax: &Expr, value: BoundExpr) -> BoundExpr {
        let BoundExprKind::MethodGroup { receiver, name, .. } = &value.kind else {
            return value;
        };
        let delegate = self.group_delegate(&value);
        if matches!(delegate, Err(GroupFailure::MissingMember))
            && let ExprKind::MemberAccess { name: member, .. } = &syntax.kind
        {
            self.report(Diagnostic::new(DiagnosticKind::MemberNotFoundOnExpression {
                type_name: self.short_type_display(&receiver.ty),
                member: name.clone(),
            }, member.span));
            return error_expr();
        }
        if self.language_version < LanguageVersion::CSharp10 || matches!(delegate, Err(GroupFailure::NeedsDelegate)) {
            self.gate_feature(Feature::InferredDelegateType, syntax.span);
            return error_expr();
        }
        let Ok(delegate) = delegate else {
            self.report(Diagnostic::new(DiagnosticKind::LambdaTypeNotInferred, syntax.span));
            return error_expr();
        };
        let before = self.diagnostic_count();
        self.with_delegate_conversion_span(syntax.span, Some(syntax), |binder| {
            binder.check_assignable(&value, &delegate, syntax.span)
        });
        if self.errors_since(before) {
            return error_expr();
        }
        self.bind_delegate_creation(&delegate, &[value], syntax.span)
    }

    pub(super) fn returned_group_type(&self, group: &BoundExpr) -> Option<TypeSymbol> {
        let candidate = self.common_group_method(group).ok()?;
        if self.language_version < LanguageVersion::CSharp10 {
            return Some(inferred_delegate_type());
        }
        candidate.delegate(self)
    }

    pub(super) fn common_group_result(&self, values: &[&BoundExpr]) -> Option<TypeSymbol> {
        let groups = values.iter().copied()
            .filter(|v| !matches!(v.ty, TypeSymbol::Special(SpecialType::Null)));
        if self.language_version < LanguageVersion::CSharp10 {
            let signatures = groups.map(|v| self.group_signature(v)).collect::<Option<Vec<_>>>()?;
            return signatures.iter().any(|target| signatures.iter().all(|f| f.fits(target, self)))
                .then(inferred_delegate_type);
        }
        // Find the best common type of the inferred delegates (C# 10
        // proposal, Lambda improvements, Best common type). A method's
        // defaults and parameter array affect which delegate it supplies.
        let delegates = groups.map(|v| self.group_delegate(v).ok()).collect::<Option<Vec<_>>>()?;
        infer3::common_type(self, delegates.iter())
    }
}
