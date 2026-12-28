//! Interface mapping compares the result of each selected declaration.
//! A writable reference, a read-only reference and a value require distinct
//! implementations (ECMA-334 7th ed 18.6.5, Interface mapping).

use super::{
    Accessibility, Binder, Diagnostic, DiagnosticKind, InterfaceMemberStatus, MethodSymbol,
    PropertySymbol, Span, TypeInfo, TypeRef, TypeSymbol, fold_builtins_deep, hiding,
    indexer_display, property_accessor_signature, type_symbol_in,
};
use alloc::{boxed::Box, format, vec::Vec};
use lamella_syntax::ast::TypeDecl;

pub(super) fn methods_with_reference_contract<'a>(
    info: &TypeInfo,
    methods: impl Iterator<Item = (usize, &'a MethodSymbol)>,
    wanted: impl Fn(bool, bool) -> bool,
) -> Vec<MethodSymbol> {
    methods.filter_map(|(index, method)| {
        if !wanted(method.is_static, method.is_abstract) {
            return None;
        }
        let mut slot = method.clone();
        if matches!(slot.return_type, TypeSymbol::ByRef(_)) {
            if info.is_external && !slot.is_virtual && !slot.is_abstract {
                return None;
            }
            // Carry the source declaration's permission on the copy, where
            // an imported method already has its required return modifier.
            if !info.is_external && info.method_has_readonly_result(index) {
                slot.return_required_modifiers.push(
                    type_symbol_in("System.Runtime.InteropServices", "InAttribute"),
                );
            }
        }
        Some(slot)
    }).collect()
}

fn is_readonly_result(member: &MethodSymbol) -> bool {
    !member.return_required_modifiers.is_empty() && member.return_required_modifiers.contains(
        &type_symbol_in("System.Runtime.InteropServices", "InAttribute"),
    )
}

fn reference_element(ty: &TypeSymbol) -> &TypeSymbol {
    match ty {
        TypeSymbol::ByRef(element) => element,
        ty => ty,
    }
}

pub(super) fn same_method_reference_kind(
    info: &TypeInfo,
    declared: &MethodSymbol,
    member: &MethodSymbol,
) -> bool {
    !matches!(member.return_type, TypeSymbol::ByRef(_))
        || info.readonly_method_result(&declared.return_type) == is_readonly_result(member)
}

pub(super) fn imported_property_status(
    info: &TypeInfo,
    candidate: &PropertySymbol,
    member: &MethodSymbol,
) -> bool {
    !matches!(member.return_type, TypeSymbol::ByRef(_))
        || info.property_has_readonly_result(candidate) == is_readonly_result(member)
}

// Preserve the ordinary return type diagnostic when the element types
// differ. Otherwise save the nearest mismatch while searching the bases.
pub(super) fn reference_method_status(
    owner: &TypeSymbol,
    info: &TypeInfo,
    index: usize,
    actual: &TypeSymbol,
    member: &MethodSymbol,
    required: &TypeSymbol,
) -> Option<InterfaceMemberStatus> {
    let different = match (actual, required) {
        (TypeSymbol::ByRef(_), TypeSymbol::ByRef(_)) => {
            info.method_has_readonly_result(index) != is_readonly_result(member)
        }
        (TypeSymbol::ByRef(_), _) | (_, TypeSymbol::ByRef(_)) => true,
        _ => false,
    };
    if different && info.methods[index].same_signature_type(
        reference_element(actual), member, reference_element(required),
    ) {
        return Some(InterfaceMemberStatus::WrongReferenceKind { owner: owner.clone(), index });
    }
    None
}

impl Binder {
    pub(super) fn same_property_reference_kind(
        &self,
        interface: &TypeSymbol,
        property: &PropertySymbol,
        info: &TypeInfo,
        candidate: &PropertySymbol,
    ) -> bool {
        !matches!(property.ty, TypeSymbol::ByRef(_))
            || self.model.get_by_symbol(interface).is_none_or(|contract| {
                (contract.is_external && !property.is_virtual && !property.is_abstract)
                    || contract.readonly_property(&property.name).getter.result
                        == info.property_has_readonly_result(candidate)
            })
    }

