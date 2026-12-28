//! Resolve the signatures in all parts of a record before choosing its generated members.

use crate::bind::bind_type;
use crate::declaration::{declared_full_name, declared_type_name, qualified_type_name};
use crate::diagnostic::DiagnosticPhase;
use crate::program::{method_signature, named_symbol, qualify_compilation_signatures};
use crate::symbols::{ParameterMode, TypeInfo};
use crate::{Binder, Diagnostic, DiagnosticKind, MethodSymbol, Model, SpecialType, TypeSymbol, collect_into};
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use lamella_syntax::ast::{
    CompilationUnit, ConstructorInitializerKind, Member, Modifier, NamespaceMember, Parameter, RecordParts,
    TypeDecl, TypeKind,
};
use lamella_syntax::parser::ParsedSubmission;
use lamella_syntax::parser::records::{
    RecordLayout, RecordMemberChoices, RecordRole, expand_record, primary_constructor,
};
use lamella_syntax::span::Span;
use lamella_syntax::version::LanguageVersion;

mod attributes;
mod copy;
mod positions;
mod printing;
mod replacements;
mod state;
pub(crate) mod interfaces;
pub(crate) mod inheritance;
mod inherited_positions;
mod positional_fields;
pub(crate) mod sealed_printing;

/// Keep the constructor's index so every part uses the same signature
/// after the compiler resolves aliases in the part that declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordInfo {
    primary: Option<usize>,
    field_targets: BTreeMap<(usize, Span), String>,
    pub(crate) generated_at: (usize, Span),
    pub(crate) base_argument_span: Option<Span>,
}

impl RecordInfo {
    pub(crate) fn from_part(declaration: &TypeDecl, methods: &mut [MethodSymbol]) -> Option<Self> {
        let record = declaration.record.as_ref()?;
        let layout = record.layout.as_ref()?;
        // The primary list selects the part that owns the generated members.
        // Without a list, use the first part, even if a base error prevents
        // this record from generating any members.
        if layout.has_primary {
            if record.parameters.is_none() || layout.duplicate_list {
                return None;
            }
        } else if layout.secondary_part {
            return None;
        }
        // A new slot with an explicit override still implements an abstract
        // base clone (C# 9 proposal, Records, Copy and Clone members).
        if layout.covariant_clone && let Some(slot) = methods.iter_mut().find(|m| &*m.name == "<Clone>$") {
            slot.is_override = true;
        }
        let primary = layout
            .roles
            .iter()
            .position(|role| *role == Some(RecordRole::Primary))
            .map(|index| {
                declaration.members[..index]
                    .iter()
                    .filter(|member| matches!(member, Member::Constructor { modifiers, .. }
                        if !modifiers.contains(&Modifier::Static)))
                    .count()
            });
        Some(Self {
            primary,
            field_targets: attributes::field_targets(declaration, layout),
            generated_at: (layout.unit, record.keyword_span),
            base_argument_span: record.base_argument_span,
        })
    }
}

impl TypeInfo {
    pub(crate) fn merge_record_info(&mut self, record: Option<RecordInfo>) {
        if let Some(mut record) = record {
            // Merging the constructors drops the implicit constructor at
            // the end of the preceding part before it appends this part.
            if let Some(index) = &mut record.primary {
                *index += self.constructors.len() - usize::from(self.synthesized_constructor);
            }
            self.record = Some(record);
        }
    }

    pub(crate) fn record_primary(&self) -> Option<&MethodSymbol> {
        self.constructors.get(self.record.as_ref()?.primary?)
    }
}

/// The path uses indices into the written tree. Appending generated members
/// leaves every path valid, including paths to records nested in records.
struct RecordSite<'a> {
    unit: usize,
    path: Vec<usize>,
    declaration: &'a TypeDecl,
}

impl RecordSite<'_> {
    fn in_copy<'a>(&self, units: &'a mut [CompilationUnit]) -> &'a mut TypeDecl {
        let mut member = &mut units[self.unit].members[self.path[0]];
        for &index in &self.path[1..] {
            member = match member {
                NamespaceMember::Namespace(ns) => &mut ns.members[index],
                NamespaceMember::Type(ty) => {
                    let Member::NestedType(inner) = &mut ty.members[index] else {
                        unreachable!("expected a nested type");
                    };
                    inner
                }
                _ => unreachable!("expected a namespace or a containing type"),
            };
        }
        let NamespaceMember::Type(ty) = member else {
            unreachable!("expected a record")
        };
        ty
    }
}

