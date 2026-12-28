//! A collection initializer must find a method even when a delegate
//! value can be invoked (C# 3.0 spec 7.5.10.3, Collection initializers).

use super::*;

impl Binder {
    // Filter non-invocable members before applying hiding (C# 3.0 spec
    // 7.3, Member lookup). In particular a delegate field can hide a
    // base method, while an integer field cannot.
    fn invoked_add_member(&self, ty: &TypeSymbol) -> Result<MemberResolution, DiagnosticKind> {
        let mut interfaces = Vec::new();
        for (owner, info) in self.receiver_member_walk(ty) {
            let Some((member, true)) = self.member_declared_in(&owner, &info, "Add") else {
                continue;
            };
            if !matches!(member, MemberResolution::MethodGroup)
                && !self.invocation_keeps_value(&member, 0)
            {
                continue;
            }
            if info.kind == TypeKind::Interface {
                interfaces.push((owner, member));
            } else if interfaces.is_empty() {
                return Ok(member);
            } else {
                break;
            }
        }
        self.select_interface_member(interfaces, "Add", Some(0))
    }

    pub(in crate::bound) fn reject_non_method_add(
        &mut self,
        ty: &TypeSymbol,
        elements: &[CollectionElement],
    ) -> Option<BoundInitializer> {
        let (error, static_owner) = match self.invoked_add_member(ty) {
            Ok(member) => {
                let (kind, owner, is_static) = match member {
                    MemberResolution::Field(field) => {
                        ("a field", field.declaring_type, field.is_static)
                    }
                    MemberResolution::Property {
                        declaring_type,
                        is_static,
                        ..
                    } => ("a property", declaring_type, is_static),
                    MemberResolution::Event {
                        declaring_type,
                        event,
                    } => ("an event", declaring_type, event.is_static),
                    _ => return None,
                };
                (
                    DiagnosticKind::CollectionAddNotMethod(kind),
                    is_static.then_some(owner),
                )
            }
            Err(kind) => (kind, None),
        };
        let mut bound = Vec::with_capacity(elements.len());
        for element in elements {
            let mut trials = arguments::CallTrials::default();
            let arguments = element
                .arguments
                .iter()
                .enumerate()
                .map(|(i, expr)| trials.bind_argument(self, i, expr))
                .collect();
            if let Some(owner) = &static_owner {
                self.report(Diagnostic::new(
                    DiagnosticKind::StaticMemberViaInstance {
                        member: qualified_member(owner, "Add"),
                    },
                    element.span,
                ));
            }
            self.report(Diagnostic::new(error.clone(), element.span));
            bound.push(BoundCollectionElement {
                arguments,
                add: None,
            });
        }
        Some(BoundInitializer::Collection(bound))
    }

    // A value discarded by lookup can explain the failure once the
    // search for a method has ended.
    pub(super) fn missing_add_error(&self, ty: &TypeSymbol) -> DiagnosticKind {
        if let Ok(member) = self.parameter_member_lookup(ty, "Add") {
            let owner = match &member {
                MemberResolution::Field(field) => Some(&field.declaring_type),
                MemberResolution::Property { declaring_type, .. } => Some(declaring_type),
                _ => None,
            };
            if let Some(owner) = owner {
                let member_name = qualified_member(owner, "Add");
                if let Err(kind) =
                    self.check_parameter_initializer_access(&self.lookup_type_of(ty), "Add", member)
                {
                    return kind;
                }
                return DiagnosticKind::NonInvocableMember {
                    member: member_name,
                };
            }
        }
        if !self.extension_add_allowed() {
            return DiagnosticKind::CollectionRequiresInstanceAdd(ty.to_string().into());
        }
        DiagnosticKind::MemberNotFoundOnExpression {
            type_name: ty.to_string().into(),
            member: "Add".into(),
        }
    }
}
