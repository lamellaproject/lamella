//! Checks member declarations for hiding through inheritance.

use super::{Binder, indexer_display, qualified_method_with_modes, self_instantiation};
use crate::declaration::{declared_full_name, declared_type_name, qualified_type_name};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::symbols::{
    Accessibility, MethodSymbol, TypeInfo, TypeKind, metadata_type_name, same_parameter_list,
};
use crate::types::{TypeParameterSymbol, TypeSymbol};
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::ToString;
use alloc::vec::Vec;
use lamella_syntax::ast::{Member, Modifier, NamespaceMember, TypeDecl, TypeRef};
use lamella_syntax::span::Span;
use lamella_syntax::version::LanguageVersion;

#[derive(Clone, Copy)]
enum MemberShape<'a> {
    Field,
    Property,
    Event,
    Type(&'a [TypeParameterSymbol]),
    Method(&'a MethodSymbol),
    Indexer(&'a [TypeSymbol]),
}

impl MemberShape<'_> {
    fn arity(self) -> usize {
        match self {
            Self::Type(slots) => slots.len(),
            Self::Method(method) => method.type_parameters.len(),
            _ => 0,
        }
    }

    // Indexers and methods hide by signature. Other members hide by name
    // (ECMA-334 2nd ed 10.7.1.2, Hiding through inheritance), and a generic
    // declaration hides only one of the same arity (ECMA-334 4th ed 10.7.1.2,
    // Hiding through inheritance).
    fn hides(self, base: Self, version: LanguageVersion) -> bool {
        match (self, base) {
            (Self::Indexer(a), Self::Indexer(b)) => same_parameter_list(a, &[], b, &[]),
            (Self::Indexer(_), _) | (_, Self::Indexer(_)) => false,
            (Self::Method(a), Self::Method(b)) => {
                a.same_signature_parameters(b)
                    && a.signature_parameter_modes().eq(b.signature_parameter_modes())
            }
            (Self::Method(_), _) => base.arity() == 0 || self.arity() == base.arity(),
            // From C# 3 to 7.3 a nonmethod member hides a base method of the same name,
            // including a generic method (C# 3.0 spec, 3.7.1.2, Hiding through
            // inheritance). From C# 8 the arity rule holds again, as csc does.
            (_, Self::Method(_))
                if version >= LanguageVersion::CSharp3 && version < LanguageVersion::CSharp8 =>
            {
                true
            }
            _ => self.arity() == base.arity(),
        }
    }

    fn display(self, owner: &TypeSymbol, name: &str) -> Box<str> {
        let owner = &owner.clone().fold_builtin();
        match self {
            Self::Method(m) => qualified_method_with_modes(owner, name, m),
            Self::Indexer(indices) => format!("{owner}.{}", indexer_display(indices)).into(),
            Self::Type(slots) if !slots.is_empty() => {
                let names: Vec<_> = slots.iter().map(|s| s.name.as_ref()).collect();
                format!("{owner}.{name}<{}>", names.join(", ")).into()
            }
            _ => format!("{owner}.{name}").into(),
        }
    }
}

struct InheritedMember<'a> {
    owner: &'a TypeSymbol,
    shape: MemberShape<'a>,
    overridable: bool,
}

pub(super) fn indexer_signature(accessor: &MethodSymbol) -> Option<(&[TypeSymbol], &TypeSymbol)> {
    if !accessor.is_accessor || accessor.explicit_interface.is_some() {
        return None;
    }
    let (parameters, element) = if accessor.name.starts_with("get_") {
        (accessor.parameters.as_slice(), &accessor.return_type)
    } else if accessor.name.starts_with("set_") {
        let (element, indices) = accessor.parameters.split_last()?;
        (indices, element)
    } else {
        return None;
    };
    (!parameters.is_empty()).then_some((parameters, element))
}

