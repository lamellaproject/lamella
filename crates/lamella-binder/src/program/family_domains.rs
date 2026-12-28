//! Compare signatures that involve private protected access with the
//! family of each type they expose (ECMA-334 7th ed 7.5.3, Accessibility
//! domains, and 7.5.5, Accessibility constraints).

use super::*;
use SignaturePosition as Position;

fn signature_has_family(model: &Model, ty: &TypeSymbol) -> bool {
    match ty {
        TypeSymbol::Special(_) | TypeSymbol::Parameter(_) | TypeSymbol::Error => false,
        TypeSymbol::Array { element, .. }
        | TypeSymbol::Pointer(element)
        | TypeSymbol::ByRef(element) => signature_has_family(model, element),
        TypeSymbol::Instantiation { definition, arguments } => {
            let generic = crate::symbols::definition_symbol(definition, arguments.len());
            signature_has_family(model, &generic)
                || arguments.iter().any(|arg| signature_has_family(model, arg))
        }
        TypeSymbol::Named(_) => {
            let Some(info) = model.get_by_symbol(ty) else { return false };
            let mut current = &*info;
            loop {
                if current.accessibility == Accessibility::PrivateProtected || current.is_private_protected {
                    return true;
                }
                let Some(parent) = current.enclosing.as_deref() else { return false };
                let (namespace, name) = parent.rsplit_once('.').unwrap_or(("", parent));
                let Some(outer) = model.get(namespace, name) else { return false };
                current = outer;
            }
        }
    }
}

// A nested class can have subclasses outside its parent's family. A
// single mask for both families loses that distinction. Keep the owner
// of the signature and let each exposed type supply its own family.
// Return None when the ordinary comparison applies to the whole signature.
fn family_errors(
    binder: &mut Binder,
    domain: ConstraintDomain<'_>,
    result: Option<(&TypeRef, Position)>,
    parameters: &[Parameter],
    parameter_position: Position,
    resolve: impl Fn(&mut Binder, &TypeRef) -> TypeSymbol,
) -> Option<Vec<(Position, TypeSymbol)>> {
    let types = result.into_iter().chain(parameters.iter().map(|p| (&p.ty, parameter_position)));
    if domain.member_mask != access_mask(Accessibility::PrivateProtected)
        && !signature_has_family(binder.model(), domain.owner)
        && !types.clone().any(|(ty, _)| {
            let symbol = resolve(binder, ty);
            signature_has_family(binder.model(), &symbol)
        })
    {
        return None;
    }
    let mut errors = Vec::new();
    for (ty, position) in types {
        let symbol = resolve(binder, ty);
        if !domain.can_expose(binder.model(), &symbol) {
            errors.push((position, symbol));
        }
    }
    Some(errors)
}

fn report_exposure(
    binder: &mut Binder,
    position: Position,
    ty: &TypeSymbol,
    member: Box<str>,
    span: Span,
) {
    binder.report(Diagnostic::new(
        DiagnosticKind::InconsistentAccessibility {
            position,
            type_name: ty.to_string().into(),
            member,
        },
        span,
    ));
}