type TypeKey = (String, String);

#[derive(Default)]
struct RecordGroup<'a> {
    parts: Vec<RecordSite<'a>>,
    primary: Option<usize>,
}

fn needs_preparation(member: &NamespaceMember) -> bool {
    match member {
        NamespaceMember::Namespace(ns) => ns.members.iter().any(needs_preparation),
        NamespaceMember::Type(ty) => {
            ty.record.as_ref().is_some_and(|record| record.layout.is_none())
                || ty
                    .members
                    .iter()
                    .any(|m| matches!(m, Member::NestedType(inner) if needs_preparation(inner)))
        }
        _ => false,
    }
}

fn index_record_parts<'a>(
    unit: usize,
    member: &'a NamespaceMember,
    namespace: &str,
    path: &mut Vec<usize>,
    groups: &mut BTreeMap<TypeKey, RecordGroup<'a>>,
) {
    match member {
        NamespaceMember::Namespace(ns) => {
            let mut inner = String::from(namespace);
            for part in &ns.name.parts {
                inner = qualified_type_name(&inner, part);
            }
            for (i, child) in ns.members.iter().enumerate() {
                path.push(i);
                index_record_parts(unit, child, &inner, path, groups);
                path.pop();
            }
        }
        NamespaceMember::Type(ty) => {
            if let Some(record) = &ty.record
                && record.layout.is_none()
            {
                let group = groups
                    .entry((String::from(namespace), declared_type_name(ty)))
                    .or_default();
                if record.parameters.is_some() && group.primary.is_none() {
                    group.primary = Some(group.parts.len());
                }
                group.parts.push(RecordSite {
                    unit,
                    path: path.clone(),
                    declaration: ty,
                });
            }
            let mut inner = None;
            for (i, m) in ty.members.iter().enumerate() {
                if let Member::NestedType(child) = m {
                    let enclosing = inner.get_or_insert_with(|| declared_full_name(namespace, ty));
                    path.push(i);
                    index_record_parts(unit, child, enclosing, path, groups);
                    path.pop();
                }
            }
        }
        _ => {}
    }
}

impl RecordGroup<'_> {
    // Give the primary parameters a constructor signature in their own part.
    // The regular qualification pass can then resolve their aliases and nullable
    // types in precisely the same scope as a written constructor's parameters.
    fn add_signatures(&self, units: &mut [CompilationUnit]) {
        for (i, site) in self.parts.iter().enumerate() {
            let ty = site.in_copy(units);
            let record = ty.record.as_mut().unwrap();
            record.layout = Some(Box::new(RecordLayout {
                written: ty.members.len(),
                roles: alloc::vec![None; ty.members.len()],
                has_primary: self.primary.is_some(),
                duplicate_list: record.parameters.is_some() && self.primary != Some(i),
                last_part_unit: self.parts.last().unwrap().unit,
                unit: site.unit,
                secondary_part: i != 0,
                ..RecordLayout::default()
            }));
            if self.primary == Some(i) {
                let parameters = record.parameters.clone().unwrap();
                let span = record.keyword_span;
                ty.members.push(primary_constructor(ty, parameters, span, None));
            }
        }
    }

    fn write_record_parts(&self, units: &mut [CompilationUnit], choices: &RecordMemberChoices<'_>) {
        for (i, site) in self.parts.iter().enumerate() {
            let ty = site.in_copy(units);
            let layout = ty.record.as_mut().unwrap().layout.as_mut().unwrap();
            layout.written_hash = choices.written.contains(&RecordRole::Hash);
            if i == self.primary.unwrap_or(0) {
                ty.members.truncate(layout.written);
                expand_record(ty, choices);
                attributes::record_attributes(ty);
            }
        }
    }
}

fn matching_record_member(method: &MethodSymbol) -> bool {
    method.explicit_interface.is_none() && !method.is_accessor && !method.is_vararg && !method.is_generic()
}

// A positional parameter can be an input parameter. Its output in Deconstruct
// still has the underlying type (C# 9 proposal, Records, Deconstruct).
fn matches_deconstruct(method: &MethodSymbol, primary: &MethodSymbol) -> bool {
    !primary.parameters.is_empty()
        && method.parameters.len() == primary.parameters.len()
        && method
            .parameters
            .iter()
            .zip(&primary.parameters)
            .all(|(output, input)| {
                let input = match input {
                    TypeSymbol::ByRef(ty) => ty.as_ref(),
                    ty => ty,
                };
                matches!(output, TypeSymbol::ByRef(ty) if ty.as_ref() == input)
            })
}

