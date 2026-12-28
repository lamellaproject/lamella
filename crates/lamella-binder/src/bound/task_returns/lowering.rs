//! Bind the calls that the async state machine makes on the selected builder
//! (ECMA-334 7th ed 15.15.2, Task-type builder pattern).

use super::{Binder, Box, TypeSymbol, builder_signature, classify_task};
use crate::bound::{MethodInstantiation, MethodReference, is_system_task, is_system_task_of_t};
use crate::symbols::substitute;

impl Binder {
    /// Return the constructed builder of an already checked custom task.
    pub fn custom_task_builder(&self, ty: &TypeSymbol) -> Option<TypeSymbol> {
        if ty.is_void() || is_system_task(ty) || is_system_task_of_t(ty) {
            return None;
        }
        let task = classify_task(self.model(), self.language_version(), ty)?;
        self.construct_builder(&task).ok()
    }

    /// Use the same signature check as the declaration. For example, when
    /// both SetResult(T) and SetResult(int) take an int, the builder must
    /// still call the first overload.
    pub fn task_builder_member(
        &self, builder: &TypeSymbol, name: &str, arguments: &[TypeSymbol],
    ) -> Option<MethodReference> {
        let info = self.model().get_by_symbol(builder)?;
        let result = match builder {
            TypeSymbol::Instantiation { arguments, .. } => arguments.last(),
            _ => None,
        };
        let method = info.methods.iter().find(|m| {
            &*m.name == name && m.type_parameters.len() == arguments.len()
                && builder_signature(m, builder, result)
        })?;
        let generic_builder = matches!(builder, TypeSymbol::Instantiation { .. });
        // The open signature distinguishes overloads in the token table.
        // Keep it even for a non-generic method of a generic builder.
        let instantiation = (generic_builder || !arguments.is_empty()).then(|| {
            Box::new(MethodInstantiation {
                arguments: arguments.to_vec(),
                type_parameters: method.type_parameters.clone(),
                parameters: method.parameters.clone(),
                return_type: method.return_type.clone(),
            })
        });
        let declaring_instantiation = if !generic_builder {
            None
        } else if arguments.is_empty() {
            Some(self.chosen_declaring_instantiation(builder, method, Some(&method.return_type))?)
        } else {
            Some(self.generic_method_declaring_instantiation(builder, name, instantiation.as_deref()?)?)
        };
        let close = |ty: &TypeSymbol| substitute(ty, &method.type_parameters, arguments);
        Some(MethodReference {
            declaring_type: builder.clone(),
            name: method.name.clone(),
            parameters: method.parameters.iter().map(close).collect(),
            return_type: close(&method.return_type),
            is_static: method.is_static,
            is_vararg: false,
            instantiation,
            declaring_instantiation,
        })
    }
}
