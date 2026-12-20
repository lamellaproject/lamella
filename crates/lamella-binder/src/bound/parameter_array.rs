//! Same-type declarations that limit parameter array expansion (ECMA-334 2nd ed
//! 17.5.1.4, Parameter arrays).

use super::*;
use crate::symbols::ParameterArrayExpansion;
use alloc::borrow::Cow;

impl Binder {
    // The receiver restricts a matching method's applicability (ECMA-334 7th ed
    // 12.6.4.2, Applicable function member).
    pub(super) fn parameter_overload_receiver(
        &self,
        target: &Expr,
        callee: &BoundExpr,
    ) -> Option<bool> {
        let BoundExprKind::MethodGroup { receiver, .. } = &callee.kind else {
            return None;
        };
        if let ExprKind::MemberAccess {
            receiver: written, ..
        } = &target.kind
        {
            if self
                .identically_named_type_receiver(written, receiver)
                .is_some()
            {
                return None;
            }
            return Some(matches!(receiver_category(receiver), Receiver::ViaType));
        }
        (self.in_static_method() || self.in_field_initializer).then_some(true)
    }

    pub(super) fn limit_invocation_expansion(
        &self,
        method: &mut MethodSymbol,
        explicit_arguments: &[TypeSymbol],
        inference: &InferenceArguments<'_>,
        required_static: Option<bool>,
        applicable: &impl Fn(&Self, &MethodSymbol) -> bool,
    ) {
        let available = self.expansion_available(method, inference.types.len(), |other| {
            if required_static.is_some_and(|is_static| other.is_static != is_static) {
                return false;
            }
            let mut candidate = Cow::Borrowed(other);
            if other.is_params {
                self.limit_invocation_expansion(
                    candidate.to_mut(),
                    explicit_arguments,
                    inference,
                    required_static,
                    applicable,
                );
            }
            if !other.type_parameters.is_empty() {
                let inferred;
                let arguments = if explicit_arguments.is_empty() {
                    let mapping = map_arguments(other, inference.names);
                    inferred = inference.infer_for(self, other, mapping.as_deref());
                    let Some(arguments) = &inferred else {
                        return false;
                    };
                    arguments
                } else {
                    explicit_arguments
                };
                if self.language_version >= LanguageVersion::CSharp7_3
                    && !self.satisfies_method_constraints(other, arguments)
                {
                    return false;
                }
                let Some(closed) = candidate.instantiate(arguments) else {
                    return false;
                };
                if self.invalid_parameter_type(&closed).is_some() {
                    return false;
                }
                candidate = Cow::Owned(closed);
            }
            applicable(self, &candidate)
        });
        if let Some(last) = method.parameter_info.last_mut() {
            last.expansion = (!available).then(|| Box::new(ParameterArrayExpansion::Unavailable));
        }
    }

    pub(super) fn expansion_available(
        &self,
        method: &MethodSymbol,
        count: usize,
        applicable: impl Fn(&MethodSymbol) -> bool,
    ) -> bool {
        if self.language_version > LanguageVersion::CSharp7_3 {
            return true;
        }
        let owner = match method
            .parameter_info
            .last()
            .and_then(|p| p.expansion.as_deref())
        {
            Some(ParameterArrayExpansion::DeclaredIn(owner)) => owner,
            Some(ParameterArrayExpansion::Unavailable) => return false,
            None => return true,
        };
        let Some(info) = self.type_info_of(owner) else {
            return true;
        };
        let open = method.uninstantiated_parameters.as_ref();
        let (parameters, slots) = open.map_or((&method.parameters, &method.type_parameters), |o| {
            (&o.parameters, &o.type_parameters)
        });
        let Some((TypeSymbol::Array { element, .. }, fixed)) = parameters.split_last() else {
            return false;
        };
        let overloads = if &*method.name == ".ctor" {
            &info.constructors
        } else {
            &info.methods
        };
        let group = crate::symbols::overload_name(&method.name, method.is_accessor);
        !overloads
            .iter()
            .chain(&info.hidden_parameter_overloads)
            .any(|other| {
                if crate::symbols::overload_name(&other.name, other.is_accessor) != group
                    || other.type_parameters.len() != slots.len()
                    || other.is_vararg
                    || other.explicit_interface != method.explicit_interface
                {
                    return false;
                }
                let setter = other.is_accessor && other.name.starts_with("set_");
                let arity = other.parameters.len().saturating_sub(usize::from(setter));
                if arity != count || arity < fixed.len() {
                    return false;
                }
                let types = fixed.iter().chain(core::iter::repeat(&**element));
                let modes = method
                    .signature_parameter_modes()
                    .take(fixed.len())
                    .chain(core::iter::repeat(ParameterMode::Value));
                if !other
                    .parameters
                    .iter()
                    .take(arity)
                    .zip(types)
                    .all(|(b, a)| a.same_signature_type(b, slots, &other.type_parameters))
                    || !other
                        .signature_parameter_modes()
                        .take(arity)
                        .eq(modes.take(arity))
                {
                    return false;
                }
                if self.language_version <= LanguageVersion::CSharp4 {
                    return true;
                }
                // From the fifth edition the matching declaration must itself be applicable
                // (ECMA-334 5th ed 15.6.2.5, Parameter arrays).
                if setter {
                    applicable(&without_trailing_parameter(other))
                } else {
                    applicable(other)
                }
            })
    }
}
