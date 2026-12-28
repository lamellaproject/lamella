//! Check the accessors of properties and indexers that return variables
//! (ECMA-334 7th ed 15.7.3, Accessors, and 15.9, Indexers).

use super::{Binder, BoundExpr, BoundExprKind, TypeSymbol, address_place_syntax, is_lvalue};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::local_function::{LocalFunctionId, LocalFunctionSymbol};
use crate::program::parameter_type_list;
use alloc::{boxed::Box, vec::Vec};
use lamella_syntax::ast::{
    Accessor, Expr, ExprKind, Member, Modifier, RefPosition, Stmt, TypeDecl, TypeKind, TypeRef, TypeRefKind,
    explicit_interface_member_name,
};

/// Local functions follow the method declaration rules for reference
/// results (ECMA-334 7th ed 13.6.4, Local function declarations, and
/// 15.6.1, General). The symbol supplies this distinction to method groups
/// even before we bind the local function's body.
pub(crate) fn local_return_modifiers(result: &TypeRef) -> Vec<TypeSymbol> {
    if matches!(result.kind, TypeRefKind::ByRef { is_readonly: true, .. }) {
        alloc::vec![super::type_symbol_in("System.Runtime.InteropServices", "InAttribute")]
    } else {
        Vec::new()
    }
}

impl Binder {
    pub(super) fn readonly_local_result(&self, method: &super::MethodReference) -> Option<&LocalFunctionSymbol> {
        let id = LocalFunctionId::of(method)?;
        self.local_functions.iter().find(|f| f.id == id && !f.method.return_required_modifiers.is_empty())
    }

    pub(super) fn local_result_source(&self, root: &BoundExpr) -> Option<Box<str>> {
        let BoundExprKind::Dereference { operand } = result_kind(&root.kind) else { return None };
        let BoundExprKind::Call { method: Some(method), .. } = result_kind(&operand.kind) else { return None };
        Some(self.readonly_local_result(method)?.name.clone())
    }
}

pub(crate) fn reference_accessor(member: &Member) -> bool {
    matches!(member,
        Member::Property { ty, .. } | Member::Indexer { ty, .. }
            if matches!(ty.kind, TypeRefKind::ByRef { .. })
    )
}

// A rejected setter has no implicit value parameter to bind in its body.
pub(crate) fn writable_accessor_body<'a>(ty: &TypeRef, setter: Option<&'a Accessor>) -> Option<&'a Stmt> {
    if matches!(ty.kind, TypeRefKind::ByRef { .. }) {
        return None;
    }
    setter?.body.as_ref()
}

impl Binder {
    pub(crate) fn check_reference_accessors(&mut self, declaration: &TypeDecl, member: &Member) {
        if !reference_accessor(member) {
            return;
        }
        let (modifiers, getter, setter, name) = match member {
            Member::Property { modifiers, getter, setter, name_span, .. }
            | Member::Indexer { modifiers, getter, setter, name_span, .. } =>
                (modifiers, getter, setter, *name_span),
            _ => return,
        };

        // An interface signature can end in a semicolon. Its implementation
        // in a class or struct supplies the body (ECMA-334 7th ed 18.4.3,
        // Interface properties, and 18.4.5, Interface indexers).
        if declaration.kind != TypeKind::Interface
            && !modifiers.iter().any(|m| matches!(m, Modifier::Abstract | Modifier::Extern))
        {
            for (suffix, accessor) in [("get", getter), ("set", setter)] {
                let Some(accessor) = accessor else { continue };
                if accessor.body.is_some() {
                    continue;
                }
                let Member::Indexer { parameters, explicit_interface, .. } = member else {
                    self.report(Diagnostic::new(DiagnosticKind::AutoPropertyReturnsByRef, name));
                    break;
                };
                let indexer = match explicit_interface {
                    Some(interface) => explicit_interface_member_name(interface, "this"),
                    None => "this".into(),
                };
                let indices = parameter_type_list(parameters);
                let method = alloc::format!("{}.{indexer}[{indices}].{suffix}", declaration.name);
                self.report(Diagnostic::new(
                    DiagnosticKind::MethodMustHaveBody { method: method.into() },
                    accessor.keyword_span,
                ));
            }
        }

        // An init accessor takes the place of set (C# 9 proposal, Init Only Setters).
        if getter.is_none() {
            self.report(Diagnostic::new(DiagnosticKind::RefPropertyRequiresGetter, name));
        } else if let Some(set) = setter {
            self.report(Diagnostic::new(DiagnosticKind::RefPropertyHasSetter, set.keyword_span));
        }
    }
}

// A sequence evaluates named arguments in source order before the call.
fn result_kind(mut kind: &BoundExprKind) -> &BoundExprKind {
    while let BoundExprKind::Sequence { value, .. } = kind {
        kind = &value.kind;
    }
    kind
}

/// A call can return a variable (ECMA-334 7th ed 12.8.9.1, General).
/// The caller checks the written syntax because a getter also binds to a call.
pub(crate) fn reference_invocation(kind: &BoundExprKind) -> bool {
    let BoundExprKind::Dereference { operand } = result_kind(kind) else { return false };
    matches!(operand.ty, TypeSymbol::ByRef(_))
        && matches!(result_kind(&operand.kind), BoundExprKind::Call { .. })
}

/// An expression statement discards the result (ECMA-334 7th ed 13.7,
/// Expression statements). Keep the call and discard its address without
/// reading the variable at that address.
pub(super) fn discard_reference_call(expr: BoundExpr) -> BoundExpr {
    if !reference_invocation(&expr.kind) {
        return expr;
    }
    match expr.kind {
        BoundExprKind::Dereference { operand } => *operand,
        BoundExprKind::Sequence { spilled, value } => {
            Binder::spilling(discard_reference_call(*value), spilled)
        }
        _ => expr,
    }
}

/// Overflow checking preserves the operand's classification (ECMA-334
/// 2nd ed 14.5.12, The checked and unchecked operators). Once the binder
/// has bound the receiver and indices in context, keep the variable
/// visible to its caller.
pub(super) fn transparent_place_or_group(inner: &BoundExpr) -> bool {
    is_lvalue(inner) || matches!(inner.kind, BoundExprKind::This | BoundExprKind::MethodGroup { .. })
}

/// Bind a call, conditional reference or reference assignment as a whole.
/// Rewriting the receiver and indices alone would lose the overflow setting
/// for the arguments, condition or source of the address.
pub(super) fn bind_whole_place(enclosed: &Expr) -> bool {
    match &address_place_syntax(enclosed).kind {
        ExprKind::Invocation { .. } => true,
        ExprKind::Conditional { when_true, when_false, .. } => {
            Binder::reference_arms(when_true, when_false)
        }
        ExprKind::Assignment { value, .. } => {
            matches!(value.kind, ExprKind::RefArgument { position: RefPosition::Reassignment, .. })
        }
        _ => false,
    }
}

impl Binder {
    /// An implicitly typed declaration introduces a single variable, even
    /// when it starts with ref or ref readonly (ECMA-334 7th ed 13.6.2.2,
    /// Implicitly typed local variable declarations). Check the written type
    /// here so the diagnostic starts at ref.
    pub(crate) fn check_inferred_references(&mut self, ty: &TypeRef, count: usize) {
        if count > 1
            && let TypeRefKind::ByRef { referent, .. } = &ty.kind
            && self.is_implicitly_typed(referent)
        {
            self.report(Diagnostic::new(
                DiagnosticKind::ImplicitlyTypedLocalMultipleDeclarators,
                ty.span,
            ));
        }
    }
}