fn choose_record_members<'a>(
    binder: &mut Binder,
    key: &TypeKey,
    group: &RecordGroup<'a>,
    units: &mut [CompilationUnit],
    generated: &mut inherited_positions::GeneratedPositions,
) -> RecordMemberChoices<'a> {
    let mut choices = RecordMemberChoices {
        parts: group.parts.iter().map(|site| site.declaration).collect(),
        ..RecordMemberChoices::default()
    };
    let (namespace, name) = key;
    let previous = binder.replace_current_type(Some(named_symbol(namespace, name)));
    let own = binder.current_type_as_value();
    binder.replace_current_type(previous);
    let model = binder.model();
    let Some(info) = model.get(namespace, name) else {
        return choices;
    };
    choices.self_type = state::record_self_type(&own, group);
    interfaces::record_bases(info, &own, &mut choices);
    if choices.has_class_base {
        let part = group.parts[group.primary.unwrap_or(0)].declaration;
        choices.derived = inheritance::record_derived_slots(model, &own, part.record.as_ref().unwrap().keyword_span);
        sealed_printing::inherit(model, info, &mut choices);
    }
    choices.has_stack_guard = printing::has_stack_guard(model);
    choices.mutable_print_fields = printing::mutable_print_fields(model, info);
    let builder = named_symbol("System.Text", "StringBuilder");
    let members = |site: &RecordSite<'_>| {
        let origin = (site.unit, site.declaration.span.start);
        Some(&model.source_parts.get(key)?.get(&origin)?.members)
    };
    let primary = group.primary.and_then(|index| {
        let part = members(&group.parts[index])?;
        info.constructors.get(part.constructors.clone().next_back()?)
    });
    // Prefer the written output signature (C# 9 proposal, Records, Deconstruct).
    // Otherwise keep the conflicting declaration so the diagnostic points
    // to its name, even when the primary constructor is in another part.
    let deconstruct = primary.and_then(|ctor| {
        info.methods_named("Deconstruct")
            .filter(|m| matching_record_member(m) && matches_deconstruct(m, ctor))
            .min_by_key(|m| m.signature_parameter_modes().any(|mode| mode != ParameterMode::Out))
    });
    for site in &group.parts {
        let Some(part) = members(site) else { continue };
        let ty = site.in_copy(units);
        let layout = ty.record.as_mut().unwrap().layout.as_mut().unwrap();
        // Collection keeps source order within each part. Pair only written
        // declarations with their signatures. This skips accessors and the
        // extra constructor used to resolve the primary parameters.
        let mut methods = info.methods[part.methods.clone()]
            .iter()
            .filter(|m| !m.is_accessor);
        let mut constructors = info.constructors[part.constructors.clone()].iter();
        for (member, role) in site.declaration.members.iter().zip(&mut layout.roles) {
            *role = match member {
                Member::Property {
                    name,
                    explicit_interface: None,
                    ..
                } if name.as_ref() == "EqualityContract" => Some(RecordRole::EqualityContract),
                Member::Constructor { modifiers, .. } if !modifiers.contains(&Modifier::Static) => {
                    let Some(ctor) = constructors.next() else { continue };
                    if !ctor.is_vararg
                        && primary.is_some_and(|p| {
                            ctor.same_signature_parameters(p)
                                && ctor.signature_parameter_modes().eq(p.signature_parameter_modes())
                        })
                    {
                        Some(RecordRole::Primary)
                    } else if !ctor.is_vararg && ctor.parameters == core::slice::from_ref(&own) {
                        Some(RecordRole::Copy)
                    } else {
                        choices.constructor = true;
                        None
                    }
                }
                Member::Method { .. } | Member::Operator { .. } | Member::ConversionOperator { .. } => {
                    let Some(method) = methods.next().filter(|m| matching_record_member(m)) else {
                        continue;
                    };
                    record_slot(method, &own, info.base.as_ref(), &builder, deconstruct)
                }
                _ => None,
            };
            if let Some(slot) = *role {
                choices.written.insert(slot);
            }
        }
    }
    let header = &group.parts[group.primary.unwrap_or(0)];
    let start = members(header).map_or(0, |part| part.fields.start);
    state::record_state(info, header.declaration.name_span, start, &mut choices);
    positions::choose_positions(model, info, group, units, &mut choices);
    if let Some(primary) = primary {
        copy::choose_copy_constructor(&own, primary, group, units, &mut choices);
        generated.choose_inherited_positions(binder, key, &own, primary, group, &mut choices);
    }
    choices
}

