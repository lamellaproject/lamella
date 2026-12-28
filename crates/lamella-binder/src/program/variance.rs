//! Check the input and output positions in interface and delegate declarations
//! (C# 4.0 spec 13.1.3.1, Variance safety).

use super::*;
use crate::symbols::{Variance, definition_symbol};
use lamella_syntax::ast::VarianceAnnotation;

/// A nested type's arguments start with the enclosing parameters.
/// Keep the same order for conversion, inference and emission.
pub(crate) fn declared_variance(parameters: &[TypeParameter], enclosing: usize) -> Vec<Variance> {
    let mut slots = alloc::vec![Variance::Invariant; enclosing];
    slots.extend(parameters.iter().map(|parameter| match parameter.variance {
        Some(VarianceAnnotation::In(_)) => Variance::Contravariant,
        Some(VarianceAnnotation::Out(_)) => Variance::Covariant,
        None => Variance::Invariant,
    }));
    slots
}

pub(crate) fn interface_variance(declaration: &TypeDecl, enclosing: usize) -> Vec<Variance> {
    if declaration.kind == TypeKind::Interface {
        declared_variance(&declaration.type_parameters, enclosing)
    } else {
        Vec::new()
    }
}

#[derive(Clone, Copy)]
enum VariancePosition {
    Input,
    Output,
    Both,
}

use VariancePosition::{Both, Input, Output};

impl VariancePosition {
    fn compose(self, slot: Variance) -> Self {
        match (self, slot) {
            (_, Variance::Invariant) | (Both, _) => Both,
            (_, Variance::Covariant) => self,
            (Input, Variance::Contravariant) => Output,
            (Output, Variance::Contravariant) => Input,
        }
    }

    fn permits(self, parameter: Variance) -> bool {
        matches!(
            (self, parameter),
            (_, Variance::Invariant)
                | (Input, Variance::Contravariant)
                | (Output, Variance::Covariant)
        )
    }
}

struct Signature {
    parameters: Vec<TypeParameterSymbol>,
    directions: Vec<Variance>,
    version: LanguageVersion,
    static_member: bool,
}

impl Signature {
    fn of(binder: &Binder, owner: &TypeSymbol) -> Option<Self> {
        let info = binder.model().get_by_symbol(owner)?;
        if info
            .type_parameter_variance
            .iter()
            .all(|v| *v == Variance::Invariant)
        {
            return None;
        }
        // A diagnostic refers to the parameters written on this declaration.
        let own = crate::symbols::mangled_arity(&info.name);
        let start = info.type_parameters.len().checked_sub(own)?;
        Some(Self {
            parameters: info.type_parameters[start..].to_vec(),
            directions: info.type_parameter_variance.get(start..)?.to_vec(),
            version: binder.language_version(),
            static_member: false,
        })
    }

    // Walk only the types in this signature. A reference to the enclosing
    // interface supplies another set of positions, even when the interface
    // recursively names itself. Its members never enter this walk.
    fn violation(
        &self,
        model: &Model,
        ty: &TypeSymbol,
        position: VariancePosition,
    ) -> Option<(usize, VariancePosition)> {
        match ty {
            TypeSymbol::Parameter(parameter) => {
                let slot = self
                    .parameters
                    .iter()
                    .position(|p| p == parameter.as_ref())?;
                (!position.permits(*self.directions.get(slot)?)).then_some((slot, position))
            }
            TypeSymbol::Array { element, .. } => self.violation(model, element, position),
            // The CLI has no variance through a reference and loads no type
            // that asks for it (ECMA-335 3rd ed II.9.7, Validity of member
            // signatures).
            TypeSymbol::ByRef(inner) => self.violation(model, inner, Both),
            TypeSymbol::Instantiation {
                definition,
                arguments,
            } => {
                let symbol = definition_symbol(definition, arguments.len());
                let info = model.get_by_symbol(&symbol);
                let slots = match &info {
                    Some(info) => info.type_parameter_variance.as_slice(),
                    // The binder also represents tuple and nullable value syntax
                    // as constructions when the library omits their definitions.
                    None if matches!(&**definition, [ns, name] if &**ns == "System"
                        && matches!(&**name, "ValueTuple" | "Nullable")) =>
                    {
                        &[]
                    }
                    None => return None,
                };
                arguments.iter().enumerate().find_map(|(i, argument)| {
                    let variance = slots.get(i).copied().unwrap_or(Variance::Invariant);
                    self.violation(model, argument, position.compose(variance))
                })
            }
            _ => None,
        }
    }

