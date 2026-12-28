//! Keep the enclosing iterator active after inferring a lambda's result.

use super::*;

impl Binder {
    pub(super) fn probe_output_signature(
        &mut self,
        value: &Expr,
        inputs: &[TypeSymbol],
    ) -> Option<FunctionSignature> {
        // The trial enters a nested function but can return before it has
        // a signature. Keep the outer iterator and its handlers out of the
        // trial so that every exit restores them without copying the locals.
        let iterator = self.iterator.take();
        let depth = core::mem::take(&mut self.try_with_catch_depth);
        let signature = self.with_call_probe(|b| b.lambda_signature_with_inputs(value, Some(inputs)));
        self.iterator = iterator;
        self.try_with_catch_depth = depth;
        signature
    }
}