fn record_slot(
    method: &MethodSymbol,
    own: &TypeSymbol,
    base: Option<&TypeSymbol>,
    builder: &TypeSymbol,
    deconstruct: Option<&MethodSymbol>,
) -> Option<RecordRole> {
    Some(match (method.name.as_ref(), method.parameters.as_slice()) {
        ("Equals", [other]) if other == own => RecordRole::TypedEquals,
        ("Equals", [TypeSymbol::Special(SpecialType::Object)]) => RecordRole::ObjectEquals,
        ("Equals", [other]) if Some(other) == base => RecordRole::BaseEquals,
        ("GetHashCode", []) => RecordRole::Hash,
        ("ToString", []) => RecordRole::ToString,
        ("PrintMembers", [ty]) if ty == builder => RecordRole::PrintMembers,
        ("Deconstruct", _) if deconstruct.is_some_and(|chosen| core::ptr::eq(method, chosen)) => {
            RecordRole::Deconstruct
        }
        ("op_Equality", [left, right]) if method.is_operator && left == own && right == own => {
            RecordRole::Equality
        }
        ("op_Inequality", [left, right]) if method.is_operator && left == own && right == own => {
            RecordRole::Inequality
        }
        _ => return None,
    })
}

/// Return the declarations shared by binding and emission. A unit with no
/// records or with a completed layout needs no copy.
#[must_use]
pub fn prepare_records<'a>(
    units: &'a [CompilationUnit],
    references: &Model,
    version: LanguageVersion,
) -> Cow<'a, [CompilationUnit]> {
    if !units.iter().flat_map(|unit| &unit.members).any(needs_preparation) {
        return Cow::Borrowed(units);
    }
    let mut groups = BTreeMap::new();
    let mut path = Vec::new();
    for (unit, source) in units.iter().enumerate() {
        for (i, member) in source.members.iter().enumerate() {
            path.push(i);
            index_record_parts(unit, member, "", &mut path, &mut groups);
            path.pop();
        }
    }
    let mut prepared = units.to_vec();
    for group in groups.values() {
        group.add_signatures(&mut prepared);
    }
    // Each part now has a layout, so collect_into takes the ordinary path.
    // Any earlier submissions already have qualified signatures. The indices
    // for this pass refer to the new units alone.
    let mut model = references.clone();
    model.source_units = 0;
    for unit in &prepared {
        collect_into(&mut model, unit);
    }
    let mut binder = Binder::with_model(model);
    binder.set_language_version(version);
    qualify_compilation_signatures(&mut binder, &prepared);
    // SignatureCanon can qualify the first part of a generic name as
    // a type when exactly one type in the model has that simple name.
    let system_type_collision = binder.model().type_with_simple_name("System").is_some();
    let mut generated = inherited_positions::GeneratedPositions::default();
    for (key, group) in inheritance::record_base_order(binder.model(), &groups) {
        if inheritance::skip_invalid_base(binder.model(), key, group, &mut prepared) {
            continue;
        }
        let mut choices = choose_record_members(&mut binder, key, group, &mut prepared, &mut generated);
        choices.system_type_collision = system_type_collision;
        group.write_record_parts(&mut prepared, &choices);
        copy::mark_required_copy(&binder, key, group, &mut prepared);
    }
    Cow::Owned(prepared)
}

/// Prepare a single source file against the same references as its caller.
#[must_use]
pub fn prepare_unit<'a>(
    unit: &'a CompilationUnit,
    references: &Model,
    version: LanguageVersion,
) -> Cow<'a, CompilationUnit> {
    match prepare_records(core::slice::from_ref(unit), references, version) {
        Cow::Borrowed(_) => Cow::Borrowed(unit),
        Cow::Owned(mut units) => Cow::Owned(units.pop().unwrap()),
    }
}

/// A session retains the expanded types so later submissions see their methods.
#[must_use]
pub fn prepare_submission(
    mut parsed: ParsedSubmission,
    references: impl FnOnce() -> Model,
    version: LanguageVersion,
) -> ParsedSubmission {
    if parsed.types.iter().any(needs_preparation) {
        let unit = CompilationUnit {
            global_usings: Vec::new(),
            usings: parsed.usings.clone(),
            members: core::mem::take(&mut parsed.types),
            global_attributes: Vec::new(),
            span: Span::empty_at(0),
            defined_symbols: Default::default(),
            nullable: Default::default(),
            unsafe_blocks: Vec::new(),
            identifier_spans: Vec::new(),
            callback_operators: Vec::new(),
            caller_source: None,
        };
        parsed.types = prepare_unit(&unit, &references(), version).into_owned().members;
    }
    parsed
}

