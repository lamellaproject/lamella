//! Check the type arguments supplied to a builder and to each method
//! the state machine uses (ECMA-334 7th ed 15.15.2, Task-type builder
//! pattern, and 8.4.5, Satisfying constraints).

use super::{
    Binder, Diagnostic, DiagnosticKind, DiagnosticPhase, LanguageVersion, MethodSymbol, NAMESPACE,
    Span, TaskType, TypeSymbol, Vec, builder_signature, named_symbol, unmangled_type_name,
};

impl Binder {
    pub(super) fn check_builder_argument(&self, task: &TaskType<'_, '_>) -> Result<(), DiagnosticKind> {
        if self.language_version() < LanguageVersion::CSharp8
            && let Some(result) = task.result
            && let Some(info) = self.model().get_by_symbol(task.builder)
            && let Some(bounds) = info.constraints_on(0)
            && !bounds.is_empty()
        {
            let bounds = bounds.substituted(&info.type_parameters, core::slice::from_ref(result));
            let name = unmangled_type_name(&info.name);
            let declaration = crate::resolve::quote_candidate(&name, 1, &info.type_parameters);
            let parameter = &info.type_parameters[0].name;
            if let Some(error) = self.type_argument_errors(result, &bounds, parameter, &declaration)
                .into_iter().next()
            {
                return Err(error);
            }
        }
        Ok(())
    }

    // Each await supplies its own awaiter type. An overload trial can
    // bind the same await with a different builder, so keep the errors
    // with the other checks for the selected task.
    pub(in crate::bound) fn check_task_registration(&mut self, awaiter: &TypeSymbol, critical: bool, span: Span) {
        let Some(context) = self.current_method.as_ref().filter(|m| m.is_async) else {
            return;
        };
        let Some(task) = super::classify_task(self.model(), self.language_version(), &context.return_type) else {
            return;
        };
        let Ok(builder) = self.construct_builder(&task) else {
            return;
        };
        let Some(info) = self.model().get_by_symbol(&builder) else {
            return;
        };
        let name = if critical { "AwaitUnsafeOnCompleted" } else { "AwaitOnCompleted" };
        let Some(method) = info.methods.iter().find(|method| {
            &*method.name == name && builder_signature(method, &builder, task.result)
        }) else {
            return;
        };
        let errors = self.builder_call_errors(&builder, method, Some(awaiter));
        self.task_lambdas.builders.extend(errors.into_iter().map(|kind| {
            Diagnostic { kind, span, phase: DiagnosticPhase::Body }
        }));
    }

    pub(super) fn builder_call_errors(
        &self,
        builder: &TypeSymbol,
        method: &MethodSymbol,
        awaiter: Option<&TypeSymbol>,
    ) -> Vec<DiagnosticKind> {
        let mut errors = Vec::new();
        let machine = named_symbol(NAMESPACE, "IAsyncStateMachine");
        let arguments = match awaiter {
            Some(ty) => alloc::vec![ty.clone(), machine],
            None => alloc::vec![machine],
        };
        let declaration = Self::quote_method_candidate(builder, method);
        for (index, (parameter, argument)) in method.type_parameters.iter().zip(&arguments).enumerate() {
            let Some(bounds) = method.constraints_on(index) else {
                continue;
            };
            let mut bounds = bounds.substituted(&method.type_parameters, &arguments);
            let is_machine = index + 1 == arguments.len();
            if is_machine {
                // The generated class has a public parameterless constructor.
                // Its interface describes its conversions to other named types.
                bounds.default_constructor = false;
            }
            let mut failures = self.type_argument_errors(argument, &bounds, &parameter.name, &declaration);
            if is_machine {
                for failure in &mut failures {
                    match failure {
                        DiagnosticKind::TypeArgumentMustBeValueType { argument, .. }
                        | DiagnosticKind::TypeArgumentMustBeUnmanaged { argument, .. }
                        | DiagnosticKind::TypeArgumentNoConversionToConstraint { argument, .. } => {
                            *argument = "async state machine".into();
                        }
                        _ => {}
                    }
                }
            }
            errors.extend(failures);
        }
        errors
    }
}
