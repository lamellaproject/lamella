//! Choose inherited positional members in base class order (C# 9 proposal, Records, Properties).

use super::{RecordGroup, RecordLayout, RecordMemberChoices, TypeKey};
use crate::{Binder, Diagnostic, DiagnosticKind, MethodSymbol, TypeSymbol};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use lamella_syntax::ast::{Member, Parameter, TypeDecl};

// The first model contains the written members and primary constructors.
// Keep the names of generated properties until the next model can supply
// their types, including any substitutions from a derived class.
#[derive(Default)]
pub(super) struct GeneratedPositions(BTreeMap<TypeKey, BTreeSet<Box<str>>>);

pub(super) enum Position {
    Reused,
    Override { owner: TypeSymbol, has_set: bool },
    Mismatch(TypeSymbol),
}

impl GeneratedPositions {
    pub(super) fn choose_inherited_positions(
        &mut self,
        binder: &Binder,
        key: &TypeKey,
        own: &TypeSymbol,
        primary: &MethodSymbol,
        group: &RecordGroup<'_>,
        choices: &mut RecordMemberChoices<'_>,
    ) {
        let Some(index) = group.primary else { return };
        let record = group.parts[index].declaration.record.as_ref().unwrap();
        let mut generated = BTreeSet::new();
        for (parameter, input) in record
            .parameters
            .as_ref()
            .unwrap()
            .iter()
            .zip(&primary.parameters)
        {
            let name = &parameter.name;
            if choices.written_positions.contains(name) {
                continue;
            }
            if choices.has_class_base {
                let ty = match input {
                    TypeSymbol::ByRef(element) => element.as_ref(),
                    _ => input,
                };
                match inherited_member(binder, own, name, ty, Some(self)) {
                    Some(Position::Override { .. }) => {
                        choices
                            .position_overrides
                            .insert(name.clone(), parameter.name_span);
                    }
                    Some(Position::Reused | Position::Mismatch(_)) => {
                        choices.written_positions.insert(name.clone());
                        continue;
                    }
                    None => {}
                }
            }
            generated.insert(name.clone());
        }
        if !generated.is_empty() {
            self.0.insert(key.clone(), generated);
        }
    }
}

// Stop at the first accessible declaration. A concrete property supplies
// its own value even when it is virtual. A matching abstract property
// needs an override (C# 9 proposal, Records, Properties).
pub(super) fn inherited_member(
    binder: &Binder,
    own: &TypeSymbol,
    name: &str,
    ty: &TypeSymbol,
    generated: Option<&GeneratedPositions>,
) -> Option<Position> {
    for (owner, info) in binder.model().base_class_chain(own).resolved().skip(1) {
        if let Some(generated) = generated
            && generated
                .0
                .get(&(String::from(&*info.namespace), String::from(&*info.name)))
                .is_some_and(|names| names.contains(name))
        {
            return Some(Position::Reused);
        }
        let accessible = |access| binder.record_member_accessible(own, &owner, access);
        if let Some(property) = info.find_property(name).filter(|p| accessible(p.accessibility)) {
            return Some(
                if property.is_static || !property.has_getter || property.ty != *ty {
                    Position::Mismatch(owner)
                } else if property.is_abstract {
                    Position::Override {
                        owner,
                        has_set: property.has_setter && !property.is_init,
                    }
                } else {
                    Position::Reused
                },
            );
        }
        if let Some(field) = super::positional_fields::inherited(binder, own, &owner, &info, name, ty) { return Some(field); }
        if info
            .methods_named(name)
            .any(|m| !m.is_accessor && accessible(m.accessibility))
            || info.find_event(name).is_some_and(|e| accessible(e.accessibility))
            || binder
                .model()
                .get(&super::qualified_type_name(&info.namespace, &info.name), name)
                .is_some_and(|t| t.enclosing.is_some() && accessible(t.accessibility))
        {
            return Some(Position::Mismatch(owner));
        }
    }
    None
}

// The ordinary override checks cover accessibility and missing accessors.
// A generated property also needs an init accessor on its abstract base
// (C# 9 proposal, Records, Properties).
pub(super) fn check_init_accessor(
    binder: &Binder,
    declaration: &TypeDecl,
    layout: &RecordLayout,
    parameter: &Parameter,
    ty: &TypeSymbol,
) -> Option<Diagnostic> {
    let name = &parameter.name;
    if !declaration.members[layout.written..]
        .iter()
        .any(|m| matches!(m, Member::Property { name: generated, .. } if generated == name))
    {
        return None;
    }
    let own = binder.current_type_as_value();
    let Position::Override { owner, has_set: true } = inherited_member(binder, &own, name, ty, None)? else {
        return None;
    };
    Some(Diagnostic::new(
        DiagnosticKind::RecordInitMismatch {
            member: alloc::format!("{own}.{name}").into(),
            base_member: alloc::format!("{owner}.{name}").into(),
        },
        parameter.name_span,
    ))
}
