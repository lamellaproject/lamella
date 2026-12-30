//! Read the builder of each imported task type (ECMA-334 7th ed 15.15.1, General).

use super::{PrivateScope, enclosing_full_name, scope_signature_type};
use crate::symbols::Model;
use crate::task_types::{ATTRIBUTE, NAMESPACE};
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use lamella_metadata::{
    Assembly, AttrArg, AttributeConstructors, SigType, TypeName, decode_custom_attribute, signature::element,
};
use lamella_metadata::tables::table;

pub(super) fn import_task_builders(
    model: &mut Model, assembly: &Assembly, private: &BTreeMap<&str, PrivateScope>,
    constructors: &mut AttributeConstructors,
) {
    for (parent, attr) in assembly.all_custom_attributes() {
        if parent.table() != table::TYPE_DEF {
            continue;
        }
        let Some(ctor) = constructors.resolve(attr.constructor) else { continue };
        if ctor.name != Some(".ctor") || !matches!(
            ctor.declaring_type, Some(TypeName { namespace: NAMESPACE, name: ATTRIBUTE })
        ) {
            continue;
        }
        let Some(signature) = &ctor.signature else { continue };
        let parameters = signature.parameters.as_slice();
        if !matches!(parameters, [SigType::Class(token)] if matches!(
            assembly.type_token_name(*token), Some(TypeName { namespace: "System", name: "Type" })
        )) {
            continue;
        }
        let Some(task) = assembly.type_def(parent.row()) else { continue };
        let Some(TypeName { namespace, name }) = task.name() else { continue };
        let outer = enclosing_full_name(&task);
        let namespace = outer.as_deref().unwrap_or(namespace);
        let owner = assembly.assembly_name().unwrap_or_default();
        let scoped = private.get(owner)
            .filter(|scope| scope.includes(|| super::qualified_type_name(namespace, name)))
            .map(|scope| if namespace.is_empty() {
                alloc::string::String::from(&*scope.prefix)
            } else {
                super::qualified_type_name(&scope.prefix, namespace)
            });
        let Some(info) = model.get_mut(scoped.as_deref().unwrap_or(namespace), name) else { continue };
        if info.assembly.as_deref() != assembly.assembly_name() {
            continue;
        }
        let Some(decoded) = decode_custom_attribute(attr.value, parameters, &|_| element::I4) else { continue };
        let builder = match decoded.fixed.as_slice() {
            [AttrArg::Type(name)] => builder_name(name, owner, private),
            _ => TypeSymbol::Error,
        };
        info.task_builder = Some(Box::new(builder));
    }
}

// The attribute encodes a Type as its full name (ECMA-335 1st ed II.22.3,
// Custom Attributes). Preserve the assembly scope just as for a signature.
fn builder_name(name: &str, owner: &str, private: &BTreeMap<&str, PrivateScope>) -> TypeSymbol {
    let (name, assembly) = match name.split_once(',') {
        Some((ty, identity)) => (ty, identity.split(',').next().unwrap_or_default().trim()),
        None => (name, owner),
    };
    let scope = alloc::format!("\0{assembly}").into_boxed_str();
    let parts = core::iter::once(scope).chain(name.split(['.', '+']).map(Box::from));
    let mut builder = TypeSymbol::Named(parts.collect());
    scope_signature_type(&mut builder, private);
    builder.fold_builtin()
}
