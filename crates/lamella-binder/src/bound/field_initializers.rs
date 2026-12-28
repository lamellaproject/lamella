//! Track field initializers for the unused field warnings.

use super::{
    Binder, BoundExpr, Literal, SpecialType, TypeSymbol, fold_primitive_name,
    is_default_literal_marker, look_through_conversions,
};
use alloc::boxed::Box;

impl Binder {
    /// Every valid initializer writes the field (ECMA-334 2nd ed 17.4.5,
    /// Variable initializers). For CS0414, count an initializer that can
    /// have effects as a use as well. Even an unread field can cause a
    /// constructor or conversion operator to run.
    pub(super) fn record_field_initializer(
        &mut self,
        declaring: Box<str>,
        name: &str,
        target: &TypeSymbol,
        value: &BoundExpr,
    ) {
        let key = (declaring, name.into());
        if !self.constant_or_default_initializer(value, target) {
            self.field_reads.insert(key.clone());
        }
        self.field_writes.insert(key);
    }

    fn constant_or_default_initializer(&self, value: &BoundExpr, target: &TypeSymbol) -> bool {
        if is_default_literal_marker(&value.ty) {
            return true;
        }
        // For reference types other than string, keep the warning only
        // for a known null. Even a constant may need to be boxed
        // (ECMA-334 2nd ed 13.1.5, Boxing conversions).
        if crate::conversion::is_reference_type(&self.model, target)
            && fold_primitive_name(target) != TypeSymbol::Special(SpecialType::String)
        {
            return self.constant_value(look_through_conversions(value)) == Some(Literal::Null);
        }
        (self.is_zero_initialization(value) || self.constant_value(value).is_some())
            && (self.builtin_implicit_conversion(&value.ty, target)
                || self.implicit_constant_conversion(value, target)
                || self.enum_from_zero(value, target))
    }
}
