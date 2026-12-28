//! Resolve the class base of each record and check the two declarations
//! together (C# 9 proposal, Records, Inheritance).

use super::{RecordGroup, TypeKey, interfaces};
use crate::symbols::{TypeInfo, TypeKind};
use crate::{
    Accessibility, Binder, Diagnostic, DiagnosticKind, MethodSymbol, Model, SpecialType, TypeSymbol,
};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
use lamella_syntax::ast::{CompilationUnit, Member, TypeDecl, TypeKind as DeclKind};
use lamella_syntax::parser::records::derived::DerivedRecord;
use lamella_syntax::span::Span;
use lamella_syntax::version::{Feature, LanguageVersion};

// A generated constructor uses the record keyword as its source span.
// Report a missing base call at the type name in that case and at the
// constructor name when the source declares the constructor.
pub(crate) fn base_call_span(declaration: &TypeDecl, member: &Member, span: Span) -> Span {
    match (&declaration.record, member) {
        (Some(record), _) if span == record.keyword_span => declaration.name_span,
        (Some(_), Member::Constructor { name_span, .. }) => *name_span,
        _ => span,
    }
}

// Each class has at most one direct class base. Follow that path to a
// finished group or an external base, then process the path in reverse.
// Compare definitions so a cycle that changes its type arguments also ends.
pub(super) fn record_base_order<'a, 's>(
    model: &Model,
    groups: &'a BTreeMap<TypeKey, RecordGroup<'s>>,
) -> Vec<(&'a TypeKey, &'a RecordGroup<'s>)> {
    let mut order = Vec::with_capacity(groups.len());
    let mut finished = BTreeSet::new();
    for entry in groups {
        let mut path = Vec::new();
        let mut active = BTreeSet::new();
        let mut next = Some(entry);
        while let Some((key, group)) = next {
            if finished.contains(key) || !active.insert(key) {
                break;
            }
            path.push((key, group));
            next = model
                .get(&key.0, &key.1)
                .and_then(|info| info.base.as_ref())
                .and_then(|ty| model.get_by_symbol(ty))
                .and_then(|base| {
                    groups.get_key_value(&(String::from(&*base.namespace), String::from(&*base.name)))
                });
        }
        finished.extend(active);
        order.extend(path.into_iter().rev());
    }
    order
}

fn clone_signature(method: &MethodSymbol) -> bool {
    method.name.as_ref() == "<Clone>$"
        && method.accessibility == Accessibility::Public
        && !method.is_static
        && !method.is_vararg
        && method.type_parameters.is_empty()
        && method.parameters.is_empty()
}

// A record that overrides EqualityContract also overrides the base clone.
// Keep that relationship even when a more specific return type gives the
// clone a separate signature in the library (C# 9 proposal, Records,
// Equality members and Copy and Clone members).
pub(crate) fn mark_imported_clone_override(info: &mut TypeInfo) {
    if info.kind != TypeKind::Class
        || !info.find_property("EqualityContract").is_some_and(|p| p.is_override)
    {
        return;
    }
    let mut clones = info.methods.iter_mut().filter(|method| clone_signature(method));
    let Some(slot) = clones.next() else {
        return;
    };
    if slot.is_virtual && clones.next().is_none() {
        slot.is_override = true;
    }
}

// A library has no record keyword. Look for the reserved clone on the
// constructed type, including a slot whose result is an ancestor
// (C# 9 proposal, Records, Copy and Clone members).
fn record_clone_slot<'a>(model: &Model, ty: &TypeSymbol, info: &'a TypeInfo) -> Option<&'a MethodSymbol> {
    let mut methods = info.methods.iter().filter(|method| clone_signature(method));
    let slot = methods.next()?;
    if methods.next().is_some()
        || !(info.is_sealed || slot.is_virtual || slot.is_override || slot.is_abstract)
        || (&slot.return_type != ty
            && !model
                .base_class_chain(ty)
                .skip(1)
                .any(|base| base.ty == slot.return_type))
    {
        return None;
    }
    Some(slot)
}

fn record_class_shape(model: &Model, ty: &TypeSymbol, info: &TypeInfo) -> bool {
    info.kind == TypeKind::Class
        && (info.record.is_some() || (info.is_external && record_clone_slot(model, ty, info).is_some()))
}

// Only the runtime library can opt in to a separate slot for a more
// specific result (C# 9 proposals, Covariant returns, Summary, and
// Records, Copy and Clone members).
fn supports_covariant_clone(model: &Model) -> bool {
    let services = "System.Runtime.CompilerServices";
    let Some(object) = model.get("System", "Object") else { return false };
    let Some(features) = model.get(services, "RuntimeFeature") else { return false };
    object.assembly == features.assembly
        && features.fields.iter().any(|field| field.name.as_ref() == "CovariantReturnsOfClasses")
        && model.get(services, "PreserveBaseOverridesAttribute").is_some_and(|marker| {
            marker.assembly == object.assembly
        })
}