    fn report(
        &self,
        binder: &mut Binder,
        member: &str,
        at: Span,
        slot: usize,
        position: VariancePosition,
    ) {
        let name = &self.parameters[slot].name;
        let required = match position {
            Input => "contravariantly",
            Output => "covariantly",
            Both => "invariantly",
        };
        let declared = match self.directions[slot] {
            Variance::Covariant => "covariant",
            Variance::Contravariant => "contravariant",
            Variance::Invariant => return,
        };
        let condition = if self.static_member {
            " unless language version '9.0' or greater is used"
        } else {
            ""
        };
        let reason = alloc::format!(
            "The type parameter '{name}' must be {required} valid on '{member}'{condition}. '{name}' is {declared}."
        ).into_boxed_str();
        let kind = if self.static_member {
            DiagnosticKind::StaticMemberVariance(reason)
        } else {
            DiagnosticKind::InvalidVariance(reason)
        };
        binder.report(Diagnostic::new(kind, at));
    }

    fn check_type(
        &self,
        binder: &mut Binder,
        member: &str,
        ty: &TypeRef,
        position: VariancePosition,
        at: Span,
    ) {
        let resolved = binder.canonicalize(&bind_type(ty));
        if let Some((slot, required)) = self.violation(binder.model(), &resolved, position) {
            self.report(binder, member, at, slot, required);
        }
    }

    fn check_constraints(
        &self,
        binder: &mut Binder,
        member: &str,
        parameters: &[TypeParameter],
        clauses: &[TypeParameterConstraintClause],
    ) {
        for clause in clauses {
            let Some(parameter) = parameters.iter().find(|p| p.name == clause.parameter) else {
                continue;
            };
            for constraint in &clause.constraints {
                if let SyntaxConstraint::Type(ty) = constraint {
                    self.check_type(binder, member, ty, Input, parameter.span);
                }
            }
        }
    }

    fn check_parameters(
        &self,
        binder: &mut Binder,
        member: &str,
        parameters: &[Parameter],
    ) {
        for parameter in parameters {
            // C# 4.0 spec 13.2.1, Interface methods, asks a parameter for input
            // safety alone, and ECMA-334 7th ed 18.4.2, Interface methods, adds
            // output safety for output and reference parameters. The CLI has the
            // rule for every parameter that is a reference.
            let position = match parameter.modifier {
                Some(ParameterModifier::Ref | ParameterModifier::Out | ParameterModifier::In) => Both,
                _ => Input,
            };
            self.check_type(binder, member, &parameter.ty, position, parameter.ty.span);
        }
    }

