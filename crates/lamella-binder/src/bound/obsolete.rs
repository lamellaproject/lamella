//! Report uses of the declaration selected by binding
//! (ECMA-334 2nd ed 24.4.3, The Obsolete attribute).

use super::*;
use crate::symbols::{ObsoleteMember, ObsoleteTarget, ObsoleteUse};
use ObsoleteMember::*;

/// The signature of `method` before its own type arguments closed it.
fn open_signature<'a>(
    method: &'a MethodSymbol,
    instance: Option<&'a MethodInstantiation>,
) -> (&'a [TypeParameterSymbol], &'a [TypeSymbol]) {
    instance.map_or(
        (&method.type_parameters, &method.parameters),
        |open| (&open.type_parameters, &open.parameters),
    )
}

impl Binder {
    fn report_obsolete_use(&mut self, member: Box<str>, value: ObsoleteUse, span: Span) {
        if self.in_obsolete_type || self.obsolete_regions.iter().any(|region| {
            region.start <= span.start && span.start < region.end
        }) {
            return;
        }
        let kind = if value.error && (value.message.is_some() || self.language_version < LanguageVersion::CSharp8) {
            DiagnosticKind::ObsoleteError { member, message: value.message }
        } else if let Some(message) = value.message {
            DiagnosticKind::ObsoleteWarning { member, message }
        } else {
            DiagnosticKind::Obsolete(member)
        };
        // A second binding of the same expression can revisit the same
        // declaration. Keep the check local to diagnostics that survive
        // speculative binding.
        if !self.diagnostics.iter().rev().any(|d| d.span == span && d.kind == kind) {
            self.report(Diagnostic::new(kind, span));
        }
    }

    pub(crate) fn check_obsolete_type(&mut self, ty: &TypeSymbol, span: Span) {
        if let Some(info) = self.type_info_of(&definition_of(ty))
            && let Some((_, value)) = info.obsolete.iter().find(|(key, _)| *key == ObsoleteTarget::Type)
        {
            self.report_obsolete_use(ty.to_string().into(), value.clone(), span);
        }
    }

    // Check each written name while its type arguments still have their own spans.
    // Only a written qualifier is a separate use. A nested type reached by its
    // simple name does not name the enclosing type (ECMA-334 2nd ed 10.8,
    // Namespace and type names, and 24.4.3, The Obsolete attribute).
    pub(crate) fn check_obsolete_type_node(&mut self, node: &TypeRef, symbol: &TypeSymbol) {
        let qualified = match &node.kind {
            TypeRefKind::Name(parts) => parts.len() > 1,
            TypeRefKind::Generic { parts } => parts.len() > 1,
            _ => return,
        };
        let resolved = self.canonicalize(symbol);
        if self.type_is_accessible_here(&resolved) {
            self.check_obsolete_type(&resolved, node.span);
        }
        if qualified && self.type_info_of(&definition_of(&resolved)).is_some_and(|info| info.enclosing.is_some()) {
            let mut qualifier = node.clone();
            match &mut qualifier.kind {
                TypeRefKind::Name(parts) => { parts.pop(); }
                TypeRefKind::Generic { parts } => {
                    parts.pop();
                    if parts.iter().all(|part| part.arguments.is_empty()) {
                        qualifier.kind = TypeRefKind::Name(parts.iter().map(|part| part.name.clone()).collect());
                    }
                }
                _ => return,
            }
            self.check_obsolete_type_node(&qualifier, &bind_type(&qualifier));
        }
    }

    // Overloads such as M(T) and M(int) have the same parameters in Box<int>, but
    // a call can tell them apart by their access, a parameter name, a parameter
    // array or a default value. Of those that the call can select, the one with the
    // more specific open signature is better (ECMA-334 4th ed 14.4.2.2, Better
    // function member). Substitution preserves the order of the declarations.
    fn obsolete_overload_index(
        &self,
        owner: &TypeSymbol,
        info: &TypeInfo,
        method: &MethodSymbol,
        instance: Option<&MethodInstantiation>,
        can_select: &dyn Fn(&Self, &MethodSymbol) -> bool,
    ) -> Option<usize> {
        let (slots, parameters) = open_signature(method, instance);
        if !matches!(owner, TypeSymbol::Instantiation { .. }) {
            return info.declared_method_index(&method.name, slots.len(), parameters);
        }
        let constructor = &*method.name == ".ctor";
        let declared = if constructor { &info.constructors } else { &info.methods };
        let modes: Vec<_> = method.signature_parameter_modes().collect();
        let mut matches: Vec<_> = (0..declared.len()).filter(|&index| {
            declared[index].is_static == method.is_static && Self::method_matches_signature(
                &declared[index], &method.name, parameters, &modes, slots,
            )
        }).collect();
        if matches.len() > 1 {
            matches.retain(|&index| {
                let closed = instance.and_then(|i| declared[index].instantiate(&i.arguments));
                self.is_accessible(owner, declared[index].accessibility)
                    && can_select(self, closed.as_ref().unwrap_or(&declared[index]))
            });
        }
        if let [index] = matches[..] {
            return Some(index);
        }
        let open = self.type_info_of(&definition_of(owner))?;
        let open = if constructor { &open.constructors } else { &open.methods };
        matches.iter().copied().find(|&index| {
            matches.iter().all(|&other| index == other || more_specific(
                &open[index].parameters, &open[other].parameters,
            ))
        })
    }

