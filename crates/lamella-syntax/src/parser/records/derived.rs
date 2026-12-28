//! Build the overrides of a record that derives from another record.

use super::{Member, Modifier, RecordRole, TypeRef, Vec};
use crate::ast::{Argument, ConstructorInitializer, ConstructorInitializerKind};
use crate::parser::{
    Box, Expr, ExprKind, PredefinedType, synth_call, synth_member, synth_parameter, synth_predefined,
    synth_return_body,
};

/// Keep the signatures in the context of the derived record, including
/// the type arguments supplied by intermediate base classes.
pub struct DerivedRecord {
    /// The direct base supplies the parameter type for the sealed Equals.
    pub base: TypeRef,
    /// A target without covariant returns needs the inherited result type.
    /// Otherwise the clone keeps the type of the record that declares it.
    pub inherited_clone_result: Option<TypeRef>,
}

impl DerivedRecord {
    // The cast selects Equals(object), which dispatches to the runtime
    // type even when the caller knows only a base record (C# 9 proposal,
    // Records, Equality members).
    pub(super) fn base_equals(&self) -> Member {
        let span = self.base.span;
        let other = Expr::new(
            ExprKind::Cast {
                target: synth_predefined(PredefinedType::Object, span),
                operand: Box::new(Expr::name(Box::from("other"), span)),
            },
            span,
        );
        let equals = synth_member(Expr::new(ExprKind::This, span), "Equals", span);
        Member::Method {
            modifiers: alloc::vec![Modifier::Public, Modifier::Sealed, Modifier::Override],
            return_type: synth_predefined(PredefinedType::Bool, span),
            name: Box::from("Equals"),
            name_span: span,
            type_parameters: Vec::new(),
            constraints: Vec::new(),
            parameters: alloc::vec![synth_parameter(self.base.clone(), "other", span)],
            is_vararg: false,
            body: Some(synth_return_body(
                synth_call(equals, alloc::vec![other], span),
                span,
            )),
            explicit_interface: None,
            attributes: Vec::new(),
            span,
        }
    }

    // The cast selects the base copy even when a different overload takes
    // the derived type (C# 9 proposal, Records, Copy and Clone members).
    fn copy_initializer(&self) -> ConstructorInitializer {
        let span = self.base.span;
        let original = Expr::new(
            ExprKind::Cast {
                target: self.base.clone(),
                operand: Box::new(Expr::name(Box::from("original"), span)),
            },
            span,
        );
        ConstructorInitializer {
            kind: ConstructorInitializerKind::Base,
            arguments: alloc::vec![Argument::positional(original)],
            span,
            call_span: span,
        }
    }

    // A sealed record still overrides its base's contract, printer and
    // clone (C# 9 proposal, Records, Equality members, Printing members
    // and Copy and Clone members).
    pub(super) fn override_member(&self, member: &mut Member, role: RecordRole) {
        match (role, member) {
            (RecordRole::Copy, Member::Constructor { initializer, .. }) => {
                *initializer = Some(self.copy_initializer());
            }
            (RecordRole::EqualityContract, Member::Property { modifiers, .. })
            | (RecordRole::PrintMembers, Member::Method { modifiers, .. }) => {
                *modifiers = alloc::vec![Modifier::Protected, Modifier::Override];
            }
            (
                RecordRole::Clone,
                Member::Method {
                    modifiers,
                    return_type,
                    ..
                },
            ) => {
                if let Some(inherited) = &self.inherited_clone_result {
                    modifiers.retain(|modifier| *modifier != Modifier::Virtual);
                    modifiers.push(Modifier::Override);
                    *return_type = inherited.clone();
                } else if !modifiers.contains(&Modifier::Abstract) && !modifiers.contains(&Modifier::Virtual) {
                    // Even a sealed leaf needs a slot for the more specific result.
                    modifiers.push(Modifier::Virtual);
                }
            }
            _ => {}
        }
    }
}
