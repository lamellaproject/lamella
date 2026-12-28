//! Keep an expression tree in the comparison when another overload needs
//! a function type (C# 10 proposal, Lambda improvements, Overload resolution).

use super::super::{
    Binder, BoundExpr, CallTrials, Conversion, Diagnostic, DiagnosticKind, ExprKind,
    Judged, LanguageVersion, MethodSymbol, TypeSymbol, Vec, WrittenArguments,
    anonymous_function, is_delegate_base_class, map_arguments, type_symbol_in,
};

enum Tree<'a> {
    Typed(&'a TypeSymbol),
    Base,
}

fn tree(ty: &TypeSymbol) -> Option<Tree<'_>> {
    let (name, signature) = match ty {
        TypeSymbol::Instantiation { definition, arguments } if arguments.len() == 1 => {
            (definition, arguments.first())
        }
        TypeSymbol::Named(parts) => (parts, None),
        _ => return None,
    };
    let [system, linq, expressions, class] = &**name else { return None };
    if &**system != "System" || &**linq != "Linq" || &**expressions != "Expressions" {
        return None;
    }
    match (&**class, signature) {
        ("Expression", Some(d)) => Some(Tree::Typed(d)),
        ("Expression" | "LambdaExpression", None) => Some(Tree::Base),
        _ => None,
    }
}

impl CallTrials<'_> {
    pub(super) fn function_conversion(&self, index: usize, target: &TypeSymbol) -> bool {
        self.uses_function_type(index, target)
            || (matches!(tree(target), Some(Tree::Base)) && self.pending_function(index))
    }

    /// Test the lambda against the delegate inside Expression<D>. A
    /// conversion to a tree base needs the same natural signature as
    /// a conversion to Delegate (C# 10 proposal, Lambda improvements,
    /// Conversions). Only the trial sees these substitute targets.
    pub(super) fn tree_trial(
        &self,
        binder: &Binder,
        method: &MethodSymbol,
        filled: &[Option<usize>],
    ) -> Option<MethodSymbol> {
        let mut trial = None;
        for (slot, ty) in method.parameters.iter().enumerate() {
            let expanded = method.is_params && slot + 1 == method.parameters.len();
            let (target, slots) = match ty {
                TypeSymbol::Array { element, .. } if expanded => (&**element, &filled[slot..]),
                _ => (ty, &filled[slot..=slot]),
            };
            let Some(kind) = tree(target) else { continue };
            let mut indices = slots.iter().flatten().copied();
            if indices.clone().next().is_none() {
                continue;
            }
            let replacement = match kind {
                Tree::Typed(d) if binder.is_delegate_type(d) && !is_delegate_base_class(d)
                    && indices.all(|index| self.deferred.iter().any(|&(i, value)| {
                        i == index && anonymous_function(value).is_some_and(|expr| {
                            matches!(expr.kind, ExprKind::Lambda { .. })
                        })
                    })) => d.clone(),
                Tree::Base if indices.all(|i| self.pending_function(i)) => type_symbol_in("System", "Delegate"),
                _ => continue,
            };
            let copy = trial.get_or_insert_with(|| method.clone());
            if let TypeSymbol::Array { element, .. } = &mut copy.parameters[slot] {
                **element = replacement;
            } else {
                copy.parameters[slot] = replacement;
            }
        }
        trial
    }

    /// Reuse the call's conversion trials so that every other argument,
    /// including a named argument or another lambda, must also fit.
    pub(in crate::bound::arguments) fn include_tree_overloads<'m>(
        &self,
        binder: &Binder,
        candidates: &'m [MethodSymbol],
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
        inferred: &[usize],
        applicable: &mut Vec<Judged<'m>>,
    ) {
        if binder.language_version < LanguageVersion::CSharp10 || self.is_empty()
            || candidates.len() <= applicable.len() || applicable.is_empty()
            || applicable.iter().all(|c| self.ordinary_member(c))
        {
            return;
        }
        for method in candidates {
            if !applicable.iter().any(|c| core::ptr::eq(c.method, method))
                && let Some(filled) = map_arguments(method, names)
                && let Some(trial) = self.tree_trial(binder, method, &filled)
                && let Some(judged) = binder.judge_call(&trial, arguments, names, inferred, self)
            {
                applicable.push(self.mapped_call(method, &filled, arguments.len(), judged.normal));
            }
        }
    }

    // An unavailable conversion can win. Keep the original trial intact
    // so a successful conversion always reaches the normal binding path.
    pub(super) fn check_tree_choice(
        &self,
        binder: &mut Binder,
        applicable: &[Judged<'_>],
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
    ) -> Option<()> {
        let missing = |candidate: &Judged<'_>| {
            candidate.types.iter().enumerate().position(|(index, target)| {
                tree(target).is_some() && self.pending_function(index)
                    && (self.groups.iter().any(|(i, _)| *i == index)
                        || self.trials.borrow().iter().any(|trial| {
                            trial.index == index && trial.target == *target
                                && matches!(trial.result, Some(Conversion::Invalid(_)))
                        }))
            })
        };
        if applicable.iter().any(|c| missing(c).is_some())
            && let Some(best) = self.best_candidate(binder, applicable, arguments)
            && let Some(index) = missing(&applicable[best])
        {
            let kind = DiagnosticKind::FeatureNotInThisBuild {
                feature: "expression tree".into(),
                permitted_by: binder.language_version,
                instead: None,
            };
            binder.report(Diagnostic::new(kind, names.syntax[index].value.span));
            return None;
        }
        Some(())
    }
}