pub(crate) fn check_record_header(
    binder: &mut Binder,
    namespace: &str,
    declaration: &TypeDecl,
    record: &RecordParts,
) {
    for &span in &record.parameter_spans.invalid_modifiers {
        binder.report(Diagnostic::new(DiagnosticKind::OperatorRefOrOut, span));
    }
    let Some(layout) = record.layout.as_deref() else {
        return;
    };
    positions::check_conflicts(binder, declaration, layout);
    copy::report_primary_conflict(binder, declaration, layout);
    state::check_pointer_fields(binder, declaration);
    attributes::check_targets(binder, layout);
    if layout.duplicate_list
        && let Some(span) = record.parameter_list_start
    {
        binder.report(Diagnostic::new(
            DiagnosticKind::DuplicateRecordParameterList,
            span,
        ));
    }
    if let Some(parameters) = &record.parameters
        && layout.roles[layout.written..].contains(&Some(RecordRole::Primary))
    {
        check_record_positions(binder, declaration, parameters, layout);
        binder.expect_record_reads(declaration, parameters, layout);
    }
    let sealed = binder
        .model()
        .get(namespace, &declared_type_name(declaration))
        .is_some_and(|info| info.is_sealed);
    for (member, &role) in declaration.members.iter().zip(&layout.roles).take(layout.written) {
        if let Member::Constructor {
            modifiers,
            initializer,
            name_span,
            ..
        } = member
        {
            // A written constructor with the primary signature is a duplicate
            // (C# 9 proposal, Records, Primary Constructor). Keep just the
            // written declaration so the error points to its name in either
            // order of the source files.
            if role == Some(RecordRole::Primary) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::DuplicateMethod {
                        type_name: declaration.name.clone(),
                        member: declaration.name.clone(),
                    },
                    *name_span,
                ));
                continue;
            }
            if declaration.kind == TypeKind::Class && role == Some(RecordRole::Copy) {
                copy::check_record_copy(binder, &declaration.name, modifiers, initializer.as_ref(), *name_span, sealed);
                continue;
            }
            // A secondary constructor in any part of a positional record class
            // must chain through this unless it copies the record (C# 9 proposal,
            // Records, Primary Constructor). Check the initializer in the body
            // phase so a declaration error withholds the diagnostic.
            if declaration.kind == TypeKind::Class
                && layout.has_primary
                && !modifiers.contains(&Modifier::Static)
            {
                let span = match initializer {
                    Some(init) if init.kind == ConstructorInitializerKind::This => continue,
                    Some(init) => init.span,
                    None => *name_span,
                };
                binder.report(Diagnostic {
                    kind: DiagnosticKind::RecordConstructorMustChainToThis,
                    span,
                    phase: DiagnosticPhase::Body,
                });
            }
        } else if let Some(role) = role {
            check_record_slot(binder, declaration, member, role, sealed, layout.written_hash);
        }
    }
}

// Compare the resolved types because each part can have different aliases.
// A position needs a readable instance member of the parameter's type
// (C# 9 proposal, Records, Properties, and C# 10 proposal, Record structs,
// Allow user-defined positional members to be fields).
fn check_record_positions(binder: &mut Binder, declaration: &TypeDecl, parameters: &[Parameter], layout: &RecordLayout) {
    positional_fields::check_version(binder, parameters);
    let Some(info) = binder.model().get_by_symbol(&binder.current_type_or_error()) else {
        return;
    };
    let Some(primary) = info.record_primary() else {
        return;
    };
    let mut diagnostics = Vec::new();
    let own = || alloc::format!("{}", binder.current_type_as_value()).into_boxed_str();
    for (parameter, input) in parameters.iter().zip(&primary.parameters) {
        let ty = match input {
            TypeSymbol::ByRef(element) => element.as_ref(),
            _ => input,
        };
        let name = &parameter.name;
        let owner = if let Some(property) = info.find_property(name) {
            if property.is_override
                && let Some(error) = inherited_positions::check_init_accessor(binder, declaration, layout, parameter, ty)
            {
                diagnostics.push(error);
            }
            if (property.has_getter && !property.is_static && property.ty == *ty)
                || (name.as_ref() == "EqualityContract"
                    && layout.roles[layout.written..].contains(&Some(RecordRole::EqualityContract)))
            {
                continue;
            }
            own()
        } else if let Some(field) = info.find_field(name) {
            if info.find_event(name).is_some() || (!field.is_static && field.ty == *ty) {
                continue;
            }
            own()
        } else if positions::object_method(binder.model(), name) {
            "object".into()
        } else if let Some(inherited_positions::Position::Mismatch(owner)) =
            inherited_positions::inherited_member(binder, &binder.current_type_as_value(), name, ty, None)
        {
            alloc::format!("{owner}").into_boxed_str()
        } else {
            continue;
        };
        diagnostics.push(Diagnostic::new(
            DiagnosticKind::RecordPositionMismatch {
                owner,
                name: name.clone(),
                expected: record_position_type(ty),
            },
            parameter.name_span,
        ));
    }
    for diagnostic in diagnostics {
        binder.report(diagnostic);
    }
}

