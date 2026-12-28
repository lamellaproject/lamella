//! A type parameter inside a variant interface or delegate can have a
//! reference conversion that depends on the constraints at the point of use
//! (C# 4.0 spec 6.1.10, Implicit conversions involving type parameters).

use super::{
    Binder, LanguageVersion, Model, ReferenceConversions, TypeKind, TypeSymbol, Variance,
    array_interface, is_by_ref_like, nullable_underlying, reference_conversion,
};
use crate::symbols::same_type_definition;
use alloc::vec::Vec;

impl ReferenceConversions<'_> {
    // The delegate rule also applies to the reference conversions between
    // array elements and between nested type arguments (C# 4.0 spec 6.2.4,
    // Explicit reference conversions).
    pub(super) fn explicit_variant_conversion(self, from: &TypeSymbol, to: &TypeSymbol) -> bool {
        self.version >= LanguageVersion::CSharp4
            && (super::explicit_delegate_variance(self, from, to)
                || self.variant_unboxing(from, to))
    }

    // A nullable target uses the conversions of its underlying value type.
    // The interface conversion can run in either direction (C# 4.0 spec
    // 6.2.5, Unboxing conversions).
    fn variant_unboxing(self, from: &TypeSymbol, to: &TypeSymbol) -> bool {
        let value = nullable_underlying(to).unwrap_or(to);
        if self.version < LanguageVersion::CSharp4
            || !matches!(from, TypeSymbol::Instantiation { .. })
            || !super::is_interface(self.model, from)
            || !self
                .model
                .get_by_symbol(value)
                .is_some_and(|info| info.kind == TypeKind::Struct)
            || is_by_ref_like(self.model, value)
        {
            return false;
        }
        has_variant_base(self.model, value, &mut Vec::new(), &|base| {
            super::variant_conversion(self, base, from, &mut Vec::new())
                || self.version < LanguageVersion::CSharp8
                    && super::variant_conversion(self, from, base, &mut Vec::new())
        })
    }
}

// Visit each implemented interface after substituting its type arguments.
// A cycle can reach the same definition with new arguments.
fn has_variant_base(
    model: &Model,
    ty: &TypeSymbol,
    path: &mut Vec<TypeSymbol>,
    accepts: &impl Fn(&TypeSymbol) -> bool,
) -> bool {
    if path.iter().any(|parent| same_type_definition(parent, ty)) {
        return false;
    }
    path.push(ty.clone());
    let found = model
        .listed_bases(ty)
        .iter()
        .any(|base| accepts(base) || has_variant_base(model, base, path, accepts));
    path.pop();
    found
}

fn variant_construction(model: &Model, ty: &TypeSymbol, version: LanguageVersion) -> bool {
    match ty {
        TypeSymbol::Array { element, .. } => variant_construction(model, element, version),
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => {
            let symbol = crate::symbols::definition_symbol(definition, arguments.len());
            model.get_by_symbol(&symbol).is_some_and(|info| {
                matches!(info.kind, TypeKind::Interface | TypeKind::Delegate)
                    && info
                        .type_parameter_variance
                        .iter()
                        .any(|v| *v != Variance::Invariant)
            }) || matches!(&arguments[..], [element]
                if array_interface(model, definition, version)
                    && variant_construction(model, element, version))
        }
        _ => false,
    }
}

impl Binder {
    fn related_variant_types(&self, from: &TypeSymbol, to: &TypeSymbol) -> bool {
        let model = self.model();
        let version = self.language_version();
        match (from, to) {
            (
                TypeSymbol::Array {
                    element: a,
                    rank: r,
                },
                TypeSymbol::Array {
                    element: b,
                    rank: s,
                },
            ) => r == s && self.related_variant_types(a, b),
            (
                TypeSymbol::Array { element, rank: 1 },
                TypeSymbol::Instantiation {
                    definition,
                    arguments,
                },
            )
            | (
                TypeSymbol::Instantiation {
                    definition,
                    arguments,
                },
                TypeSymbol::Array { element, rank: 1 },
            ) => {
                array_interface(model, definition, version)
                    && matches!(&arguments[..], [arg] if self.related_variant_types(element, arg))
            }
            _ => {
                let related = |ty: &TypeSymbol, target: &TypeSymbol| {
                    matches!(target, TypeSymbol::Instantiation { .. })
                        && variant_construction(model, target, version)
                        && (same_type_definition(ty, target)
                            || super::is_interface(model, target)
                                && has_variant_base(
                                    model,
                                    nullable_underlying(ty).unwrap_or(ty),
                                    &mut Vec::new(),
                                    &|base| same_type_definition(base, target),
                                ))
                };
                related(from, to) || related(to, from)
            }
        }
    }

    /// For a cast involving variance, include the constraints on the arguments
    /// in the reference conversion (C# 4.0 spec 6.2.4, Explicit reference
    /// conversions). Leave other conversions to the ordinary diagnostic path.
    pub(crate) fn variant_cast(&self, from: &TypeSymbol, to: &TypeSymbol) -> Option<bool> {
        if !self.related_variant_types(from, to) {
            return None;
        }
        Some(
            super::can_cast(self.model(), from, to)
                || (self.contains_active_parameter(from) || self.contains_active_parameter(to))
                    && {
                        let scope = ReferenceConversions::in_scope(self);
                        scope.explicit(from, to) || scope.variant_unboxing(from, to)
                    },
        )
    }

    fn contains_active_parameter(&self, ty: &TypeSymbol) -> bool {
        match ty {
            TypeSymbol::Parameter(_) => self.constraints_of_type_parameter(ty).is_some(),
            TypeSymbol::Instantiation { arguments, .. } => arguments
                .iter()
                .any(|arg| self.contains_active_parameter(arg)),
            TypeSymbol::Array { element, .. } => self.contains_active_parameter(element),
            _ => false,
        }
    }

    /// Only the value that implements the interface can be boxed. Each
    /// variant argument and array element needs an identity or implicit
    /// reference conversion (C# 4.0 spec 6.1.7, Boxing conversions, 13.1.3.2,
    /// Variance conversion, and 6.1.6, Implicit reference conversions).
    pub(crate) fn scoped_variance_conversion(
        &self,
        from: &TypeSymbol,
        to: &TypeSymbol,
        version: LanguageVersion,
    ) -> bool {
        if version < LanguageVersion::CSharp4
            || !(self.contains_active_parameter(from) || self.contains_active_parameter(to))
            || !variant_construction(self.model(), to, version)
        {
            return false;
        }
        let source = nullable_underlying(from).unwrap_or(from);
        let scope = ReferenceConversions {
            version,
            ..ReferenceConversions::in_scope(self)
        };
        !is_by_ref_like(self.model(), source)
            && reference_conversion(scope, source, to, &mut Vec::new())
    }

    /// Rank two open targets when their constraints establish a conversion
    /// in at least one direction (C# 4.0 spec 7.5.3.5, Better conversion target).
    /// Leave unrelated open types to the caller's other tie breakers.
    pub(crate) fn variant_target_conversion(
        &self,
        from: &TypeSymbol,
        to: &TypeSymbol,
        version: LanguageVersion,
    ) -> Option<bool> {
        if self.scoped_variance_conversion(from, to, version) {
            Some(true)
        } else if self.scoped_variance_conversion(to, from, version)
            && variant_construction(self.model(), to, version)
        {
            Some(false)
        } else {
            None
        }
    }
}