// Both accessor signatures participate in inheritance, even when only one accessor
// is declared (ECMA-334 2nd ed 17.2.7, Reserved member names).
fn reserved_accessor(info: &TypeInfo, method: &MethodSymbol) -> Option<Accessibility> {
    if !method.type_parameters.is_empty() {
        return None;
    }
    let (prefix, name) = method.name.split_once('_')?;
    let (indices, value) = match prefix {
        "get" => (method.parameters.as_slice(), None),
        "set" | "add" | "remove" => {
            let (last, parameters) = method.parameters.split_last()?;
            (parameters, Some(last))
        }
        _ => return None,
    };
    if matches!(prefix, "add" | "remove") {
        return info
            .events
            .iter()
            .find(|e| {
                indices.is_empty()
                    && e.explicit_interface.is_none()
                    && &*e.name == name
                    && value == Some(&e.ty)
            })
            .map(|e| e.accessibility);
    }
    if indices.is_empty() {
        let property = info.properties.iter().find(|p| {
            p.explicit_interface.is_none() && &*p.name == name && value.is_none_or(|ty| *ty == p.ty)
        })?;
        let access = if prefix == "get" {
            property.getter_accessibility
        } else {
            property.setter_accessibility
        };
        return Some(access.unwrap_or(property.accessibility));
    }
    info.methods.iter().find_map(|m| {
        let (parameters, element) = indexer_signature(m)?;
        (name == "Item"
            && same_parameter_list(indices, &[], parameters, &[])
            && value.is_none_or(|ty| ty == element))
        .then_some(m.accessibility)
    })
}