fn record_position_type(ty: &TypeSymbol) -> Box<str> {
    if let TypeSymbol::Array { element, rank } = ty
        && *rank > 1
    {
        return alloc::format!("{element}[{}*]", "*,".repeat(*rank as usize - 1)).into();
    }
    alloc::format!("{ty}").into()
}

// The same signature that suppresses a generated method determines which
// declaration must meet its requirements (C# 9 proposal, Records, Members
// of a record type and Deconstruct).
fn check_record_slot(
    binder: &mut Binder,
    declaration: &TypeDecl,
    member: &Member,
    role: RecordRole,
    sealed: bool,
    written_hash: bool,
) {
    if matches!(role, RecordRole::EqualityContract | RecordRole::PrintMembers) {
        return replacements::check_contract_or_printer(binder, &declaration.name, member, role, sealed);
    }
    // The record reserves both operators on a pair of its own type (C# 9
    // proposal, Records, Equality members). Only an exact match reaches
    // this check. Report the conflict at the written operator in its part.
    if let Member::Operator { operator, operator_span, .. } = member
        && matches!(role, RecordRole::Equality | RecordRole::Inequality)
    {
        binder.report(Diagnostic::new(
            DiagnosticKind::DuplicateMethod {
                type_name: declaration.name.clone(),
                member: operator.method_name(2).into(),
            },
            *operator_span,
        ));
        return;
    }
    let Member::Method {
        modifiers,
        return_type,
        name,
        parameters,
        name_span,
        ..
    } = member
    else {
        return;
    };
    let signature = || method_signature(&declaration.name, name, parameters);
    sealed_printing::check_method(binder, role, sealed, modifiers, *name_span);
    let is_static = modifiers.contains(&Modifier::Static);
    let mut report = |kind| binder.report(Diagnostic::new(kind, *name_span));
    match role {
        RecordRole::Hash | RecordRole::ToString => {
            if is_static || !modifiers.contains(&Modifier::Override) {
                report(DiagnosticKind::RecordMemberNotOverriding { member: signature() });
            } else if role == RecordRole::Hash && !sealed && modifiers.contains(&Modifier::Sealed) {
                report(DiagnosticKind::RecordMemberSealed { member: signature() });
            }
        }
        RecordRole::Deconstruct => replacements::check_deconstruct(binder, &declaration.name, member),
        RecordRole::ObjectEquals | RecordRole::BaseEquals => report(DiagnosticKind::DuplicateMethod {
            type_name: declaration.name.clone(),
            member: name.clone(),
        }),
        RecordRole::TypedEquals => {
            if !sealed && !replacements::overridable(modifiers) {
                report(DiagnosticKind::RecordMemberNotOverridable { member: signature() });
            } else if is_static {
                report(DiagnosticKind::RecordMemberStatic { member: signature() });
            }
            if !modifiers.contains(&Modifier::Public) {
                report(DiagnosticKind::RecordMemberNotPublic { member: signature() });
            }
            if binder.canonicalize(&bind_type(return_type)) != TypeSymbol::Special(SpecialType::Boolean) {
                binder.report(Diagnostic::new(
                    DiagnosticKind::RecordMemberReturn {
                        member: signature(),
                        expected: "bool",
                    },
                    *name_span,
                ));
            }
            if !written_hash {
                binder.report(Diagnostic::new(
                    DiagnosticKind::RecordEqualsWithoutGetHashCode {
                        name: declaration.name.clone(),
                    },
                    *name_span,
                ));
            }
        }
        _ => {}
    }
}