    // A virtual call uses the declaration that introduces the slot
    // (ECMA-334 2nd ed 17.5.4, Override methods). A new method starts
    // a separate slot even if it has the same signature.
    fn obsolete_method(
        &self,
        owner: &TypeSymbol,
        method: &MethodSymbol,
        instance: Option<&MethodInstantiation>,
        can_select: &dyn Fn(&Self, &MethodSymbol) -> bool,
    ) -> Option<(TypeSymbol, ObsoleteUse)> {
        if !method.is_override {
            let info = self.type_info_of(owner)?;
            if info.obsolete.is_empty() {
                return None;
            }
            let index = self.obsolete_overload_index(owner, &info, method, instance, can_select)?;
            let key = if &*method.name == ".ctor" {
                ObsoleteTarget::Constructor(index)
            } else {
                ObsoleteTarget::Method(index)
            };
            let (_, value) = info.obsolete.iter().find(|(target, _)| *target == key)?;
            return Some((owner.clone(), value.clone()));
        }
        let (slots, parameters) = open_signature(method, instance);
        let modes: Vec<_> = method.signature_parameter_modes().collect();
        for (declaring, info) in self.model.base_class_chain(owner).resolved() {
            let Some(index) = info.methods.iter().position(|candidate| {
                !candidate.is_override && Self::method_matches_signature(
                    candidate, &method.name, parameters, &modes, slots,
                )
            }) else {
                continue;
            };
            let key = ObsoleteTarget::Method(index);
            let (_, value) = info.obsolete.iter().find(|(target, _)| *target == key)?;
            return Some((declaring, value.clone()));
        }
        None
    }

    /// Reports the use of `method`, which a call selects at `span`. `can_select` answers for
    /// another overload with the same parameter types whether the same call can select it.
    pub(super) fn check_obsolete_call(
        &mut self,
        owner: &TypeSymbol,
        method: &MethodSymbol,
        instance: Option<&MethodInstantiation>,
        span: Span,
        can_select: &dyn Fn(&Self, &MethodSymbol) -> bool,
    ) {
        let Some((declaring, value)) = self.obsolete_method(owner, method, instance, can_select) else {
            return;
        };
        let name = if &*method.name == ".ctor" {
            simple_type_name(&declaring)
        } else if let Some(instance) = instance {
            let arguments = instance.arguments.iter().map(ToString::to_string)
                .collect::<Vec<_>>().join(", ");
            format!("{}<{arguments}>", method.name)
        } else {
            method.name.to_string()
        };
        let member = qualified_method_with_modes(&declaring, &name, method);
        self.report_obsolete_use(member, value, span);
    }

    // Overriding properties and events keep the original declaration
    // (ECMA-334 2nd ed 17.6.3 and 17.7.4, Virtual, sealed, override, and
    // abstract accessors).
    fn obsolete_slot_declaration(
        &self, owner: &TypeSymbol, name: &str, kind: ObsoleteMember,
    ) -> Option<(TypeSymbol, ObsoleteUse)> {
        for (declaring, info) in self.model.base_class_chain(owner).resolved() {
            let overrides = match kind {
                Field => Some(false),
                Property | Getter | Setter => info.find_property(name).map(|p| p.is_override),
                Event | Adder | Remover => info.find_event(name).map(|e| e.is_override),
            };
            if overrides != Some(false) {
                continue;
            }
            let (_, value) = info.obsolete.iter().find(|(key, _)| {
                matches!(key, ObsoleteTarget::Named(k, n) if *k == kind && &**n == name)
            })?;
            return Some((declaring, value.clone()));
        }
        None
    }

    fn check_obsolete_named_use(
        &mut self, owner: &TypeSymbol, name: &str, kind: ObsoleteMember, span: Span,
    ) {
        let Some((declaring, value)) = self.obsolete_slot_declaration(owner, name, kind) else {
            return;
        };
        let suffix = match kind {
            Getter => ".get",
            Setter => ".set",
            Adder => ".add",
            Remover => ".remove",
            Field | Property | Event => "",
        };
        self.report_obsolete_use(format!("{declaring}.{name}{suffix}").into(), value, span);
    }

