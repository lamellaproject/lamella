//! A method group can supply an output bound only through an applicable
//! method (ECMA-334 7th ed 12.6.3.7, Output type inferences).

use super::super::{InferenceArguments, argument_parameter_types, arguments, infer3};
use super::{Binder, BoundExpr, BoundExprKind, Judged, LanguageVersion, MethodSymbol, TypeSymbol};
use crate::infer::involves;
use crate::symbols::substitute;
use alloc::vec::Vec;

impl InferenceArguments<'_> {
    pub(in super::super) fn inferred_group_arguments(
        &self,
        binder: &Binder,
        method: &MethodSymbol,
        mapping: Option<&[Option<usize>]>,
        normal: bool,
    ) -> Option<Vec<TypeSymbol>> {
        let inferred = infer3::infer_call(binder, method, self, mapping, normal);
        if !self.group_output || binder.language_version < LanguageVersion::CSharp7_3
            || (!normal && !method.is_params)
        {
            return inferred;
        }

        // An input can depend on another argument, as in Map(array, First).
        // Use the inferred inputs to select First before comparing result kinds.
        let count = self.types.len();
        let parameters = match mapping {
            Some(slots) => Judged::mapped(method, slots, count, normal).types,
            None => argument_parameter_types(method, count, normal),
        };
        let mut remaining = None;
        for (index, (argument, parameter)) in self.arguments.iter().zip(&parameters).enumerate() {
            if !matches!(argument.kind, BoundExprKind::MethodGroup { .. })
                || arguments::is_inferred_delegate_type(&self.types[index])
                || !binder.incompatible_group_output(argument, parameter, method, inferred.as_deref())
            {
                continue;
            }
            // With no other argument there is no other source for the bound.
            if count == 1 {
                return None;
            }
            // Keep the argument slots in place for named arguments and lambda trials.
            let arguments = remaining.get_or_insert_with(|| self.arguments.to_vec());
            arguments[index] = BoundExpr { kind: BoundExprKind::Error, ty: TypeSymbol::Error };
        }
        let Some(arguments) = remaining else { return inferred };

        // A different argument can still fix the type. In that case the
        // original group gets a conversion error at the argument.
        let rest = InferenceArguments { arguments: &arguments, ..*self };
        infer3::infer_call(binder, method, &rest, mapping, normal)
    }
}

impl Binder {
    fn incompatible_group_output(
        &self,
        argument: &BoundExpr,
        parameter: &TypeSymbol,
        method: &MethodSymbol,
        inferred: Option<&[TypeSymbol]>,
    ) -> bool {
        let variables = &method.type_parameters;
        let Some(invoke) = self.delegate_invoke_signature(parameter) else { return false };
        if !involves(&invoke.return_type, variables)
            || (inferred.is_none() && invoke.parameters.iter().any(|ty| involves(ty, variables)))
        {
            return false;
        }
        let closed = inferred.map(|types| substitute(parameter, variables, types));
        let delegate = closed.as_ref().unwrap_or(parameter);
        let Ok((owner, target, origin)) = self.select_delegate_target(argument, delegate, false) else {
            return false;
        };
        // From C# 7.3 the return participates in applicability. A different
        // overload may still satisfy the delegate (ECMA-334 7th ed 12.6.4.2,
        // Applicable function member, and 20.4, Delegate compatibility).
        !self.group_result_matches(&owner, &target, origin.as_deref(), &invoke)
            && self.select_delegate_target(argument, delegate, true).is_err()
    }
}