    fn check_member(&mut self, binder: &mut Binder, owner: &str, member: &Member) {
        let modifiers = match member {
            Member::Event { modifiers, .. } | Member::ConversionOperator { modifiers, .. } => {
                modifiers
            }
            _ => member_modifiers(member).unwrap_or_default(),
        };
        // The exception applies only to nonvirtual, nonabstract static members
        // (C# 9 proposal, Variance Safety for static interface members, and
        // C# 11 proposal, Static abstract members in interfaces).
        self.static_member = modifiers.contains(&Modifier::Static)
            && !modifiers.contains(&Modifier::Abstract)
            && !modifiers.contains(&Modifier::Virtual);
        if self.static_member && self.version >= LanguageVersion::CSharp9 {
            return;
        }
        match member {
            Member::Method {
                name,
                parameters,
                type_parameters,
                constraints,
                return_type,
                ..
            } => {
                let signature = diagnostic_method_signature(
                    binder,
                    owner,
                    name,
                    type_parameters,
                    constraints,
                    parameters,
                );
                let entered = binder.enter_type_parameters(type_parameters, constraints);
                self.check_type(binder, &signature, return_type, Output, return_type.span);
                self.check_parameters(binder, &signature, parameters);
                self.check_constraints(binder, &signature, type_parameters, constraints);
                binder.exit_type_parameters(entered);
            }
            Member::Property {
                ty, getter, setter, ..
            }
            | Member::Indexer {
                ty, getter, setter, ..
            } => {
                let signature = match member {
                    Member::Property { name, .. } => alloc::format!("{owner}.{name}"),
                    Member::Indexer { parameters, .. } => {
                        let signature = alloc::format!(
                            "{owner}.this[{}]",
                            diagnostic_parameter_list(binder, parameters)
                        );
                        self.check_parameters(binder, &signature, parameters);
                        signature
                    }
                    _ => unreachable!(),
                };
                // The accessors determine which directions the value must support
                // (C# 4.0 spec 13.2.2, Interface properties, and 13.2.4, Interface indexers).
                let position = match (getter.is_some(), setter.is_some()) {
                    (true, true) => Both,
                    (true, false) => Output,
                    (false, true) => Input,
                    _ => return,
                };
                self.check_type(binder, &signature, ty, position, ty.span);
            }
            Member::EventField {
                ty, declarators, ..
            } => {
                for event in declarators {
                    self.check_event(binder, owner, &event.name, ty, event.name_span);
                }
            }
            Member::Event {
                ty,
                name,
                name_span,
                ..
            } => {
                self.check_event(binder, owner, name, ty, *name_span);
            }
            Member::Operator {
                return_type,
                parameters,
                operator,
                ..
            } => {
                let name = alloc::format!("operator {}", operator_source_symbol(*operator));
                let signature =
                    diagnostic_method_signature(binder, owner, &name, &[], &[], parameters);
                self.check_type(binder, &signature, return_type, Output, return_type.span);
                self.check_parameters(binder, &signature, parameters);
            }
            Member::ConversionOperator {
                target, parameters, ..
            } => {
                let name = alloc::format!("operator {}", bind_type(target));
                let signature =
                    diagnostic_method_signature(binder, owner, &name, &[], &[], parameters);
                self.check_type(binder, &signature, target, Output, target.span);
                self.check_parameters(binder, &signature, parameters);
            }
            _ => {}
        }
    }

    // The event type must be input-safe (C# 4.0 spec 13.2.3, Interface events).
    fn check_event(&self, binder: &mut Binder, owner: &str, name: &str, ty: &TypeRef, at: Span) {
        self.check_type(binder, &alloc::format!("{owner}.{name}"), ty, Input, at);
    }
}

pub(super) fn check_interface_variance(
    binder: &mut Binder,
    owner: &TypeSymbol,
    declaration: &TypeDecl,
) {
    if declaration.kind != TypeKind::Interface || declaration.type_parameters.is_empty() {
        return;
    }
    let Some(mut check) = Signature::of(binder, owner) else {
        return;
    };
    // Every base must be output-safe (C# 4.0 spec 13.1.4, Base interfaces).
    binder.in_type_header(owner, |binder| {
        for base in &declaration.bases {
            let resolved = binder.canonicalize(&bind_type(base));
            if let Some((slot, position)) = check.violation(binder.model(), &resolved, Output)
                && let Some(parameter) = declaration.type_parameters.get(slot)
            {
                let name = binder.short_type_display(&resolved);
                check.report(binder, &name, parameter.span, slot, position);
            }
        }
    });
    let name = binder.short_type_display(&binder.current_type_as_value());
    for member in &declaration.members {
        check.check_member(binder, &name, member);
    }
}

pub(super) fn check_delegate_variance(
    binder: &mut Binder,
    owner: &TypeSymbol,
    declaration: &DelegateDecl,
    name: &str,
) {
    let Some(check) = Signature::of(binder, owner) else {
        return;
    };
    let signature =
        diagnostic_method_signature(binder, name, "Invoke", &[], &[], &declaration.parameters);
    check.check_type(
        binder,
        &signature,
        &declaration.return_type,
        Output,
        declaration.return_type.span,
    );
    check.check_parameters(binder, &signature, &declaration.parameters);
    // ECMA-334 6th ed 19.2, Delegate declarations, makes the input
    // requirement for constraints explicit.
    if check.version < LanguageVersion::CSharp8 {
        check.check_constraints(
            binder,
            &signature,
            &declaration.type_parameters,
            &declaration.constraints,
        );
    }
}
