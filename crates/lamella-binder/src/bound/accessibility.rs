//! Check access to a member that requires both a family relationship and assembly access
//! (ECMA-334 7th ed 7.5.3, Accessibility domains).

use super::{Accessibility, BaseSlot, Binder, Box, Diagnostic, DiagnosticKind, Span, TypeSymbol, definition_of};
use super::{ArgumentConstant, BoundExpr, MethodSymbol};
use lamella_syntax::ast::Member;

impl Binder {
    // Only a successful lookup can select an obsolete constructor (ECMA-334
    // 2nd ed 14.5.10.1, Object creation expressions, and 24.4.3, The Obsolete
    // attribute). Point lookup failures at the type and keep the entire
    // creation expression for a use of the selected constructor.
    pub(super) fn check_creation_constructor(
        &mut self,
        constructor_span: Span,
        target: &TypeSymbol,
        accessible: &[MethodSymbol],
        all: &[MethodSymbol],
        argument_types: &[TypeSymbol],
        constants: &[ArgumentConstant],
        names: &[Option<(&str, Span)>],
        arguments: &[BoundExpr],
        span: Span,
    ) -> Option<MethodSymbol> {
        let first = self.diagnostics.len();
        let chosen = self.check_constructor(
            target, accessible, all, argument_types, constants, names, arguments, span,
        );
        if chosen.is_none() {
            for diagnostic in &mut self.diagnostics[first..] {
                if diagnostic.span == span && matches!(diagnostic.kind,
                    DiagnosticKind::Inaccessible { .. }
                    | DiagnosticKind::AmbiguousCall { .. }
                    | DiagnosticKind::NoConstructor { .. }
                    | DiagnosticKind::MissingArgumentForParameter { .. }
                    | DiagnosticKind::NoArgumentForArglist { .. }
                ) {
                    diagnostic.span = constructor_span;
                }
            }
        }
        chosen
    }

    /// A friend assembly satisfies the assembly check for a `private protected`
    /// member. The caller still needs protected access (ECMA-334 7th ed
    /// 7.5.3, Accessibility domains). CS0281 mentions a public key mismatch
    /// even when only the protected access check fails.
    pub(super) fn friend_denial(
        &self,
        declaring: &TypeSymbol,
        access: Accessibility,
        member: Option<&str>,
        span: Span,
    ) -> Option<Diagnostic> {
        if access != Accessibility::PrivateProtected {
            return None;
        }
        let info = self.model.get_by_symbol(&definition_of(declaring))?;
        if !info.internals_visible {
            return None;
        }
        let assembly = self.model.friend_display_names.get(info.assembly.as_deref()?)?;
        let site = if matches!(member, Some("get_Item" | "set_Item")) {
            span
        } else {
            // A call can include qualified names in its arguments. Use a
            // terminal name or the only qualified name in the expression.
            let start = self.identifier_spans.partition_point(|s| s.start <= span.start);
            let names = &self.identifier_spans[start..];
            let count = names.partition_point(|s| s.end <= span.end);
            match &names[..count] {
                [name] => *name,
                [.., name] if name.end == span.end => *name,
                _ => span,
            }
        };
        Some(Diagnostic::new(DiagnosticKind::FriendAccessDenied(assembly.clone()), site))
    }

    pub(super) fn assembly_allows_family(&self, declaring: &TypeSymbol) -> bool {
        let definition = definition_of(declaring);
        !self.type_is_external(&definition) || self.internals_are_visible(&definition)
    }

    /// `from` can be a class of a library whose override is matched with its base method. Its own
    /// assembly decides then, and not the one that is compiled.
    pub(super) fn family_and_assembly(&self, from: &TypeSymbol, declaring: &TypeSymbol) -> bool {
        self.reaches_internals(from, declaring)
            && self.accessible_from(from, declaring, Accessibility::Protected)
    }

    /// A derived type can see the property even when it cannot override one of its
    /// accessors (ECMA-334 7th ed 15.7.6, Virtual, sealed, override, and abstract accessors).
    pub(super) fn family_accessor_hidden(
        &self,
        class_ty: &TypeSymbol,
        declaring: &TypeSymbol,
        access: Accessibility,
    ) -> bool {
        access == Accessibility::Private
            || (access == Accessibility::PrivateProtected
                && !self.accessible_from(class_ty, declaring, access))
    }
}

/// The importer recovers the declared access of a property when either
/// accessor is private protected. Compare that access on an override
/// (ECMA-334 7th ed 15.7.6, Virtual, sealed, override, and abstract accessors).
pub(super) fn family_property_slot(
    getter: Option<Accessibility>,
    setter: Option<Accessibility>,
) -> bool {
    [getter, setter].contains(&Some(Accessibility::PrivateProtected))
}

pub(super) fn family_override_site(
    member: &Member,
    slot: Option<&(BaseSlot, Box<str>)>,
    fallback: Span,
) -> Span {
    if let Member::Property { name_span, modifiers, .. } = member
        && (crate::program::is_private_protected(modifiers)
            || slot.is_some_and(|(base, _)| base.accessibility == Accessibility::PrivateProtected))
    {
        return *name_span;
    }
    fallback
}
