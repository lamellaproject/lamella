//! Preserve the reason that a selector failed when no overload wins.

use super::*;

impl CallTrials<'_> {
    pub(super) fn keep_query_trials(
        &self,
        binder: &mut Binder,
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
        conversions: &[Trial],
        outputs: &[Trial<Vec<TypeSymbol>, Option<TypeSymbol>>],
    ) {
        if !binder.query.active() {
            return;
        }
        // An extension lookup can fail on the source before the binder
        // gets an input type for any selector.
        if self.is_extension() && outputs.is_empty() && conversions.is_empty() {
            for argument in names.syntax.iter().skip(1) {
                binder.query.keep_source(&argument.value, &arguments[0].ty);
            }
        }
        for trial in conversions {
            if let Some(Conversion::Invalid(errors)) = &trial.result {
                binder
                    .query
                    .keep_errors(&names.syntax[trial.index].value, errors);
            }
        }
        for trial in outputs {
            let selector = &names.syntax[trial.index].value;
            let source = self.is_extension().then(|| &arguments[0].ty);
            binder.query.keep_output(
                selector,
                source,
                trial.result.as_ref().and_then(Option::as_ref),
            );
        }
    }
}
