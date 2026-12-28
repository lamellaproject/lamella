//! Infer the element type of an implicitly typed array from functions
//! (C# 10 proposal, Lambda improvements, Best common type).

use super::{
    Binder, BoundExpr, BoundExprKind, DiagnosticKind, Expr, ExprKind, Feature, FunctionSignature,
    ImplicitArrayElement, LanguageVersion, ParameterMode, SpecialType, TypeSymbol, Vec,
    anonymous_function, callback_parameter_list, error_expr, infer3, own_type,
};

impl Binder {
    /// Ordinary bounds take precedence over function types (C# 10 proposal,
    /// Lambda improvements, Fixing). Keep each group and the syntax for
    /// each lambda until the common type can supply a delegate target.
    pub(in crate::bound) fn common_function_element(
        &mut self,
        elements: &[ImplicitArrayElement],
        leaves: &[&Expr],
    ) -> Result<Option<TypeSymbol>, ()> {
        use ImplicitArrayElement::{Bound, Callback};
        let types = elements.iter().filter_map(ImplicitArrayElement::bound).map(|v| &v.ty);
        if types.clone().any(|ty| own_type(ty).is_some_and(|ty| !ty.is_error())) {
            return Ok(infer3::common_type(self, types));
        }
        let mut delegates = Vec::new();
        let mut errors = Vec::new();
        for (element, syntax) in elements.iter().zip(leaves) {
            if self.language_version < LanguageVersion::CSharp10 {
                if matches!(element, Callback)
                    && let Some(lambda) = anonymous_function(syntax)
                    && let ExprKind::Lambda { header, .. } = &lambda.kind
                    && let Some(result) = &header.result
                {
                    self.gate_feature(Feature::LambdaReturnType, result.span);
                }
                continue;
            }
            let delegate = match element {
                Bound(value) if matches!(value.kind, BoundExprKind::MethodGroup { .. }) => {
                    self.group_delegate(value).ok()
                }
                Callback => {
                    let Some(lambda) = anonymous_function(syntax) else { continue };
                    let before = self.diagnostic_count();
                    let signature = self.with_call_probe(|b| b.natural_signature(lambda));
                    // Conversion to the chosen delegate checks the body.
                    // Save independent lookup errors in case there is no target.
                    errors.extend(self.take_diagnostics_since(before).into_iter().filter(|d| {
                        matches!(d.kind, DiagnosticKind::NameNotFound { .. }
                            | DiagnosticKind::MemberNotFound { .. }
                            | DiagnosticKind::TypeNotFound { .. })
                    }));
                    signature.and_then(|s| self.delegate_for_signature(s))
                }
                _ => None,
            };
            if let Some(ty) = delegate {
                delegates.push(ty);
            }
        }
        let inferred = infer3::common_type(self, delegates.iter());
        if inferred.is_none() && !errors.is_empty() {
            self.diagnostics.extend(errors);
            return Err(());
        }
        Ok(inferred)
    }

    /// If no element type exists, keep the reads in each function at the
    /// array's position. A method-wide exemption for a captured name would
    /// hide an unused variable of the same name in a sibling block.
    pub(in crate::bound) fn failed_function_array(
        &mut self,
        elements: &[ImplicitArrayElement],
        leaves: &[&Expr],
    ) -> BoundExpr {
        let mut functions = Vec::new();
        for (element, syntax) in elements.iter().zip(leaves) {
            if !matches!(element, ImplicitArrayElement::Callback) {
                continue;
            }
            let Some(lambda) = anonymous_function(syntax) else { continue };
            let before = self.diagnostic_count();
            let mut value = self.with_call_probe(|binder| {
                let parameters = callback_parameter_list(lambda);
                if parameters.as_ref().is_some_and(|ps| ps.iter().all(|p| p.ty.is_some())) {
                    return binder.realize_function(lambda, lambda.span);
                }
                // An untyped parameter needs a temporary type to put its
                // name in scope. No conversion from this trial survives.
                let count = parameters.as_ref().map_or(0, |ps| ps.len());
                let signature = FunctionSignature {
                    parameters: alloc::vec![TypeSymbol::Special(SpecialType::Object); count],
                    modes: alloc::vec![ParameterMode::Value; count],
                    result: TypeSymbol::Special(SpecialType::Object),
                };
                binder.delegate_for_signature(signature)
                    .and_then(|target| binder.bind_target_typed(lambda, &target))
                    .unwrap_or_else(error_expr)
            });
            self.diagnostics.truncate(before);
            if let BoundExprKind::Lambda { captures, .. } = &mut value.kind {
                captures.retain(|c| c.callback_reads.as_ref().is_none_or(|reads| !reads.is_empty()));
                if !captures.is_empty() {
                    functions.push(value);
                }
            }
        }
        if functions.is_empty() {
            return error_expr();
        }
        BoundExpr {
            ty: TypeSymbol::Error,
            kind: BoundExprKind::ArrayCreation { lengths: Vec::new(), elements: functions },
        }
    }
}
