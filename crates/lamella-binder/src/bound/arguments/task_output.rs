//! Infer the result of an async lambda in the context of a delegate
//! (ECMA-334 7th ed 12.6.3.7, Output type inferences).

use super::{Binder, CallTrials, ExprKind, TypeSymbol, anonymous_function, task_result};
use crate::task_types::classify_task;

impl CallTrials<'_> {
    // The cached result depends only on the inputs. Each candidate supplies
    // its own task type (ECMA-334 7th ed 12.6.3.13, Inferred return type).
    pub(in crate::bound) fn inferred_task_output(
        &self,
        binder: &Binder,
        index: usize,
        source: TypeSymbol,
        target: &TypeSymbol,
    ) -> TypeSymbol {
        if let Some(result) = task_result(&source)
            && let Some((_, written)) = self.deferred.iter().find(|(slot, _)| *slot == index)
            && let Some(lambda) = anonymous_function(written)
            && matches!(lambda.kind, ExprKind::Lambda { is_async: true, .. })
            && let TypeSymbol::Instantiation { definition, arguments } = target
            && classify_task(binder.model(), binder.language_version(), target)
                .is_some_and(|task| task.result.is_some())
        {
            let mut arguments = arguments.clone();
            *arguments.last_mut().unwrap() = result.clone();
            return TypeSymbol::Instantiation { definition: definition.clone(), arguments };
        }
        source
    }
}
