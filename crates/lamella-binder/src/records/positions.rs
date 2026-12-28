//! Decide which names are available for positional properties before generating any members.

use super::{RecordGroup, RecordLayout, RecordMemberChoices, RecordRole};
use crate::symbols::{Accessibility, TypeInfo};
use crate::{Binder, Diagnostic, DiagnosticKind, Model};
use lamella_syntax::ast::{CompilationUnit, Member, NamespaceMember, TypeDecl};
use lamella_syntax::span::Span;

pub(super) fn object_method(model: &Model, name: &str) -> bool {
    model.get("System", "Object").is_some_and(|object| {
        object.methods_named(name).any(|method| {
            !method.is_accessor
                && matches!(
                    method.accessibility,
                    Accessibility::Public | Accessibility::Protected | Accessibility::ProtectedInternal
                )
        })
    })
}

// A written property or field can supply the value. A method or an event
// instead conflicts with the new property (C# 9 proposal, Records, Members
// of a record type and Properties, and C# 10 proposal, Record structs,
// Allow user-defined positional members to be fields).
pub(super) fn choose_positions(
    model: &Model,
    info: &TypeInfo,
    group: &RecordGroup<'_>,
    units: &mut [CompilationUnit],
    choices: &mut RecordMemberChoices<'_>,
) {
    let Some(primary) = group.primary else { return };
    let header = &group.parts[primary];
    let record = header.declaration.record.as_ref().unwrap();
    for parameter in record.parameters.as_ref().unwrap() {
        let name = parameter.name.as_ref();
        let written = info.find_property(name).is_some()
            || (info.find_field(name).is_some() && info.find_event(name).is_none());
        if written {
            choices.written_positions.insert(parameter.name.clone());
        } else if object_method(model, name) {
            if name == "Finalize" {
                choices.hides_finalizer = true;
            } else {
                choices.written_positions.insert(parameter.name.clone());
                continue;
            }
        }
        let generated = match name {
            "Deconstruct" => Some(RecordRole::Deconstruct),
            "PrintMembers" => Some(RecordRole::PrintMembers),
            "ToString" => Some(RecordRole::ToString),
            "GetHashCode" => Some(RecordRole::Hash),
            "Equals" => Some(RecordRole::ObjectEquals),
            _ => None,
        };
        let method = generated.is_some_and(|role| !choices.written.contains(&role));
        let mut conflict = |index: usize, span: Span| {
            let part = group.parts[index].in_copy(units);
            let layout = part.record.as_mut().unwrap().layout.as_mut().unwrap();
            layout.position_conflicts.push((parameter.name.clone(), span));
            choices.written_positions.insert(parameter.name.clone());
        };
        if written {
            if !method {
                continue;
            }
            choices.conflicting_methods.insert(parameter.name.clone());
        } else if name == header.declaration.name.as_ref() {
            conflict(primary, parameter.name_span);
            continue;
        } else if method || name == "EqualityContract" {
            conflict(primary, header.declaration.name_span);
        }
        for (index, part) in group.parts.iter().enumerate() {
            for member in &part.declaration.members {
                if let Some(span) = conflicting_member(member, name, written) {
                    if matches!(member, Member::NestedType(_)) {
                        conflict(primary, parameter.name_span);
                    } else {
                        conflict(index, span);
                    }
                }
            }
        }
    }
}

fn conflicting_member(member: &Member, position: &str, written: bool) -> Option<Span> {
    match member {
        Member::Method {
            name,
            name_span,
            explicit_interface: None,
            ..
        }
        | Member::Event {
            name,
            name_span,
            explicit_interface: None,
            ..
        } if !written && name.as_ref() == position => Some(*name_span),
        Member::Property {
            name,
            name_span,
            explicit_interface: None,
            ..
        } if written && name.as_ref() == position => Some(*name_span),
        Member::Field { declarators, .. } if written => declarators
            .iter()
            .find(|field| field.name.as_ref() == position)
            .map(|field| field.name_span),
        Member::EventField { declarators, .. } if !written => declarators
            .iter()
            .find(|event| event.name.as_ref() == position)
            .map(|event| event.name_span),
        Member::NestedType(nested) if !written => {
            let (name, span) = match nested.as_ref() {
                NamespaceMember::Type(ty) => (&ty.name, ty.name_span),
                NamespaceMember::Enum(ty) => (&ty.name, ty.name_span),
                NamespaceMember::Delegate(ty) => (&ty.name, ty.name_span),
                NamespaceMember::Namespace(_) => return None,
            };
            (name.as_ref() == position).then_some(span)
        }
        _ => None,
    }
}

pub(super) fn check_conflicts(binder: &mut Binder, declaration: &TypeDecl, layout: &RecordLayout) {
    for (name, span) in &layout.position_conflicts {
        let type_name = declaration.name.clone();
        let kind = if name == &type_name {
            DiagnosticKind::MemberNamedLikeType { type_name }
        } else {
            DiagnosticKind::DuplicateMember {
                type_name,
                member: name.clone(),
            }
        };
        binder.report(Diagnostic::new(kind, *span));
    }
}
