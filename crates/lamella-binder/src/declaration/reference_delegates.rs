//! Invoke has the delegate's declared reference kind
//! (ECMA-334 7th ed 20.3, Delegate members).

use super::{TypeInfo, TypeRef, named_symbol};
use crate::symbols::ReadOnlyMember;
use lamella_syntax::ast::TypeRefKind;

pub(super) fn record_invoke_result(info: &mut TypeInfo, result: &TypeRef) {
    if matches!(result.kind, TypeRefKind::ByRef { is_readonly: true, .. }) {
        // The declaration pass creates just one method for a delegate.
        // Record the permission before a constructed type replaces its type parameters.
        info.methods[0].return_required_modifiers.push(
            named_symbol("System.Runtime.InteropServices", "InAttribute"),
        );
        info.record_readonly_method_at(0, ReadOnlyMember { receiver: false, result: true });
    }
}
