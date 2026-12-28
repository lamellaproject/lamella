//! Infer from a written result or from the delegate for a function
//! (C# 10 proposal, Lambda improvements, Type inference).

use super::{
    Binder, BoundKind, Exact, InferenceArguments, InferenceState, LanguageVersion, Lower,
    TypeSymbol, Vec, fix_variable,
};

impl InferenceState<'_> {
    pub(super) fn function_bound(&mut self, call: &InferenceArguments<'_>, index: usize, target: &TypeSymbol) {
        if let TypeSymbol::Parameter(variable) = target {
            let source = &call.types[index];
            if self.binder.language_version >= LanguageVersion::CSharp10
                && self.binder.is_delegate_type(source)
                && let Some(slot) = self.variables.iter().position(|p| p == variable.as_ref())
            {
                self.bounds[slot].push((BoundKind::Function, source.clone()));
            }
        } else if call.trials.written_function_result(index)
            && let Some(invoke) = self.binder.delegate_invoke_signature(target)
            && let Some(Some(result)) = call.trials.output_type(index, invoke.parameters)
        {
            self.relate_bound(&result, &invoke.return_type, Exact);
        }
    }
}

/// A function supplies a candidate only when the variable has no
/// other bounds. The chosen parameter must still accept every argument
/// (C# 10 proposal, Lambda improvements, Fixing).
pub(super) fn fix_function_bounds(
    binder: &Binder,
    bounds: &[(BoundKind, TypeSymbol)],
) -> Option<Option<TypeSymbol>> {
    if !bounds.iter().any(|(kind, _)| *kind == BoundKind::Function) {
        return None;
    }
    let ordinary = bounds.iter().any(|(kind, _)| *kind != BoundKind::Function);
    let candidates: Vec<_> = bounds.iter().filter_map(|(kind, ty)| match kind {
        BoundKind::Function => (!ordinary).then(|| (Lower, ty.clone())),
        _ => Some((*kind, ty.clone())),
    }).collect();
    Some(fix_variable(binder, &candidates))
}
