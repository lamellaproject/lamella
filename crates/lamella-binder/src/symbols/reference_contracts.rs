//! The return permission belongs to a declaration. Two overloads can have
//! identical parameter types after substitution and still return different
//! kinds of references (ECMA-334 7th ed 18.6.5, Interface mapping).

use super::{PropertySymbol, TypeInfo, TypeSymbol};
use lamella_syntax::ast::{TypeRef, TypeRefKind};

impl TypeInfo {
    pub(crate) fn method_has_readonly_result(&self, index: usize) -> bool {
        self.readonly.methods.get(&index).is_some_and(|m| m.result)
    }

    pub(crate) fn property_has_readonly_result(&self, property: &PropertySymbol) -> bool {
        self.readonly_property_result(&property.ty)
    }

    // A reference to the result inside this type identifies the exact
    // declaration even when a signature search would find several.
    fn readonly_property_result(&self, result: &TypeSymbol) -> bool {
        self.readonly.properties.iter().any(|(&i, p)| {
            p.getter.result && core::ptr::eq(&self.properties[i].ty, result)
        })
    }

    pub(crate) fn readonly_method_result(&self, result: &TypeSymbol) -> bool {
        self.readonly.methods.iter().any(|(&i, m)| {
            m.result && core::ptr::eq(&self.methods[i].return_type, result)
        })
    }

    /// The caller supplies the result inside the selected interface member.
    /// An explicit declaration must match its reference kind (ECMA-334 7th ed
    /// 18.6.2, Explicit interface member implementations).
    pub(crate) fn explicit_reference_mismatch<'a>(
        &self,
        written: &TypeRef,
        required: &'a TypeSymbol,
    ) -> Option<&'a TypeSymbol> {
        let TypeSymbol::ByRef(element) = required else { return None };
        let readonly = matches!(written.kind, TypeRefKind::ByRef { is_readonly: true, .. });
        let expected = self.readonly_method_result(required) || self.readonly_property_result(required);
        (!matches!(written.kind, TypeRefKind::ByRef { .. }) || readonly != expected).then_some(element)
    }
}
