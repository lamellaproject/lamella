//! Record an obsolete indexer on each accessor that can select it.

use super::*;
use crate::symbols::ObsoleteSite;

pub(super) fn record(binder: &mut Binder, owner: &DefaultsOwner<'_>, member: &Member) {
    let Member::Indexer {
        ty,
        attributes,
        parameters,
        getter,
        setter,
        explicit_interface: None,
        ..
    } = member
    else {
        return;
    };
    let property = obsolete_attribute(binder, owner, attributes, "property", true);
    for (prefix, accessor) in [("get_", getter), ("set_", setter)] {
        let Some(accessor) = accessor else { continue };
        let method = obsolete_attribute(binder, owner, &accessor.attributes, "method", true);
        let value = if let Some(mut value) = property.clone() {
            value.site = ObsoleteSite::Indexer {
                accessor: method.map(Box::new),
            };
            value
        } else if let Some(value) = method {
            value
        } else {
            continue;
        };

        let outer = binder.replace_current_type(Some(owner.enclosing.clone()));
        let mut signature: Vec<_> = parameters
            .iter()
            .map(|parameter| binder.canonicalize(&parameter_symbol(parameter)))
            .collect();
        if prefix == "set_" {
            signature.push(binder.canonicalize(&bind_type(ty)));
        }
        binder.replace_current_type(outer);
        let name = declared_indexer_accessor_name(prefix, None);
        if let Some(info) = binder.model_mut().get_mut(owner.namespace, owner.type_name)
            && let Some(index) = info.declared_method_index(&name, 0, &signature)
        {
            info.obsolete.push((ObsoleteTarget::Method(index), value));
        }
    }
}
