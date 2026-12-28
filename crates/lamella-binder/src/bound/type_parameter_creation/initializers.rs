//! Bind the targets of object initializers.

use super::*;
use alloc::collections::BTreeSet;

impl Binder {
    // An unbraced element must be a non-assignment expression. Braces
    // enclose a list of expressions, which can include assignments
    // (C# 3.0 spec, 7.5.10.3, Collection initializers).
    pub(in crate::bound) fn check_element_assignments(&mut self, elements: &[CollectionElement]) {
        for element in elements {
            if let [expr] = element.arguments.as_slice()
                && expr.span == element.span
                && matches!(
                    expr.kind,
                    ExprKind::Assignment { .. } | ExprKind::Deconstruction { .. }
                )
            {
                self.report(Diagnostic::new(
                    DiagnosticKind::InvalidInitializerDeclarator,
                    element.span,
                ));
            }
        }
    }

    pub(super) fn misplaced_element(
        &mut self,
        member: &MemberInitializer,
    ) -> Option<BoundMemberInitializer> {
        if !member.name.is_empty() {
            return None;
        }
        self.report(Diagnostic::new(
            DiagnosticKind::InvalidInitializerDeclarator,
            member.span,
        ));
        Some(Self::invalid_initializer_target(member))
    }

    // Each list can name a field or property only once (C# 3.0 spec,
    // 7.5.10.2, Object initializers). Check the written names before
    // callback expansion splits a nested initializer into several entries.
    pub(in crate::bound) fn check_initializer_names(&mut self, members: &[MemberInitializer]) {
        if members.len() < 2 {
            return;
        }
        let mut names = BTreeSet::new();
        for member in members {
            if !member.name.is_empty() && !names.insert(&member.name) {
                self.report(Diagnostic::new(
                    DiagnosticKind::DuplicateMemberInitializer(member.name.clone()),
                    member.span,
                ));
            }
        }
    }

    // Only an accessible field or property can be initialized by name
    // (C# 3.0 spec, 7.5.10.2, Object initializers). Distinguish a member
    // of the wrong kind from a name that lookup cannot find.
    pub(in crate::bound) fn special_initializer_member(
        &mut self,
        receiver: &TypeSymbol,
        member: &MemberInitializer,
        resolution: &MemberResolution,
    ) -> Option<BoundMemberInitializer> {
        if member.name.is_empty() {
            return self.misplaced_element(member);
        }
        let name = &member.name;
        let error = match resolution {
            MemberResolution::MethodGroup => self.initializer_method_error(receiver, name),
            MemberResolution::NoSuchMember(_) => {
                let nested = self.nested_type_member(&self.lookup_type_of(receiver), name, &[])?;
                if !self.check_type_is_accessible(&nested, member.span) {
                    return Some(Self::invalid_initializer_target(member));
                }
                self.report(Diagnostic::new(
                    DiagnosticKind::NestedTypeThroughInstance {
                        name: name.clone(),
                        qualified: self.short_type_display(&nested),
                    },
                    member.span,
                ));
                DiagnosticKind::InvalidInitializerMember(name.clone())
            }
            _ => match self.initializer_access_error(receiver, name, resolution) {
                Some(error) => error,
                None => return self.nested_readonly_field(member, resolution),
            },
        };
        self.report(Diagnostic::new(error, member.span));
        Some(Self::invalid_initializer_target(member))
    }

    // A nested initializer changes the existing object or collection.
    // A readonly value field cannot supply writable storage for those
    // changes (C# 3.0 spec, 7.5.10.2, Object initializers).
    fn nested_readonly_field(
        &mut self,
        member: &MemberInitializer,
        resolution: &MemberResolution,
    ) -> Option<BoundMemberInitializer> {
        let (MemberResolution::Field(field), MemberInitializerValue::Nested(nested)) =
            (resolution, &member.value)
        else {
            return None;
        };
        if !field.is_readonly || field.is_static || self.model.fixed_buffer(&field.ty).is_some() {
            return None;
        }
        if self.is_value_type(&field.ty) || self.satisfies_value_type_constraint(&field.ty) {
            self.report(Diagnostic::new(
                DiagnosticKind::ReadonlyFieldInitializer {
                    member: qualified_field(field),
                    type_name: field.ty.to_string().into(),
                },
                member.span,
            ));
        }
        Some(BoundMemberInitializer {
            name: member.name.clone(),
            target: BoundInitializerTarget::Field(field.clone()),
            value: BoundMemberInitializerValue::Nested(self.bind_initializer(
                &field.ty,
                nested,
                member.span,
            )),
        })
    }

    fn invalid_initializer_target(member: &MemberInitializer) -> BoundMemberInitializer {
        BoundMemberInitializer {
            name: member.name.clone(),
            target: BoundInitializerTarget::Unresolved,
            value: BoundMemberInitializerValue::Expression(error_expr()),
        }
    }

    fn initializer_method_error(&self, receiver: &TypeSymbol, name: &str) -> DiagnosticKind {
        let mut inaccessible = None;
        for (owner, info) in self.receiver_member_walk(receiver) {
            for method in info.methods_named(name).filter(|m| !m.is_accessor) {
                if self.is_accessible(&owner, method.accessibility) {
                    return DiagnosticKind::InvalidInitializerMember(name.into());
                }
                inaccessible.get_or_insert_with(|| Self::quote_method_candidate(&owner, method));
            }
        }
        match inaccessible {
            Some(member) => DiagnosticKind::Inaccessible { member },
            None => DiagnosticKind::InvalidInitializerMember(name.into()),
        }
    }

    // The newly created object is the receiver for protected access
    // (C# 3.0 spec, 3.5.3, Protected access for instance members).
    // The caller checks access to an individual getter or setter separately.
    fn initializer_access_error(
        &self,
        receiver: &TypeSymbol,
        name: &str,
        resolution: &MemberResolution,
    ) -> Option<DiagnosticKind> {
        let (owner, access, is_static) = match resolution {
            MemberResolution::Field(field) => {
                (&field.declaring_type, field.accessibility, field.is_static)
            }
            MemberResolution::Property {
                declaring_type,
                accessibility,
                is_static,
                ..
            } => (declaring_type, *accessibility, *is_static),
            _ => return None,
        };
        if !self.is_accessible(owner, access) {
            Some(DiagnosticKind::Inaccessible {
                member: qualified_member(owner, name),
            })
        } else {
            self.protected_qualifier_error(
                owner,
                access,
                is_static,
                Receiver::Instance,
                receiver,
                name,
                None,
            )
        }
    }
}
