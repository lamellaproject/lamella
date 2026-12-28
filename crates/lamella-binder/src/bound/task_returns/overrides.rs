//! A method attribute takes precedence over the task type's builder
//! (C# 10 proposal, AsyncMethodBuilder override).

use super::{Binder, Feature, Member, NAMESPACE, TypeSymbol, classify_task, named_symbol};
use crate::bind::bind_type;
use crate::bound::{BoundAttribute, is_system_task, is_system_task_of_t};
use crate::task_types::builder_argument;
use lamella_syntax::ast::Modifier;

#[derive(Debug)]
pub(in crate::bound) enum MethodBuilder {
    Implicit,
    Default(TypeSymbol),
    Override,
    Duplicate,
}

impl Binder {
    pub(crate) fn check_method_builder(&mut self, member: &Member, attribute: &BoundAttribute) {
        let Member::Method { modifiers, name_span, return_type, .. } = member else {
            return;
        };
        if !modifiers.contains(&Modifier::Async) || !self.language_version().supports(Feature::AsyncFunction) {
            return;
        }
        let Some(builder) = builder_argument(attribute) else {
            return;
        };
        let ty = self.canonicalize(&bind_type(return_type));
        let choice = if self.uses_default_builder(&ty, builder) {
            MethodBuilder::Default(ty)
        } else {
            MethodBuilder::Override
        };
        self.method_builders.entry(*name_span)
            .and_modify(|prior| *prior = MethodBuilder::Duplicate)
            .or_insert(choice);
    }

    // A nested type can hide a namespace member with the same name
    // (ECMA-334 7th ed 7.8.1, General). Check the return type and the
    // accessibility of the builder while the declaring type is in scope.
    // Keep the choice so the later signature check cannot replace it.
    pub(crate) fn check_scoped_task(&mut self, member: &Member) {
        let Member::Method { modifiers, name_span, return_type, body, .. } = member else {
            return;
        };
        if !modifiers.contains(&Modifier::Async) || !self.language_version().supports(Feature::AsyncFunction)
            || body.as_ref().is_some_and(|body| body.first_yield().is_some())
        {
            return;
        }
        let ty = match self.method_builders.get(name_span) {
            Some(MethodBuilder::Default(ty)) if self.language_version().supports(Feature::AsyncMethodBuilderOverride) => ty.clone(),
            Some(_) => return,
            None => {
                let ty = self.canonicalize(&bind_type(return_type));
                if !self.type_info_of(&ty).is_some_and(|info| info.enclosing.is_some() || info.task_builder.is_some()) {
                    return;
                }
                self.method_builders.insert(*name_span, MethodBuilder::Implicit);
                ty
            }
        };
        if !ty.is_void() && !is_system_task(&ty) && !is_system_task_of_t(&ty) {
            self.check_method_task_type(&ty, *name_span, body.as_ref());
        }
    }

    fn uses_default_builder(&self, ty: &TypeSymbol, builder: &TypeSymbol) -> bool {
        if ty.is_void() {
            return true;
        }
        if is_system_task(ty) {
            return builder == &named_symbol(NAMESPACE, "AsyncTaskMethodBuilder");
        }
        if is_system_task_of_t(ty) {
            return builder == &named_symbol(NAMESPACE, "AsyncTaskMethodBuilder`1");
        }
        !builder.is_error() && classify_task(self.model(), self.language_version(), ty)
            .is_some_and(|task| task.builder == builder)
    }

    // The attribute check reports duplicates. An older language version
    // also needs the version error, once per method.
    pub(super) fn finish_method_builders(&mut self) {
        let feature = Feature::AsyncMethodBuilderOverride;
        for (name, choice) in core::mem::take(&mut self.method_builders) {
            if matches!(choice, MethodBuilder::Implicit) {
                continue;
            }
            if !self.language_version().supports(feature) || matches!(choice, MethodBuilder::Override) {
                self.gate_feature(feature, name);
            }
        }
    }
}