// Equals takes the immediate base. When the clone needs an inherited
// result, follow local declarations to the root or first imported clone,
// substituting the type arguments at each step.
pub(super) fn record_derived_slots(model: &Model, own: &TypeSymbol, span: Span) -> Option<DerivedRecord> {
    let mut base = None;
    let mut result = None;
    for (ty, info) in model.base_class_chain(own).resolved().skip(1) {
        if ty.clone().fold_builtin() == TypeSymbol::Special(SpecialType::Object) {
            break;
        }
        if base.is_none() {
            base = Some(super::state::field_type(&ty, span)?);
        }
        if info.is_external {
            let slot = record_clone_slot(model, &ty, &info)?;
            result = Some(slot.return_type.clone());
            break;
        }
        info.record.as_ref()?;
        result = Some(ty);
    }
    let inherited_clone_result = if supports_covariant_clone(model) {
        None
    } else {
        Some(super::state::field_type(&result?, span)?)
    };
    Some(DerivedRecord { base: base?, inherited_clone_result })
}

impl Binder {
    /// Resolve the method that the generated clone overrides. A constructed
    /// base needs both its type arguments and its open method signature.
    #[must_use]
    pub fn base_record_clone(&self, own: &TypeSymbol) -> Option<crate::MethodReference> {
        let model = self.model();
        let (base, info) = model.base_class_chain(own).resolved().nth(1)?;
        let slot = record_clone_slot(model, &base, &info)?;
        Some(crate::MethodReference {
            declaring_instantiation: self.chosen_declaring_instantiation(&base, slot, Some(&slot.return_type)),
            declaring_type: base,
            name: slot.name.clone(),
            parameters: Vec::new(),
            return_type: slot.return_type.clone(),
            is_static: false,
            is_vararg: false,
            instantiation: None,
        })
    }
}

fn is_circular_base(model: &Model, ty: &TypeSymbol) -> bool {
    let mut chain = model.base_class_chain(ty);
    chain.by_ref().for_each(|_| {});
    chain.is_circular()
}

// Leave an invalid chain to the declaration checks. A new property here
// could draw a hiding warning for a member the record cannot inherit.
pub(super) fn skip_invalid_base(
    model: &Model,
    key: &TypeKey,
    group: &RecordGroup<'_>,
    units: &mut [CompilationUnit],
) -> bool {
    let Some(ty) = model.get(&key.0, &key.1).and_then(|info| info.base.as_ref()) else {
        return false;
    };
    if ty.clone().fold_builtin() == TypeSymbol::Special(SpecialType::Object) {
        return false;
    }
    let Some(info) = model.get_by_symbol(ty) else {
        return false;
    };
    if !info.is_sealed && record_class_shape(model, ty, &info) && !is_circular_base(model, ty) {
        return false;
    }
    if let Some(index) = group.primary {
        let site = &group.parts[index];
        site.in_copy(units)
            .members
            .truncate(site.declaration.members.len());
    }
    true
}

// The same partial declaration must supply both lists. An interface
// cannot take arguments even when the record has a primary constructor
// (C# 9 proposal, Records).
fn check_base_arguments(binder: &mut Binder, declaration: &TypeDecl, first_is_class: bool) -> bool {
    let Some(record) = &declaration.record else {
        return true;
    };
    let Some(span) = record.base_argument_span else {
        return true;
    };
    if !first_is_class {
        let first = interfaces::resolve_base(binder, &declaration.bases[0]);
        if binder.model().get_by_symbol(&first).is_some_and(|info| info.kind == TypeKind::Interface) {
            binder.report(Diagnostic::new(DiagnosticKind::UnexpectedBaseArguments, span));
            return false;
        }
    }
    if record.parameters.is_none() {
        binder.report(Diagnostic::new(DiagnosticKind::BaseArgumentsWithoutParameters, span));
        return false;
    }
    true
}

pub(crate) fn check_record_base(binder: &mut Binder, declaration: &TypeDecl) {
    if declaration.kind != DeclKind::Class
        || declaration.bases.is_empty()
        || binder.language_version() < LanguageVersion::CSharp8
    {
        return;
    }
    let record = declaration.record.as_ref();
    let Some((index, ty)) = interfaces::class_base(binder, declaration) else {
        check_base_arguments(binder, declaration, false);
        return;
    };
    let span = declaration.bases[index].span;
    if ty.clone().fold_builtin() == TypeSymbol::Special(SpecialType::Object) {
        check_base_arguments(binder, declaration, index == 0);
        return;
    }
    let model = binder.model();
    let Some(info) = model.get_by_symbol(&ty) else {
        return;
    };
    let base_record = record_class_shape(model, &ty, &info);
    if record.is_none() && !base_record {
        return;
    }
    // The check of the base list reports a sealed base.
    if info.is_sealed && !info.is_static_class {
        return;
    }
    if !info.is_external && is_circular_base(model, &ty) {
        return;
    }
    let valid_arguments = check_base_arguments(binder, declaration, index == 0);
    match (record, base_record) {
        (Some(_), false) => binder.report(Diagnostic::new(DiagnosticKind::RecordWithOrdinaryBase, span)),
        (None, true) => binder.report(Diagnostic::new(DiagnosticKind::OrdinaryClassWithRecordBase, span)),
        (Some(record), true) if index == 0 && valid_arguments => {
            super::sealed_printing::check_base(binder, declaration, &ty);
            binder.gate_feature(Feature::RecordInheritance, record.keyword_span)
        }
        _ => {}
    }
}