pub(super) fn check_family_signature(
    binder: &mut Binder,
    owner: &TypeSymbol,
    declaration: &TypeDecl,
    member: &Member,
    access: Accessibility,
) -> bool {
    let (result, parameters, parameter_position): (_, &[Parameter], _) = match member {
        Member::Method { return_type, parameters, .. } => {
            (Some((return_type, Position::ReturnType)), parameters, Position::ParameterType)
        }
        Member::Constructor { parameters, .. } => (None, parameters, Position::ParameterType),
        Member::Indexer { ty, parameters, .. } => {
            (Some((ty, Position::IndexerType)), parameters, Position::IndexerParameterType)
        }
        Member::Operator { return_type: ty, parameters, .. }
        | Member::ConversionOperator { target: ty, parameters, .. } => {
            (Some((ty, Position::OperatorReturnType)), parameters, Position::OperatorParameterType)
        }
        Member::Field { ty, .. } => (Some((ty, Position::FieldType)), &[], Position::ParameterType),
        Member::Property { ty, .. } => (Some((ty, Position::PropertyType)), &[], Position::ParameterType),
        Member::Event { ty, .. } | Member::EventField { ty, .. } => {
            (Some((ty, Position::EventType)), &[], Position::ParameterType)
        }
        _ => return false,
    };
    let domain = ConstraintDomain { quoted: &declaration.name, owner, member_mask: access_mask(access) };
    let Some(errors) = family_errors(binder, domain, result, parameters, parameter_position,
        |binder, ty| binder.canonicalize(&bind_type(ty))) else { return false };
    let container = &declaration.name;
    for (position, ty) in errors {
        let (signature, span) = match member {
            Member::Method { name, name_span, .. } | Member::Constructor { name, name_span, .. } => {
                (method_signature(container, name, parameters), *name_span)
            }
            Member::Field { declarators, .. } | Member::EventField { declarators, .. } => {
                for variable in declarators {
                    let name = alloc::format!("{container}.{}", variable.name);
                    report_exposure(binder, position, &ty, name.into(), variable.name_span);
                }
                continue;
            }
            Member::Property { name, name_span, .. } | Member::Event { name, name_span, .. } => {
                (alloc::format!("{container}.{name}").into(), *name_span)
            }
            Member::Indexer { name_span, .. } => {
                let name = alloc::format!("{container}.this[{}]", parameter_type_list(parameters));
                (name.into(), *name_span)
            }
            Member::Operator { operator, operator_span, .. } => {
                let op = operator_source_symbol(*operator);
                let name = alloc::format!("{container}.operator {op}({})", parameter_type_list(parameters));
                (name.into(), *operator_span)
            }
            Member::ConversionOperator { direction, target, .. } => {
                let keyword = match direction {
                    ConversionDirection::Implicit => "implicit",
                    ConversionDirection::Explicit => "explicit",
                };
                let target_ty = binder.canonicalize(&bind_type(target));
                let name = alloc::format!("{container}.{keyword} operator {target_ty}({})", parameter_type_list(parameters));
                (name.into(), target.span)
            }
            _ => unreachable!(),
        };
        report_exposure(binder, position, &ty, signature, span);
    }
    true
}

pub(super) fn family_delegate_mask(
    binder: &mut Binder,
    owner: &TypeSymbol,
    declaration: &DelegateDecl,
    resolve: impl Fn(&mut Binder, &TypeRef) -> TypeSymbol,
    ordinary_mask: u8,
) -> u8 {
    let domain = ConstraintDomain { quoted: &declaration.name, owner, member_mask: ACCESS_FULL };
    let Some(errors) = family_errors(
        binder,
        domain,
        Some((&declaration.return_type, Position::DelegateReturnType)),
        &declaration.parameters,
        Position::DelegateParameterType,
        resolve,
    ) else { return ordinary_mask };
    for (position, ty) in errors {
        report_exposure(binder, position, &ty, declaration.name.clone(), declaration.name_span);
    }
    // A zero mask leaves no further checks for the delegate's ordinary comparison.
    0
}

/// A caller who can see the type must be able to set each required
/// member (C# 11 proposal, Required Members, Accessibility). A restriction
/// on a getter leaves the setter's accessibility unchanged.
pub(super) fn required_family_member(
    binder: &mut Binder,
    member: &Member,
    access: Accessibility,
    container: &str,
) -> bool {
    let restricted = access == Accessibility::PrivateProtected;
    let mut report = |name: &str, span: Span| {
        binder.report(Diagnostic::new(
            DiagnosticKind::RequiredMemberLessVisible {
                member: alloc::format!("{container}.{name}").into(),
                containing_type: container.into(),
            },
            span,
        ));
    };
    match member {
        Member::Field { declarators, .. } if restricted => {
            for field in declarators {
                report(&field.name, field.name_span);
            }
        }
        Member::Property { name, name_span, setter, .. } => match setter {
            Some(set) if restricted || accessibility_of(&set.modifiers) == Accessibility::PrivateProtected => {
                report(name, *name_span);
            }
            None if restricted => {
                binder.report(Diagnostic::new(
                    DiagnosticKind::RequiredMemberMustBeSettable {
                        member: alloc::format!("{container}.{name}").into(),
                    },
                    *name_span,
                ));
            }
            _ => return false,
        },
        _ => return false,
    }
    true
}
