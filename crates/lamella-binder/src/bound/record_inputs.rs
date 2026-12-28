//! Bind primary parameters in the initializer scope that sees the constructor arguments.

use super::{Binder, Diagnostic, DiagnosticKind, Span, TypeSymbol};
use crate::symbols::ParameterMode;
use alloc::vec::Vec;
use lamella_syntax::ast::{Modifier, TypeRef, TypeRefKind};

// The record supplies IEquatable<R> even when the program declares
// Equals(R) itself (C# 9 proposal, Records, Equality members). Report
// a failed match on the first record name, which can be in a different
// part from both the parameter list and the written method.
pub(super) fn record_interface_span(
    declaration: &lamella_syntax::ast::TypeDecl,
    class: &TypeSymbol,
    interface: &TypeSymbol,
    status: &super::InterfaceMemberStatus,
) -> Option<Span> {
    use super::InterfaceMemberStatus::{NotPublic, WrongReturnType};

    if let Some(record) = &declaration.record
        && matches!(status, NotPublic | WrongReturnType)
        && crate::records::interfaces::self_interface(class, interface)
    {
        let later = record.layout.as_ref().is_some_and(|layout| layout.secondary_part);
        return (!later).then_some(declaration.name_span);
    }
    Some(declaration.span)
}

impl Binder {
    pub(crate) fn record_member_accessible(
        &self,
        derived: &TypeSymbol,
        owner: &TypeSymbol,
        access: crate::symbols::Accessibility,
    ) -> bool {
        self.accessible_from(derived, owner, access)
    }

    // The type symbol loses the qualifier as written. Save the name while
    // resolving a record's base list so each alias uses its own source file.
    pub(super) fn resolve_declaration_with_record_base(&mut self, ty: &TypeRef) -> TypeSymbol {
        if !self.resolving_type_header {
            return self.resolve_type_ref(ty);
        }
        let location = self.record_base_name(ty).map(|name| (ty.span, name));
        let outer = core::mem::replace(&mut self.record_base_location, location);
        let resolved = self.resolve_type_ref(ty);
        self.record_base_location = outer;
        resolved
    }

    fn record_base_name(&self, ty: &TypeRef) -> Option<Span> {
        // In Outer<A.B>.I<C.D> the last qualified name before the final
        // type arguments is I. An earlier argument can have qualifiers too.
        let end = match &ty.kind {
            TypeRefKind::Name(parts) if parts.len() > 1 => ty.span.end,
            TypeRefKind::Generic { parts } if parts.len() > 1 => {
                parts.last()?.arguments.first().map_or(ty.span.end, |arg| arg.span.start)
            }
            _ => return None,
        };
        let current = self.current_type.as_ref()?;
        self.model.get_by_symbol(current)?.record.as_ref()?;
        let limit = self.identifier_spans.partition_point(|name| name.end <= end);
        self.identifier_spans[..limit]
            .last()
            .copied()
            .filter(|name| name.start > ty.span.start)
    }

    pub(super) fn record_access_span(&self, info: &crate::symbols::TypeInfo, span: Span) -> Span {
        if info.kind == crate::symbols::TypeKind::Interface
            && let Some((base, name)) = self.record_base_location
            && base == span
        {
            return name;
        }
        span
    }

    // The generated expressions use the record keyword as their source
    // location. Binding for diagnostics and binding for emission must agree,
    // even if a written expression in another part has the same span.
    pub(super) fn in_generated_record_body(&self, span: Span) -> bool {
        let Some(current) = &self.current_type else {
            return false;
        };
        self.type_info_of(current).is_some_and(|info| {
            info.record
                .as_ref()
                .is_some_and(|record| record.generated_at == (self.source_unit, span))
        })
    }

    // Deconstruct reads the property selected for each position. A
    // narrower getter can fail at run time, but only a written read
    // has a source location for CS0271 (C# 9 proposal, Records, Deconstruct).
    pub(super) fn generated_position_read(&self, name: &str, span: Span) -> bool {
        self.current_method.as_ref().is_some_and(|method| {
            &*method.name == "Deconstruct"
                && method.out_parameter_names.iter().any(|parameter| &**parameter == name)
        }) && self.in_generated_record_body(span)
    }

    // A clone calls the copy constructor even when the program supplies
    // one without the marker. Written calls still need the ordinary checks
    // (C# 9 proposal, Records, Copy and Clone members, and C# 11 proposal,
    // Required Members, Enforcement).
    pub(super) fn is_record_clone_creation(&self, ty: &TypeSymbol, span: Span) -> bool {
        self.in_generated_record_body(span) && self.current_type_as_value() == *ty
    }

    // The same entry checks fields, events and auto-properties. Only the
    // declaration knows whether the next initializer belongs to an instance.
    pub(crate) fn with_record_inputs(&mut self, modifiers: &[Modifier]) -> &mut Self {
        self.instance_initializer = !modifiers
            .iter()
            .any(|m| matches!(m, Modifier::Static | Modifier::Const));
        self
    }

    // The parameters shadow members only in instance initializers (C# 9
    // proposal, Records, Primary Constructor). The initializer's own scope
    // also ends the lifetime of the readonly mark on an input parameter.
    pub(super) fn declare_primary_parameters(&mut self, enclosing: &TypeSymbol) {
        if !core::mem::take(&mut self.instance_initializer) {
            return;
        }
        let Some(info) = self.model.get_by_symbol(enclosing) else {
            return;
        };
        let Some(primary) = info.record_primary() else {
            return;
        };
        let parameters: Vec<_> = primary
            .parameter_info
            .iter()
            .zip(&primary.parameters)
            .map(|(p, ty)| {
                let ty = match ty {
                    TypeSymbol::ByRef(element) => element.as_ref(),
                    _ => ty,
                };
                (p.name.clone(), ty.clone(), p.mode)
            })
            .collect();
        self.record_reads.scope = self.innermost_scope_id();
        for (name, ty, mode) in parameters {
            self.declare_local(&name, ty);
            if mode == ParameterMode::In {
                self.record_input(name);
            }
        }
    }

    // A static initializer can name a position in nameof. When it tries
    // to read one, identify the parameter in the error. A constant must
    // still pass the separate check for a constant expression.
    pub(super) fn report_unavailable_record_parameter(&mut self, member: &str, span: Span) -> bool {
        let Some(current) = &self.current_type else {
            return false;
        };
        let Some(info) = self.model.get_by_symbol(current) else {
            return false;
        };
        let Some(primary) = info.record_primary() else {
            return false;
        };
        let Some((index, (parameter, ty))) = primary
            .parameter_info
            .iter()
            .zip(&primary.parameters)
            .enumerate()
            .find(|(_, (p, _))| p.name.as_ref() == member)
        else {
            return false;
        };
        let (prefix, ty) = match (parameter.mode, ty) {
            (ParameterMode::In, TypeSymbol::ByRef(element)) => ("in ", element.as_ref()),
            _ if primary.is_params && index + 1 == primary.parameters.len() => ("params ", ty),
            _ => ("", ty),
        };
        let parameter = alloc::format!("{prefix}{} {member}", self.short_type_display(ty));
        self.report(Diagnostic::new(
            DiagnosticKind::RecordParameterUnavailable(parameter.into()),
            span,
        ));
        true
    }
}
