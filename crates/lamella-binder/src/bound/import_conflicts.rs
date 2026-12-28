//! A fully qualified type name must identify a single declaration
//! (ECMA-334 2nd ed 10.8.1, Fully qualified names).

use super::{Binder, Diagnostic, Span, TypeSymbol, definition_of};

impl Binder {
    // An inaccessible name still identifies a type for member lookup.
    // An ambiguous receiver has no such type. Looking up its members
    // would give further errors that depend on reference order.
    pub(super) fn check_receiver_type(&mut self, ty: &TypeSymbol, span: Span) -> bool {
        if self.type_is_accessible_here(ty) {
            return self.check_import_identity(ty, span);
        }
        self.check_type_is_accessible(ty, span);
        true
    }

    pub(super) fn check_import_identity(&mut self, resolved: &TypeSymbol, span: Span) -> bool {
        if self.model.import_conflicts.is_empty() {
            return true;
        }
        let TypeSymbol::Named(parts) = definition_of(resolved) else {
            return true;
        };
        let Some((kind, depth)) = self.model.import_conflict(&parts) else {
            return true;
        };
        // For a nested name, point to the first type after the namespace.
        // Member access checks the receiver separately, before the member.
        let start = self.identifier_spans.partition_point(|s| s.start <= span.start);
        let end = self.identifier_spans.partition_point(|s| s.end <= span.end);
        let Some(index) = end.checked_sub(start + depth) else {
            return true;
        };
        let location = if index == 0 { span } else { self.identifier_spans[start + index - 1] };
        self.report(Diagnostic::new(kind.clone(), location));
        false
    }
}
