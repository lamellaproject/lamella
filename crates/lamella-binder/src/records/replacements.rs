//! Check the written property and method that supply a record's equality contract and printer.

use crate::bind::bind_type;
use crate::declaration::accessibility_of;
use crate::program::named_symbol;
use crate::{Accessibility, Binder, Diagnostic, DiagnosticKind, SpecialType, TypeSymbol};
use lamella_syntax::ast::{Member, Modifier, ParameterModifier};
use lamella_syntax::parser::records::RecordRole;

pub(super) fn overridable(modifiers: &[Modifier]) -> bool {
    modifiers
        .iter()
        .any(|m| matches!(m, Modifier::Virtual | Modifier::Abstract | Modifier::Override))
        && !modifiers.contains(&Modifier::Sealed)
}

// The contract and printer have the same access and override requirements
// (C# 9 proposal, Records, Equality members and Printing members). The
// result type and getter are independent of those requirements.
pub(super) fn check_contract_or_printer(
    binder: &mut Binder,
    owner: &str,
    member: &Member,
    role: RecordRole,
    sealed: bool,
) {
    let (modifiers, span, name, wrong_result, missing_getter) = match (role, member) {
        (
            RecordRole::EqualityContract,
            Member::Property {
                modifiers,
                name_span,
                ty,
                getter,
                ..
            },
        ) => {
            let result = binder.canonicalize(&bind_type(ty));
            let wrong = (result != named_symbol("System", "Type")).then_some("Type");
            (modifiers, *name_span, "EqualityContract", wrong, getter.is_none())
        }
        (
            RecordRole::PrintMembers,
            Member::Method {
                modifiers,
                name_span,
                return_type,
                ..
            },
        ) => {
            let result = binder.canonicalize(&bind_type(return_type));
            let wrong = (result != TypeSymbol::Special(SpecialType::Boolean)).then_some("bool");
            (modifiers, *name_span, "PrintMembers(StringBuilder)", wrong, false)
        }
        _ => return,
    };
    let signature = || alloc::format!("{owner}.{name}").into_boxed_str();
    let base = binder
        .model()
        .get_by_symbol(&binder.current_type_as_value())
        .and_then(|info| info.base.clone())
        .filter(|ty| ty.clone().fold_builtin() != TypeSymbol::Special(SpecialType::Object));
    let private = sealed && base.is_none();
    let mut report = |kind| binder.report(Diagnostic::new(kind, span));
    let required = if private {
        Accessibility::Private
    } else {
        Accessibility::Protected
    };
    if accessibility_of(modifiers) != required {
        report(DiagnosticKind::RecordMemberAccess {
            member: signature(),
            private,
        });
    }
    if let Some(base) = base
        && !modifiers.contains(&Modifier::Override)
    {
        report(DiagnosticKind::RecordExpectedOverride {
            member: signature(),
            base: alloc::format!("{base}").into_boxed_str(),
            property: role == RecordRole::EqualityContract,
        });
    }
    if sealed && modifiers.contains(&Modifier::Protected) && !modifiers.contains(&Modifier::Override)
        && (private || role == RecordRole::EqualityContract || !modifiers.contains(&Modifier::Virtual))
    {
        report(DiagnosticKind::ProtectedMemberInSealedRecord { member: signature() });
    }
    if let Some(expected) = wrong_result {
        report(DiagnosticKind::RecordMemberReturn {
            member: signature(),
            expected,
        });
    }
    if missing_getter {
        report(DiagnosticKind::RecordContractNeedsGetter {
            property: signature(),
        });
    }
    if !sealed && !overridable(modifiers) {
        report(DiagnosticKind::RecordMemberNotOverridable { member: signature() });
    } else if modifiers.contains(&Modifier::Static) {
        report(DiagnosticKind::RecordMemberStatic { member: signature() });
    }
}

// Only a method with the positional output types reaches this check
// (C# 9 proposal, Records, Deconstruct). Format each output with its
// resolved type so aliases in different parts give the same signature.
pub(super) fn check_deconstruct(binder: &mut Binder, owner: &str, member: &Member) {
    let Member::Method {
        modifiers,
        return_type,
        parameters,
        name_span,
        ..
    } = member
    else {
        return;
    };
    if let Some(mode) = parameters.iter().find_map(|parameter| match parameter.modifier {
        Some(ParameterModifier::Ref) => Some("ref"),
        Some(ParameterModifier::In) => Some("in"),
        _ => None,
    }) {
        binder.report(Diagnostic::new(
            DiagnosticKind::OverloadDiffersOnlyByRefOut {
                type_name: owner.into(),
                member_kind: "method",
                current: mode.into(),
                previous: "out".into(),
            },
            *name_span,
        ));
        return;
    }
    let public = modifiers.contains(&Modifier::Public);
    let returns_void = binder.canonicalize(&bind_type(return_type)) == TypeSymbol::Special(SpecialType::Void);
    let is_static = modifiers.contains(&Modifier::Static);
    if public && returns_void && !is_static {
        return;
    }

    let mut signature = alloc::format!("{owner}.Deconstruct(");
    for (index, parameter) in parameters.iter().enumerate() {
        if index > 0 {
            signature.push_str(", ");
        }
        signature.push_str("out ");
        let ty = binder.canonicalize(&bind_type(&parameter.ty));
        signature.push_str(&super::record_position_type(&ty));
    }
    signature.push(')');
    let mut report = |kind| binder.report(Diagnostic::new(kind, *name_span));
    if !public {
        report(DiagnosticKind::RecordMemberNotPublic {
            member: signature.as_str().into(),
        });
    }
    if !returns_void {
        report(DiagnosticKind::RecordMemberReturn {
            member: signature.as_str().into(),
            expected: "void",
        });
    }
    if is_static {
        report(DiagnosticKind::RecordMemberStatic {
            member: signature.into_boxed_str(),
        });
    }
}
