//! Keep the origin of a type argument until overload resolution has
//! compared the applicable members (C# 10 proposal, Lambda improvements).

use super::{
    Better, Binder, BoundExpr, CallTrials, Conversion, ExprKind, Feature, InferenceArguments,
    Judged, LanguageVersion, MethodSymbol, Trial, TypeSymbol, Vec, WrittenArguments,
    anonymous_function, infer3, inferred_delegate_type, is_inferred_delegate_type, map_arguments,
};

mod tree_overloads;

impl InferenceArguments<'_> {
    /// An ordinary bound can give a lambda its target. Ask for the
    /// function's own delegate only if inference still needs a bound
    /// (C# 10 proposal, Lambda improvements, Fixing).
    pub(in crate::bound) fn infer_function_types(
        &self,
        binder: &Binder,
        method: &MethodSymbol,
        mapping: Option<&[Option<usize>]>,
        normal: bool,
    ) -> Option<Vec<TypeSymbol>> {
        let ordinary = self.inferred_group_arguments(binder, method, mapping, normal);
        if ordinary.is_some()
            || binder.language_version < LanguageVersion::CSharp10
            || self.trials.is_empty()
            || self.types.iter().any(is_inferred_delegate_type)
            || (!normal && !method.is_params)
        {
            return ordinary;
        }
        let filled = map_arguments(method, self.names)?;
        if let Some(trial) = self.trials.tree_trial(binder, method, &filled)
            && let Some(arguments) = infer3::infer_call(binder, &trial, self, mapping, normal)
        {
            return Some(arguments);
        }
        let mapped = Judged::mapped(method, &filled, self.types.len(), normal);
        let mut types = self.types.to_vec();
        let mut found = false;
        for (index, parameter) in mapped.types.iter().enumerate() {
            if let TypeSymbol::Parameter(variable) = parameter
                && method.type_parameters.contains(variable)
                && let Some(delegate) = self.trials.argument_delegate(binder, index, &self.arguments[index])
            {
                types[index] = delegate;
                found = true;
            }
        }
        if !found {
            return None;
        }
        let retry = InferenceArguments { types: &types, ..*self };
        let arguments = infer3::infer_call(binder, method, &retry, mapping, normal)?;
        let closed = method.instantiate(&arguments)?;
        let mut inferred = self.trials.inferred_methods.borrow_mut();
        if !inferred.contains(&closed) {
            inferred.push(closed);
        }
        Some(arguments)
    }
}

impl CallTrials<'_> {
    /// An explicit result can fix an input before the lambda body is
    /// bound. The output trial resolves the type in its original scope
    /// (C# 10 proposal, Lambda improvements, Explicit return type inference).
    pub(in crate::bound) fn written_function_result(&self, index: usize) -> bool {
        self.deferred.iter().any(|&(slot, expr)| {
            slot == index && anonymous_function(expr).is_some_and(|lambda| {
                matches!(&lambda.kind, ExprKind::Lambda { header, .. } if header.result.is_some())
            })
        })
    }

    // Request the signature through the same cache as a conversion trial.
    // Lookup repeats once the binder has answered the pending requests.
    fn argument_delegate(&self, binder: &Binder, index: usize, argument: &BoundExpr) -> Option<TypeSymbol> {
        if self.groups.iter().any(|(i, _)| *i == index) {
            return binder.group_delegate(argument).ok();
        }
        if !self.inputs.iter().any(|(i, _)| *i == index) {
            return None;
        }
        let target = inferred_delegate_type();
        let mut trials = self.trials.borrow_mut();
        if let Some(trial) = trials.iter().find(|t| t.index == index && t.target == target) {
            return match &trial.result {
                Some(Conversion::FunctionType(signature)) => binder.delegate_for_signature(signature.clone()),
                _ => None,
            };
        }
        trials.push(Trial { index, target, result: None });
        None
    }

    fn ordinary_member(&self, candidate: &Judged<'_>) -> bool {
        !self.inferred_methods.borrow().contains(candidate.method)
            && !candidate.types.iter().enumerate().any(|(i, ty)| self.function_conversion(i, ty))
    }

    /// This preference applies within the chosen set. An applicable
    /// member in a derived class still ends the search before a base
    /// member can compete (C# 10 proposal, Lambda improvements, Overload resolution).
    pub(super) fn prefer_ordinary_members(
        &self,
        binder: &mut Binder,
        applicable: &mut Vec<Judged<'_>>,
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
    ) -> Option<()> {
        if binder.language_version < LanguageVersion::CSharp10 || self.is_empty() {
            return Some(());
        }
        if applicable.iter().any(|c| self.ordinary_member(c)) {
            applicable.retain(|c| self.ordinary_member(c));
        } else if let Some(index) = applicable.iter().find_map(|candidate| {
            candidate.types.iter().position(is_inferred_delegate_type)
        }) {
            // A signature that still needs a synthesized delegate can
            // stop the search. Its private marker must never reach emission.
            binder.gate_feature(Feature::InferredDelegateType, names.syntax[index].value.span);
            return None;
        }
        self.check_tree_choice(binder, applicable, arguments, names)
    }

    /// When both members need a function type, compare conversions
    /// argument by argument (C# 10 proposal, Lambda improvements, Overload resolution).
    pub(super) fn function_preference(
        &self,
        version: LanguageVersion,
        index: usize,
        first: &TypeSymbol,
        second: &TypeSymbol,
    ) -> Option<Better> {
        if version < LanguageVersion::CSharp10 {
            return None;
        }
        match (self.function_conversion(index, first), self.function_conversion(index, second)) {
            (false, true) => Some(Better::First),
            (true, false) => Some(Better::Second),
            _ => None,
        }
    }
}
