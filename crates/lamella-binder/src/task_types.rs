//! A custom task carries the identity of its builder from the declaration to
//! each async function that returns it (ECMA-334 7th ed 15.15.1, General).

use crate::bound::{AttributeValue, BoundAttribute};
use crate::program::named_symbol;
use crate::symbols::{Accessibility, Model, TypeInfo, TypeKind, definition_metadata_name, mangled_arity};
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::string::String;
use lamella_syntax::version::{Feature, LanguageVersion};

pub(crate) const NAMESPACE: &str = "System.Runtime.CompilerServices";
pub(crate) const ATTRIBUTE: &str = "AsyncMethodBuilderAttribute";

pub(crate) fn record_task_builder(info: &mut TypeInfo, attribute: &BoundAttribute) {
    if let Some(ty) = builder_argument(attribute) {
        info.task_builder = Some(Box::new(ty.clone()));
    }
}

pub(crate) fn builder_argument(attribute: &BoundAttribute) -> Option<&TypeSymbol> {
    if attribute.class != named_symbol(NAMESPACE, ATTRIBUTE)
        || attribute.constructor.parameters != [named_symbol("System", "Type")]
    {
        return None;
    }
    // An invalid argument still marks a task. Diagnose the builder when
    // an async function needs it, at the start of that function's body.
    Some(match attribute.fixed.as_slice() {
        [AttributeValue::Type(ty)] => ty,
        _ => &TypeSymbol::Error,
    })
}

pub(crate) struct TaskType<'model, 'ty> {
    pub(crate) builder: &'model TypeSymbol,
    pub(crate) result: Option<&'ty TypeSymbol>,
    pub(crate) accessibility: Accessibility,
}

/// Look up the definition by its existing key. The result argument belongs
/// to the task itself, after any arguments of the enclosing type.
pub(crate) fn classify_task<'model, 'ty>(
    model: &'model Model, version: LanguageVersion, ty: &'ty TypeSymbol,
) -> Option<TaskType<'model, 'ty>> {
    if !version.supports(Feature::CustomTaskType) {
        return None;
    }
    let (parts, arguments): (_, &[TypeSymbol]) = match ty {
        TypeSymbol::Named(parts) => (parts, &[]),
        TypeSymbol::Instantiation { definition, arguments } => (definition, arguments),
        _ => return None,
    };
    let (last, scope) = parts.split_last()?;
    let metadata_name: String;
    let name = if arguments.is_empty() {
        last.as_ref()
    } else {
        metadata_name = definition_metadata_name(parts, arguments.len());
        &metadata_name
    };
    let info = model.get(&scope.join("."), name)?;
    let builder = info.task_builder.as_deref()?;
    if !matches!(info.kind, TypeKind::Class | TypeKind::Struct | TypeKind::Interface) {
        return None;
    }
    // ECMA-334 7th ed 15.15.1, General, disallows nesting a task in a generic type.
    let arity = mangled_arity(name);
    if arity > 1 || (version < LanguageVersion::CSharp8 && arguments.len() != arity) {
        return None;
    }
    let result = if arity == 1 { Some(arguments.last()?) } else { None };
    Some(TaskType { builder, result, accessibility: info.accessibility })
}
