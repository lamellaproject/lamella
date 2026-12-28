//! Retain the diagnostic for a method group that needs a function
//! conversion before C# 10 (C# 10 proposal, Lambda improvements, Conversions).

use super::{
    Binder, BoundExpr, BoundExprKind, CallSite, CallTrials, LanguageVersion, MethodSymbol,
    TypeSymbol, WrittenArguments, anonymous_function, function_type_target, map_arguments,
};

impl Binder {
    pub(in crate::bound) fn failed_group_argument(&self, argument: &BoundExpr, target: &TypeSymbol) -> bool {
        matches!(self.language_version, LanguageVersion::CSharp8 | LanguageVersion::CSharp9)
            && matches!(argument.kind, BoundExprKind::MethodGroup { .. })
            && function_type_target(target)
    }
}

impl CallTrials<'_> {
    /// A failed conversion of the group can prevent a trial of the
    /// other arguments. Check those lambdas against the first member's
    /// delegates before considering errors from a different overload.
    pub(super) fn first_group_failure(
        &self,
        binder: &Binder,
        candidates: &[MethodSymbol],
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
    ) -> bool {
        if !matches!(binder.language_version, LanguageVersion::CSharp8 | LanguageVersion::CSharp9)
            || !matches!(self.site, CallSite::Ordinary | CallSite::Method { .. })
            || candidates.len() < 2
            || !arguments.iter().any(|a| matches!(a.kind, BoundExprKind::MethodGroup { .. }))
        {
            return false;
        }
        let first = &candidates[0];
        if !first.accepts_argument_count(arguments.len()) {
            return false;
        }
        let Some(filled) = map_arguments(first, names) else { return false };
        let mapped = self.mapped_call(first, &filled, arguments.len(), !first.is_params);
        arguments.iter().zip(&mapped.types).any(|(arg, ty)| binder.failed_group_argument(arg, ty))
            && self.deferred.iter().all(|&(slot, expr)| {
                anonymous_function(expr).is_some()
                    && mapped.types.get(slot).is_some_and(|ty| binder.is_delegate_type(ty))
            })
    }
}
