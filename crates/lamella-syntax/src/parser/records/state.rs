//! Separate the fields a record stores from the members it prints.

use super::{BTreeSet, Box, Member, Modifier, Parameter, RecordMemberChoices, TypeRef, TypeRefKind, Vec};
use crate::ast::auto_property_backing_field_name;

pub(in crate::parser) struct RecordState<'a> {
    pub(in crate::parser) fields: Vec<(Box<str>, TypeRef)>,
    pub(in crate::parser) printed: Vec<&'a str>,
    pub(super) pointer_properties: BTreeSet<&'a str>,
    pub(super) mutable_print_fields: &'a BTreeSet<Box<str>>,
}

// The copy and the comparers access fields directly. Printing uses public
// names and reads each property through its getter (C# 9 proposal, Records,
// Equality members, Copy and Clone members and Printing members).
pub(in crate::parser) fn record_state_members<'a>(
    choices: &'a RecordMemberChoices<'_>,
    parameters: &'a [Parameter],
) -> RecordState<'a> {
    let (earlier, remaining) = choices.fields.split_at(choices.fields_before_positions);
    let mut fields = earlier.to_vec();
    let mut printed = Vec::new();
    let mut pointer_properties = BTreeSet::new();
    for parameter in choices.generated_positions(parameters) {
        let name = auto_property_backing_field_name(None, &parameter.name);
        fields.push((name.into(), parameter.ty.clone()));
    }
    fields.extend_from_slice(remaining);
    // The base printer reads an override through the virtual getter. The
    // override can still add storage for copying and comparing values
    // (C# 9 proposal, Records, Properties and Printing members).
    let mut positions = choices
        .generated_positions(parameters)
        .filter(|p| !choices.position_overrides.contains_key(&p.name))
        .map(|p| p.name.as_ref());
    for part in &choices.parts {
        if part.record.as_ref().is_some_and(|r| r.parameters.is_some()) {
            printed.extend(positions.by_ref());
        }
        collect_printed_part(part, &mut printed, &mut pointer_properties);
    }
    RecordState {
        fields,
        printed,
        pointer_properties,
        mutable_print_fields: &choices.mutable_print_fields,
    }
}

fn collect_printed_part<'a>(
    part: &'a super::TypeDecl,
    printed: &mut Vec<&'a str>,
    pointer_properties: &mut BTreeSet<&'a str>,
) {
    let public_instance = |modifiers: &[Modifier]| {
        modifiers.contains(&Modifier::Public)
            && !modifiers.contains(&Modifier::Static)
            && !modifiers.contains(&Modifier::Const)
    };
    for member in &part.members {
        match member {
            Member::Field {
                modifiers,
                declarators,
                ..
            } if public_instance(modifiers) => {
                printed.extend(declarators.iter().map(|field| field.name.as_ref()));
            }
            Member::Property {
                modifiers,
                name,
                ty,
                getter: Some(_),
                explicit_interface: None,
                ..
            } if public_instance(modifiers) && !modifiers.contains(&Modifier::Override) => {
                printed.push(name.as_ref());
                if matches!(ty.kind, TypeRefKind::Pointer(_)) {
                    pointer_properties.insert(name.as_ref());
                }
            }
            _ => {}
        }
    }
}