    // Only failed property searches reach here. A wrong explicit declaration
    // has its own error and leaves the interface member unimplemented
    // (ECMA-334 7th ed 18.6.2, Explicit interface member implementations).
    pub(super) fn property_reference_status<'a>(
        &mut self,
        class_ty: &TypeSymbol,
        declaration: &TypeDecl,
        interface: &TypeSymbol,
        property: &'a PropertySymbol,
        reported: &mut Vec<(&'a str, bool, &'a TypeSymbol)>,
    ) -> bool {
        if property.is_static || !property.has_getter {
            return false;
        }
        let required = fold_builtins_deep(property.ty.clone());
        let mut mismatch = None;
        for (owner, info) in self.model.base_class_chain(class_ty).resolved() {
            for candidate in &info.properties {
                if candidate.name != property.name || candidate.is_static || !candidate.has_getter
                    || !(matches!(candidate.ty, TypeSymbol::ByRef(_)) || matches!(required, TypeSymbol::ByRef(_)))
                {
                    continue;
                }
                let actual = fold_builtins_deep(candidate.ty.clone());
                if reference_element(&required) != reference_element(&actual)
                    || (actual == required && self.same_property_reference_kind(interface, property, &info, candidate))
                {
                    continue;
                }
                if let Some(written) = &candidate.explicit_interface {
                    if written == interface {
                        reported.push((&property.name, true, &property.ty));
                    }
                } else if candidate.accessibility == Accessibility::Public {
                    mismatch = Some(owner.clone());
                    break;
                }
            }
            if mismatch.is_some() {
                break;
            }
        }
        let Some(owner) = mismatch else { return false };
        // On an imported interface the getter also appears in the method list.
        reported.push((&property.name, true, &property.ty));
        let span = self.interface_base_span(class_ty, declaration, interface).unwrap_or(declaration.span);
        self.diagnostics.push(Diagnostic::new(DiagnosticKind::InterfaceReferenceMismatch {
            type_name: self.short_type_display(class_ty),
            interface_member: format!("{}.{}", self.short_type_display(interface), property.name).into(),
            member: format!("{}.{}", self.short_type_display(&owner), property.name).into(),
        }, span));
        true
    }

    fn method_contract_name(&self, owner: &TypeSymbol, member: &MethodSymbol) -> Box<str> {
        if let Some((indices, _)) = hiding::indexer_signature(member) {
            format!("{}.{}", self.short_type_display(owner), indexer_display(indices)).into()
        } else if let Some((name, ..)) = property_accessor_signature(member) {
            format!("{}.{name}", self.short_type_display(owner)).into()
        } else {
            self.conditional_method_display(owner, member)
        }
    }

    pub(super) fn interface_reference_error(
        &self,
        class_ty: &TypeSymbol,
        interface: &TypeSymbol,
        member: &MethodSymbol,
        owner: &TypeSymbol,
        index: usize,
    ) -> DiagnosticKind {
        let info = self.model.get_by_symbol(owner).expect("the selected declaring type");
        DiagnosticKind::InterfaceReferenceMismatch {
            type_name: self.short_type_display(class_ty),
            interface_member: self.method_contract_name(interface, member),
            member: self.method_contract_name(owner, &info.methods[index]),
        }
    }

    pub(super) fn explicit_property_reference_error(
        &self,
        info: &TypeInfo,
        interface: &TypeSymbol,
        name: &str,
        ty: &TypeRef,
        required: Option<&TypeSymbol>,
        span: Span,
    ) -> Option<Diagnostic> {
        let element = info.explicit_reference_mismatch(ty, required?)?;
        let style = crate::types::IdentifierStyle::EscapeKeywords;
        let display = |owner: &TypeSymbol| self.short_type_display_with(owner, style);
        let kind = DiagnosticKind::ExplicitMemberType {
            member: format!("{}.{name}", display(&self.current_type_as_value())).into(),
            interface_member: format!("{}.{name}", display(interface)).into(),
            required: display(element),
        };
        Some(Diagnostic::new(kind, span))
    }
}