    pub(super) fn check_obsolete_member_use(&mut self, bound: &BoundExpr, expr: &Expr) {
        let span = expr.span;
        let place = match &bound.kind {
            BoundExprKind::Dereference { operand } => operand.as_ref(),
            _ => bound,
        };
        match &place.kind {
            BoundExprKind::TypeReference(ty) if self.type_is_accessible_here(ty) => {
                if self.language_version >= LanguageVersion::CSharp8
                    && let ExprKind::Name { name, .. } = &expr.kind
                    && self.visible_alias(name).is_some()
                {
                    return;
                }
                self.check_obsolete_type(ty, span);
            }
            BoundExprKind::FieldAccess { field: Some(field), .. } => {
                self.check_obsolete_field_use(field, span);
            }
            BoundExprKind::PropertyAccess { declaring_type, name, .. } => {
                self.check_obsolete_named_use(declaring_type, name, Property, span);
            }
            _ => {}
        }
    }

    // A field-like event can also be read or invoked as a field
    // (ECMA-334 2nd ed 17.7.1, Field-like events). An instance subscription
    // uses the accessor from C# 5 (ECMA-334 5th ed 12.7.5, Member access).
    fn check_obsolete_field_use(&mut self, field: &FieldReference, span: Span) {
        let owner = &field.declaring_type;
        let event = self.type_info_of(owner).is_some_and(|info| info.find_event(&field.name).is_some());
        if event && let Some((target, operator)) = self.subscription_target
            && target == span
            && (self.language_version >= LanguageVersion::CSharp8
                || (!field.is_static && self.language_version >= LanguageVersion::CSharp5))
        {
            let accessor = if operator == AssignmentOperator::Add { Adder } else { Remover };
            self.check_obsolete_named_use(owner, &field.name, Event, span);
            self.check_obsolete_named_use(owner, &field.name, accessor, span);
            return;
        }
        self.check_obsolete_named_use(owner, &field.name, Field, span);
        if event && self.language_version < LanguageVersion::CSharp8 {
            self.check_obsolete_named_use(owner, &field.name, Event, span);
        }
    }

    pub(super) fn check_obsolete_property_accessor(
        &mut self, owner: &TypeSymbol, name: &str, getter: bool, span: Span,
    ) {
        self.check_obsolete_named_use(owner, name, if getter { Getter } else { Setter }, span);
    }

    pub(super) fn check_obsolete_subscription(&mut self, bound: &BoundExpr, span: Span) {
        let BoundExprKind::Call { method: Some(method), .. } = &bound.kind else {
            return;
        };
        let (name, accessor) = if let Some(name) = method.name.strip_prefix("add_") {
            (name, Adder)
        } else if let Some(name) = method.name.strip_prefix("remove_") {
            (name, Remover)
        } else {
            return;
        };
        self.check_obsolete_named_use(&method.declaring_type, name, Event, span);
        self.check_obsolete_named_use(&method.declaring_type, name, accessor, span);
    }

    // The attribute class, its constructor, the named members and the
    // argument expressions can each use obsolete declarations (ECMA-334
    // 2nd ed 24.3.1, Compilation of an attribute). Keep those diagnostics
    // when checking a target whose arguments are otherwise bound quietly.
    pub(crate) fn bind_attribute_with_obsolete_uses(
        &mut self,
        enclosing: Option<&TypeSymbol>,
        attribute: &lamella_syntax::ast::Attribute,
    ) -> Option<BoundAttribute> {
        let (bound, uses) = self.in_attribute_scope(enclosing, |binder| {
            let start = binder.diagnostics.len();
            let bound = binder.bind_attribute_in_scope(attribute);
            let uses = binder.diagnostics.drain(start..).filter(|d| matches!(d.kind,
                DiagnosticKind::Obsolete(_) | DiagnosticKind::ObsoleteWarning { .. }
                    | DiagnosticKind::ObsoleteError { .. }
            )).collect::<Vec<_>>();
            (bound, uses)
        });
        self.diagnostics.extend(uses);
        bound
    }

    pub(crate) fn check_obsolete_attribute_argument(
        &mut self, owner: &TypeSymbol, name: &str, field: bool, span: Span,
    ) {
        if field {
            self.check_obsolete_named_use(owner, name, Field, span);
        } else {
            self.check_obsolete_named_use(owner, name, Property, span);
            self.check_obsolete_named_use(owner, name, Setter, span);
        }
    }
}
