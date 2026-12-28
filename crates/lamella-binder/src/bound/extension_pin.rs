//! Resolve a fixed initializer's extension method as an empty call on the
//! initializer (ECMA-334 7th ed 23.7, The fixed statement, and 12.8.9.3,
//! Extension method invocations).

use super::*;

const NAME: &str = "GetPinnableReference";

impl Binder {
    // An inaccessible member cannot block extension lookup. From C# 7.3
    // a static method also fails the applicability test when accessed
    // through a value (ECMA-334 7th ed 12.6.4.2, Applicable function member).
    fn inaccessible_pin_candidate(&self, before: usize) -> bool {
        self.diagnostics[before..].iter().any(|d| match d.kind {
            DiagnosticKind::Inaccessible { .. } | DiagnosticKind::ProtectedQualifier { .. } => true,
            DiagnosticKind::StaticMemberViaInstance { .. } => self.language_version >= LanguageVersion::CSharp7_3,
            _ => false,
        })
    }

    /// Preserve the instance diagnostics until lookup finds an eligible
    /// extension. The receiver has already been bound, but a reference
    /// parameter still needs the original syntax to check the variable.
    pub(super) fn select_pin_if_needed(
        &mut self, init: &mut BoundExpr, syntax: &Expr, before: usize, invalid_call: bool,
    ) -> Option<MethodReference> {
        if (invalid_call && !self.inaccessible_pin_candidate(before)) || !self.extension_group_receiver(init, true) {
            return None;
        }
        let tiers = self.extension_scopes(NAME);
        if tiers.is_empty() {
            return None;
        }
        let span = syntax.span;
        let target = Expr {
            span,
            kind: ExprKind::MemberAccess {
                receiver: Box::new(syntax.clone()),
                name: Identifier { text: NAME.into(), span },
            },
        };
        let mut group = BoundExpr {
            ty: TypeSymbol::Error,
            kind: BoundExprKind::MethodGroup {
                receiver: Box::new(init.clone()),
                receiver_is_explicit: true,
                name: NAME.into(),
            },
        };
        let mut arguments = Vec::new();
        let selected = self.select_extension(
            &tiers, &target, &[], &mut group, &mut arguments, &[], &mut Vec::new(),
            &mut arguments::CallTrials::default(), before, span,
        ).ok()??;
        let method = self.pin_extension_reference(selected, &init.ty, before, span)?;
        *init = arguments.pop()?;
        Some(method)
    }

    // Overload resolution can select a method with optional parameters
    // or a parameter array. The fixed pattern requires exactly the receiver
    // and a by-reference result (ECMA-334 7th ed 23.7, The fixed statement).
    fn pin_extension_reference(
        &mut self, selection: extension_methods::ExtensionSelection, receiver: &TypeSymbol,
        before: usize, span: Span,
    ) -> Option<MethodReference> {
        let extension_methods::ExtensionSelection { owner, method, set, .. } = selection;
        let instantiation = self.instantiation_of(&method, &set, &owner, span, span);
        let declaring_instantiation = self.method_declaring_instantiation(
            &owner, NAME, &method.parameters, instantiation.as_deref(),
        );
        if self.errors_since(before) {
            return None;
        }
        if method.is_vararg || method.parameters.len() != 1 || !matches!(method.return_type, TypeSymbol::ByRef(_)) {
            self.report(Diagnostic::new(DiagnosticKind::InvalidPinnableSignature {
                receiver: self.short_type_display(receiver),
                method: qualified_method_with_modes(&owner, NAME, &method),
            }, span));
            return None;
        }
        self.check_obsolete_call(&owner, &method, instantiation.as_deref(), span, &|_, m| Self::is_extension_method(m));
        Some(MethodReference {
            declaring_type: owner,
            is_vararg: false,
            name: method.name,
            parameters: method.parameters,
            return_type: method.return_type,
            is_static: true,
            instantiation,
            declaring_instantiation,
        })
    }

    /// Keep the converted argument intact. A reference argument names
    /// storage, and an input can also name a temporary (ECMA-334 7th ed
    /// 12.6.2.3, Run-time evaluation of argument lists).
    pub(super) fn static_pin_address(
        &mut self, mut argument: BoundExpr, method: MethodReference, pointer: TypeSymbol, span: Span,
    ) -> BoundExpr {
        let mut spilled = Vec::new();
        let condition = if self.satisfies_value_type_constraint(&argument.ty) {
            None
        } else {
            // Test the saved value without calling an equality operator.
            // A null initializer yields a null address and skips the call.
            argument = Self::spill_named_operand(argument, &mut spilled);
            let value = match &argument.kind {
                BoundExprKind::Ref { operand, .. } => (**operand).clone(),
                _ => argument.clone(),
            };
            let test = if self.is_bare_type_parameter(&value.ty) {
                self.convert(value, &TypeSymbol::Special(SpecialType::Object))
            } else {
                value
            };
            Some(self.bind_null_pattern(test, span))
        };
        let owner = method.declaring_type.clone();
        let call = BoundExpr {
            ty: method.return_type.clone(),
            kind: BoundExprKind::Call {
                callee: Box::new(BoundExpr {
                    kind: BoundExprKind::MethodGroup {
                        receiver_is_explicit: true,
                        receiver: Box::new(BoundExpr {
                            kind: BoundExprKind::TypeReference(owner.clone()),
                            ty: owner,
                        }),
                        name: method.name.clone(),
                    },
                    ty: TypeSymbol::Error,
                }),
                arguments: alloc::vec![argument],
                method: Some(method),
            },
        };
        let Some(condition) = condition else { return call };
        let address = BoundExpr {
            ty: call.ty.clone(),
            kind: BoundExprKind::Conditional {
                condition: Box::new(condition),
                when_true: Box::new(BoundExpr {
                    ty: pointer,
                    kind: BoundExprKind::Literal(Literal::Null),
                }),
                when_false: Box::new(call),
            },
        };
        Self::spilling(address, spilled)
    }
}
