//! A delegate that returns a reference must agree with its target on both the
//! variable's type and the reference kind (ECMA-334 7th ed 20.4, Delegate compatibility).

use super::{
    Binder, BoundExpr, BoundExprKind, BoundLambdaBody, ClosedFrom, Diagnostic, DiagnosticKind, Expr,
    ExprKind, LanguageVersion, MethodSymbol, RefPosition, Span, TypeSymbol, definition_of,
    non_null_delegate, type_symbol_in, without_parentheses,
};
use alloc::{boxed::Box, format, vec::Vec};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DelegateResult {
    Value,
    Writable,
    Readonly,
}

impl DelegateResult {
    fn signature(method: &MethodSymbol) -> Self {
        if !matches!(method.return_type, TypeSymbol::ByRef(_)) {
            Self::Value
        } else if method.return_required_modifiers.contains(
            &type_symbol_in("System.Runtime.InteropServices", "InAttribute"),
        ) {
            Self::Readonly
        } else {
            Self::Writable
        }
    }
}

fn result_type(method: &MethodSymbol) -> &TypeSymbol {
    match &method.return_type {
        TypeSymbol::ByRef(ty) => ty,
        ty => ty,
    }
}

// A reference return supplies the type of the variable as the bound,
// even when the delegate expects a value (ECMA-334 7th ed 15.6.1,
// General, and 12.6.3.7, Output type inferences). Only a signature
// carries the wrapper. A lambda trial gives us the expression type.
pub(super) fn reference_output_pair(source: TypeSymbol, target: TypeSymbol) -> (TypeSymbol, TypeSymbol) {
    let value = |result| match result {
        TypeSymbol::ByRef(ty) => *ty,
        ty => ty,
    };
    (value(source), value(target))
}

impl Binder {
    // A wrapper has one entry that calls the operand's Invoke method
    // (ECMA-334 7th ed 12.8.16.6, Delegate creation expressions).
    pub(super) fn bind_reference_wrapper(
        &mut self,
        recovery: &BoundExpr,
        arguments: &[BoundExpr],
        creation: Span,
        operand: Span,
    ) -> Option<BoundExpr> {
        let [argument] = arguments else { return None };
        if self.language_version < LanguageVersion::CSharp7 {
            return None;
        }
        let source = self.delegate_invoke_signature(&argument.ty)?;
        let target = self.delegate_invoke_signature(&recovery.ty)?;
        if !matches!(source.return_type, TypeSymbol::ByRef(_))
            && !matches!(target.return_type, TypeSymbol::ByRef(_))
        {
            return None;
        }

        // Value parameters convert from the new delegate to the old one.
        // By-reference parameters require identity and the same passing mode
        // (ECMA-334 7th ed 20.4, Delegate compatibility).
        let same_modes = source.signature_parameter_modes().eq(target.signature_parameter_modes());
        let mut parameters = target.parameters.iter().zip(&source.parameters);
        if !same_modes || !parameters.clone().all(|(from, to)| {
            from == to || (!matches!(from, TypeSymbol::ByRef(_)) && self.delegate_signature_conversion(from, to))
        }) {
            // A conversion such as boxing can make Invoke applicable to the
            // arguments while still preventing the delegate conversion.
            let applicable = same_modes && parameters.all(|(from, to)| {
                from == to || (!matches!(from, TypeSymbol::ByRef(_)) && self.converts(from, to))
            });
            let kind = DiagnosticKind::NoOverloadMatchesDelegate {
                method: self.conditional_method_display(&argument.ty, &source),
                delegate: self.short_type_display(&recovery.ty),
            };
            self.report(Diagnostic::new(kind, if applicable { operand } else { creation }));
            return Some(recovery.clone());
        }
        if let Err(kind) = self.check_delegate_result_kind(&argument.ty, &source, None, &recovery.ty, &target) {
            self.report(Diagnostic::new(kind, operand));
            return Some(recovery.clone());
        }

        // Evaluate the receiver once. The edition requires a null check
        // before allocation (ECMA-334 7th ed 12.8.16.6, Delegate creation
        // expressions). A direct address leaves that check to the constructor.
        let guard = self.language_version < LanguageVersion::CSharp8;
        let receiver = if guard { non_null_delegate(argument.clone()) } else { argument.clone() };
        Some(BoundExpr {
            kind: BoundExprKind::DelegateCreation {
                delegate_type: recovery.ty.clone(),
                target: self.delegate_invoke_reference(&argument.ty, source),
                receiver: Some(Box::new(receiver)),
                virtual_slot: guard,
            },
            ty: recovery.ty.clone(),
        })
    }