impl Binder {
    pub(crate) fn check_member_hiding(
        &mut self,
        namespace: &str,
        owner: &TypeSymbol,
        declaration: &TypeDecl,
    ) {
        let Some(info) = self.type_info_of(owner) else {
            return;
        };
        let key = (namespace.to_string(), declared_type_name(declaration));
        let Some(part) = self
            .model
            .source_parts
            .get(&key)
            .and_then(|parts| parts.get(&(self.source_unit, declaration.span.start)))
        else {
            return;
        };
        let mut methods = info.methods[part.members.methods.clone()]
            .iter()
            .filter(|m| !m.is_accessor && !m.is_operator);
        let constructed = self_instantiation(owner, &info.type_parameters);
        let owner = constructed.as_ref().unwrap_or(owner);
        let bases: Vec<_> = self.member_lookup_walk(owner, false).skip(1).collect();
        let mut reports = Vec::new();
        let mut check = |name: &str,
                         span,
                         shape: MemberShape<'_>,
                         has_new: bool,
                         explicit: Option<&TypeRef>| {
            if let Some(interface) = explicit {
                if !has_new {
                    return;
                }
                // An explicit implementation cannot hide an inherited member. Where new is
                // permitted, it therefore produces a warning (ECMA-334 2nd ed 17.2.2, The new
                // modifier, and 20.4.1, Explicit interface member implementations).
                // ECMA-334 4th ed 20.4.1 excludes new. The C# 3.0 spec and C# 4.0 spec,
                // both 13.4.1, permit it again. ECMA-334 5th ed 18.6.2 excludes it. Each
                // clause is titled Explicit interface member implementations.
                let kind = if matches!(
                    self.language_version,
                    LanguageVersion::CSharp1 | LanguageVersion::CSharp3 | LanguageVersion::CSharp4
                ) {
                    let implemented = shape.display(&crate::bind::bind_type(interface), name);
                    DiagnosticKind::UnnecessaryNew(format!("{owner}.{implemented}").into())
                } else {
                    DiagnosticKind::ModifierNotValidForItem { modifier: "new".into() }
                };
                reports.push(Diagnostic::new(kind, span));
            } else if let Some(report) = self.hiding_warning(owner, &bases, name, span, shape, has_new) {
                reports.push(report);
            }
        };
        for member in &declaration.members {
            match member {
                _ if crate::program::partial_methods::is_implementation(member) => continue,
                Member::Method {
                    modifiers,
                    name,
                    name_span,
                    explicit_interface,
                    ..
                } => {
                    let Some(method) = methods.next() else { continue };
                    if explicit_interface.is_some()
                        || (!modifiers.contains(&Modifier::Override) && method.name == *name)
                    {
                        check(
                            name,
                            *name_span,
                            MemberShape::Method(method),
                            modifiers.contains(&Modifier::New),
                            explicit_interface.as_ref(),
                        );
                    }
                }
                Member::Field {
                    modifiers,
                    declarators,
                    ..
                }
                | Member::EventField {
                    modifiers,
                    declarators,
                    ..
                } if !modifiers.contains(&Modifier::Override) => {
                    let shape = if matches!(member, Member::Field { .. }) {
                        MemberShape::Field
                    } else {
                        MemberShape::Event
                    };
                    for d in declarators {
                        check(&d.name, d.span, shape, modifiers.contains(&Modifier::New), None);
                    }
                }
                Member::Property {
                    modifiers,
                    name,
                    name_span,
                    explicit_interface,
                    ..
                }
                | Member::Event {
                    modifiers,
                    name,
                    name_span,
                    explicit_interface,
                    ..
                } if explicit_interface.is_some() || !modifiers.contains(&Modifier::Override) => {
                    let shape = if matches!(member, Member::Property { .. }) {
                        MemberShape::Property
                    } else {
                        MemberShape::Event
                    };
                    check(
                        name,
                        *name_span,
                        shape,
                        modifiers.contains(&Modifier::New),
                        explicit_interface.as_ref(),
                    );
                }
                Member::Indexer {
                    parameters,
                    modifiers,
                    name_span,
                    explicit_interface,
                    ..
                } if explicit_interface.is_some() || !modifiers.contains(&Modifier::Override) => {
                    let indices: Vec<_> = parameters
                        .iter()
                        .map(|p| self.normalize_for_signature(&crate::bind::parameter_symbol(p)))
                        .collect();
                    check(
                        "this",
                        *name_span,
                        MemberShape::Indexer(&indices),
                        modifiers.contains(&Modifier::New),
                        explicit_interface.as_ref(),
                    );
                }
                Member::NestedType(nested) => {
                    let (name, span, modifiers, arity) = match nested.as_ref() {
                        NamespaceMember::Type(t) => {
                            (&t.name, t.name_span, &t.modifiers, t.type_parameters.len())
                        }
                        NamespaceMember::Delegate(t) => {
                            (&t.name, t.name_span, &t.modifiers, t.type_parameters.len())
                        }
                        NamespaceMember::Enum(t) => (&t.name, t.name_span, &t.modifiers, 0),
                        NamespaceMember::Namespace(_) => continue,
                    };
                    let enclosing = declared_full_name(namespace, declaration);
                    let key = (enclosing, metadata_type_name(name, arity));
                    let Some(nested_info) = self.model.get(&key.0, &key.1) else {
                        continue;
                    };
                    let mut has_new = modifiers.contains(&Modifier::New);
                    if let NamespaceMember::Type(t) = nested.as_ref()
                        && t.modifiers.contains(&Modifier::Partial)
                    {
                        // Any part can mark the nested type as new (ECMA-334 4th ed 17.2.2,
                        // The new modifier). Report once at the first declaration.
                        if self.model.source_parts.get(&key).and_then(|p| p.keys().next())
                            != Some(&(self.source_unit, t.span.start))
                        {
                            continue;
                        }
                        has_new = self.new_partial_types.contains(&key);
                    }
                    let start = nested_info.type_parameters.len().saturating_sub(arity);
                    check(
                        name,
                        span,
                        MemberShape::Type(&nested_info.type_parameters[start..]),
                        has_new,
                        None,
                    );
                }
                _ => {}
            }
        }
        self.diagnostics.extend(reports);
    }

