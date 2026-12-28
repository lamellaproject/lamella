//! An omitted partial method still takes part in overload resolution
//! (C# 3.0 spec 10.2.7, Partial methods).

use super::*;
use crate::program::partial_methods::PartialMethodError;

enum PartialCall {
    NoImplementation,
    ConditionFalse,
    Included,
}

impl Binder {
    pub(super) fn omits_selected_call(&self, method: &MethodReference) -> bool {
        self.partial_call_omitted(method)
            .unwrap_or_else(|| self.conditions_omit_call(&self.introducing_conditional(method)))
    }

    pub(super) fn partial_call_omitted(&self, method: &MethodReference) -> Option<bool> {
        self.partial_call(method)
            .map(|call| !matches!(call, PartialCall::Included))
    }

    pub(super) fn lacks_implementation(&self, mut expression: &BoundExpr) -> bool {
        while let BoundExprKind::Sequence { value, .. } = &expression.kind {
            expression = value;
        }
        matches!(&expression.kind, BoundExprKind::Call { method: Some(method), .. }
            if matches!(self.partial_call(method), Some(PartialCall::NoImplementation)))
    }

    // Keep the names for unused-variable warnings. As in the body of a
    // null test, the operands have no effect on definite assignment
    // when the invocation disappears (C# 3.0 spec 10.2.7, Partial methods).
    pub(super) fn erased_partial(call: BoundExpr) -> BoundExpr {
        BoundExpr {
            kind: BoundExprKind::OmittedCall(OmittedCall::Guarded(Box::new(call))),
            ty: TypeSymbol::Special(SpecialType::Void),
        }
    }

    fn partial_call(&self, method: &MethodReference) -> Option<PartialCall> {
        let table = &self.model.partial_methods;
        if table.is_empty() {
            return None;
        }
        // Find the original overload before substitution. A closed type
        // can give two distinct declarations the same parameter types.
        let (arity, parameters) = method
            .instantiation
            .as_deref()
            .map_or((0, &method.parameters), |open| {
                (open.type_parameters.len(), &open.parameters)
            });
        let selected = |info: &TypeInfo, parameters: &[TypeSymbol]| {
            let index = info.declared_method_index(&method.name, arity, parameters)?;
            if table.omitted(info, index)? {
                return Some(PartialCall::NoImplementation);
            }
            // The pair shares one attribute list. An override inherits the
            // condition of its base method (C# 3.0 spec 10.2.7, Partial
            // methods, and 17.4.2.1, Conditional methods).
            let definition = &info.methods[index];
            if definition.is_override {
                return None;
            }
            Some(if self.conditions_omit_call(&definition.conditional) {
                PartialCall::ConditionFalse
            } else {
                PartialCall::Included
            })
        };
        if let Some(open) = &method.declaring_instantiation
            && let Some((info, _)) = self.model.open_declaration(&method.declaring_type)
        {
            return selected(info, &open.parameters);
        }
        let info = self.type_info_of(&method.declaring_type)?;
        selected(&info, parameters)
    }

    pub(super) fn check_partial_delegate(
        &self,
        declaring: &TypeSymbol,
        definition: &MethodSymbol,
    ) -> Result<(), DiagnosticKind> {
        let table = &self.model.partial_methods;
        if !table.is_empty()
            && let Some(info) = self.type_info_of(declaring)
            && let Some(index) = info.methods.iter().position(|m| m == definition)
            && table.omitted(&info, index) == Some(true)
        {
            return Err(DiagnosticKind::PartialMethod(PartialMethodError::Delegate));
        }
        Ok(())
    }
}
