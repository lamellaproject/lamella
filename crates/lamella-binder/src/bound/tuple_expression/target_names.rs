//! Show the names a tuple conversion keeps in the warning about a name it drops.

use super::{Binder, DiagnosticKind, LanguageVersion, TypeSymbol, tuple_elements};
use crate::types::{IdentifierStyle, write_type};
use alloc::boxed::Box;
use core::fmt;

impl Binder {
    pub(super) fn ignored_tuple_name(&self, name: Box<str>, target: &TypeSymbol) -> DiagnosticKind {
        DiagnosticKind::TupleElementNameIgnored {
            name,
            target: self.short_type_display_with(target, IdentifierStyle::TupleTarget),
        }
    }
}

impl IdentifierStyle {
    /// Tuple syntax requires at least two elements (ECMA-334 7th ed
    /// 8.3.11, Tuple types). Use the C# 7 shape here so a one-element
    /// ValueTuple is flattened only when it completes a longer tuple.
    pub(crate) fn write_tuple(
        self,
        f: &mut dyn fmt::Write,
        ty: &TypeSymbol,
        namespace_parts: &dyn Fn(&TypeSymbol) -> usize,
    ) -> Option<fmt::Result> {
        if !matches!(self, Self::TupleTarget) {
            return None;
        }
        tuple_elements(ty, LanguageVersion::CSharp7).map(|elements| {
            let names = ty.tuple_element_names();
            f.write_str("(")?;
            for (index, element) in elements.iter().enumerate() {
                if index > 0 {
                    f.write_str(", ")?;
                }
                write_type(f, element, namespace_parts, self)?;
                if let Some(Some(name)) = names.and_then(|names| names.get(index)) {
                    f.write_str(" ")?;
                    f.write_str(&self.identifier(name))?;
                }
            }
            f.write_str(")")
        })
    }
}