    // Bind the variable in the lambda's own return context. A value conversion
    // here would lose its address (ECMA-334 7th ed 12.19.1, General, and
    // 13.10.5, The return statement).
    pub(super) fn bind_lambda_reference(
        &mut self,
        body: &Expr,
        result: &TypeSymbol,
    ) -> Option<BoundLambdaBody> {
        let site = match &body.kind {
            ExprKind::RefArgument { position: RefPosition::Return, operand, .. } => operand.span,
            _ if matches!(result, TypeSymbol::ByRef(_)) => body.span,
            _ => return None,
        };
        let value = self.bind_expression(body);
        self.check_return(Some(&value), Some(body), site);
        Some(BoundLambdaBody::Expression(value))
    }

    // check_return handles marked returns first. Both a bare return and
    // a value return lack the reference that the delegate requires.
    pub(super) fn reject_lambda_value_return(&mut self, result: &TypeSymbol, site: Span) -> bool {
        if !matches!(result, TypeSymbol::ByRef(_)) {
            return false;
        }
        self.report(Diagnostic::new(DiagnosticKind::ByValueReturnInRefMethod, site));
        true
    }

    pub(super) fn lambda_reference_operand_span(&self, syntax: &Expr, position: RefPosition) -> Span {
        if position == RefPosition::Return && self.in_lambda() {
            without_parentheses(syntax).span
        } else {
            syntax.span
        }
    }

    // Substitution can give two overloads the same parameter types. Look up
    // the result permission on the declaration before either substitution.
    fn declared_result(
        &self,
        owner: &TypeSymbol,
        method: &MethodSymbol,
        origin: Option<&ClosedFrom>,
    ) -> DelegateResult {
        if !matches!(method.return_type, TypeSymbol::ByRef(_)) {
            return DelegateResult::Value;
        }
        let open = origin.map_or(method, |o| &o.definition);
        if let Some(info) = self.model.get_by_symbol(&definition_of(owner))
            && !info.is_external
            && info.readonly_method(&open.name, open.type_parameters.len(), open.declaration_parameters()).result
        {
            return DelegateResult::Readonly;
        }
        DelegateResult::signature(method)
    }

    pub(super) fn group_result_matches(
        &self,
        owner: &TypeSymbol,
        method: &MethodSymbol,
        origin: Option<&ClosedFrom>,
        invoke: &MethodSymbol,
    ) -> bool {
        self.declared_result(owner, method, origin) == DelegateResult::signature(invoke)
    }

    pub(super) fn delegate_return_matches(
        &self,
        owner: &TypeSymbol,
        method: &MethodSymbol,
        origin: Option<&ClosedFrom>,
        invoke: &MethodSymbol,
    ) -> bool {
        if !matches!(invoke.return_type, TypeSymbol::ByRef(_)) {
            return self.delegate_signature_conversion(&method.return_type, &invoke.return_type);
        }
        method.return_type == invoke.return_type && self.group_result_matches(owner, method, origin, invoke)
    }

    pub(super) fn check_delegate_result_kind(
        &self,
        owner: &TypeSymbol,
        method: &MethodSymbol,
        origin: Option<&ClosedFrom>,
        delegate: &TypeSymbol,
        invoke: &MethodSymbol,
    ) -> Result<(), DiagnosticKind> {
        let expected = DelegateResult::signature(invoke);
        let actual = self.declared_result(owner, method, origin);
        if expected == DelegateResult::Value && actual == DelegateResult::Value {
            return Ok(());
        }
        let same_kind = actual == expected;
        let from = result_type(method);
        let to = result_type(invoke);
        let compatible = if expected == DelegateResult::Value {
            self.delegate_signature_conversion(from, to)
        } else {
            from == to
        };
        if same_kind && compatible {
            return Ok(());
        }

        let mut name = self.conditional_method_display(owner, method);
        if let Some(id) = crate::local_function::LocalFunctionId::from_reference_name(&method.name)
            && let Some(local) = self.local_functions.iter().find(|f| f.id == id)
            && let Some((_, signature)) = name.split_once(&*method.name)
        {
            name = format!("{}{signature}", local.name).into();
        }
        if let Some(open) = origin {
            let arguments: Vec<_> = open.arguments.iter().map(|ty| self.short_type_display(ty)).collect();
            name = name.replacen('(', &format!("<{}>(", arguments.join(", ")), 1).into();
        }
        // From C# 7.3 the return type participates in applicability
        // (ECMA-334 7th ed 12.6.4.2, Applicable function member).
        if !compatible && (same_kind || self.language_version >= LanguageVersion::CSharp7_3) {
            return Err(DiagnosticKind::WrongDelegateReturnType {
                method: format!("{} {name}", self.short_type_display(from)).into(),
            });
        }
        Err(DiagnosticKind::DelegateRefMismatch {
            method: name,
            delegate: self.short_type_display(delegate),
        })
    }
}