    fn hiding_warning(
        &self,
        owner: &TypeSymbol,
        bases: &[(TypeSymbol, Cow<'_, TypeInfo>)],
        name: &str,
        span: Span,
        shape: MemberShape<'_>,
        has_new: bool,
    ) -> Option<Diagnostic> {
        if matches!(name, "Deconstruct" | "Equals" | "<Clone>$") && self.in_generated_record_body(span) { return None; }
        let mut candidates = Vec::new();
        for (base, info) in bases {
            let mut add = |kind, access, virtual_slot| {
                if self.accessible_from(owner, base, access) {
                    candidates.push(InheritedMember {
                        owner: base,
                        shape: kind,
                        overridable: info.kind != TypeKind::Interface && virtual_slot,
                    });
                }
            };
            if matches!(shape, MemberShape::Indexer(_)) {
                for m in &info.methods {
                    if let Some((indices, _)) = indexer_signature(m) {
                        add(
                            MemberShape::Indexer(indices),
                            m.accessibility,
                            m.is_virtual || m.is_abstract || m.is_override,
                        );
                    }
                }
                continue;
            }
            if self.language_version < LanguageVersion::CSharp8
                && let MemberShape::Method(method) = shape
                && let Some(access) = reserved_accessor(info, method)
            {
                add(shape, access, false);
            }
            for p in info
                .properties
                .iter()
                .filter(|p| &*p.name == name && p.explicit_interface.is_none())
            {
                add(
                    MemberShape::Property,
                    p.accessibility,
                    p.is_virtual || p.is_abstract || p.is_override,
                );
            }
            for e in info
                .events
                .iter()
                .filter(|e| &*e.name == name && e.explicit_interface.is_none())
            {
                add(
                    MemberShape::Event,
                    e.accessibility,
                    e.is_virtual || e.is_abstract || e.is_override,
                );
            }
            for f in info.fields.iter().filter(|f| &*f.name == name) {
                add(MemberShape::Field, f.accessibility, false);
            }
            for m in info.methods.iter().filter(|m| {
                &*m.name == name && !m.is_accessor && !m.is_operator && m.explicit_interface.is_none()
            }) {
                add(
                    MemberShape::Method(m),
                    m.accessibility,
                    (m.is_virtual && !m.is_sealed) || m.is_abstract || m.is_override,
                );
            }
            let scope = qualified_type_name(&info.namespace, &info.name);
            for arity in core::iter::once(0).chain((shape.arity() != 0).then_some(shape.arity())) {
                if let Some(t) = self.model.get(&scope, &metadata_type_name(name, arity))
                    && t.enclosing.is_some()
                {
                    let start = t.type_parameters.len().saturating_sub(arity);
                    add(
                        MemberShape::Type(&t.type_parameters[start..]),
                        t.accessibility,
                        false,
                    );
                }
            }
        }
        // A nearer declaration can already hide the member on an inherited path
        // (ECMA-334 2nd ed 10.7.1.2, Hiding through inheritance).
        let hidden = candidates.iter().find(|candidate| {
            shape.hides(candidate.shape, self.language_version)
                && (self.language_version >= LanguageVersion::CSharp8
                    || !candidates.iter().any(|other| {
                        other.owner != candidate.owner
                            && other.shape.hides(candidate.shape, self.language_version)
                            && self
                                .member_lookup_walk(other.owner, false)
                                .skip(1)
                                .any(|(ty, _)| ty == *candidate.owner)
                    }))
        });
        let kind = match (has_new, hidden) {
            (false, Some(base)) => {
                let member = shape.display(owner, name);
                let inherited = base.shape.display(base.owner, name);
                if base.overridable && core::mem::discriminant(&shape) == core::mem::discriminant(&base.shape)
                {
                    DiagnosticKind::HidesVirtualMember { member, inherited }
                } else {
                    DiagnosticKind::HidesInheritedMember { member, inherited }
                }
            }
            (true, None) => DiagnosticKind::UnnecessaryNew(shape.display(owner, name)),
            _ => return None,
        };
        Some(Diagnostic::new(kind, span))
    }
}
