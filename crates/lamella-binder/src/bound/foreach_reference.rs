//! Bind the element of a collection whose enumerator returns a reference.

use super::*;

impl TypeSymbol {
    /// A value iteration variable takes the type of the value read from Current
    /// (ECMA-334 7th ed 13.9.5, The foreach statement).
    pub(crate) fn foreach_value_type(self) -> Self {
        match self {
            Self::ByRef(element) => *element,
            value => value,
        }
    }
}

impl LocalDeclaration {
    fn iteration_reference(&self) -> Option<RefLocal> {
        self.reference.filter(|_| self.read_only == Some("foreach iteration variable"))
    }

    /// Only the loop can change the binding. A writable reference still
    /// permits stores through it (ECMA-334 7th ed 13.9.5, The foreach statement).
    pub(super) fn readonly_storage_kind(&self) -> Option<&'static str> {
        match self.iteration_reference() {
            Some(reference) if !reference.is_readonly => None,
            _ => self.read_only,
        }
    }
}

impl Binder {
    /// Keep the getter under a single address operation. A value conversion
    /// would lose the identity of the element (ECMA-334 7th ed 13.9.5, The
    /// foreach statement).
    pub(crate) fn reference_iteration_initializer(
        &mut self,
        current: BoundExpr,
        variable: &TypeSymbol,
        readonly: bool,
        collection: &Expr,
    ) -> Option<BoundExpr> {
        let site = without_parentheses(collection).span;
        let BoundExprKind::Dereference { operand } = &current.kind else {
            if !current.ty.is_error() {
                self.report(Diagnostic::new(DiagnosticKind::RefOperandNotAssignable, site));
            }
            return None;
        };
        if !readonly && self.readonly_iteration_getter(operand) {
            self.report(Diagnostic::new(
                DiagnosticKind::ReadonlyReturnWrite { kind: "method", name: "Current.get".into() },
                site,
            ));
            return None;
        }
        if !self.check_ref_identity(&current.ty, variable, collection, RefPosition::Argument) {
            return None;
        }
        Some(BoundExpr {
            ty: current.ty.clone(),
            kind: BoundExprKind::Ref { out: false, operand: Box::new(current) },
        })
    }

    fn readonly_iteration_getter(&self, getter: &BoundExpr) -> bool {
        // Pattern lookup turns the property into a call. The source declaration
        // records the return mode on the property, even when the getter has no
        // separate method entry.
        matches!(&getter.kind, BoundExprKind::Call { method: Some(method), .. }
            if self.readonly_property(&method.declaring_type, "Current").getter.result)
            || self.readonly_result(getter).is_some()
    }

    pub(crate) fn declare_iteration_alias(
        &mut self,
        name: &str,
        ty: TypeSymbol,
        readonly: bool,
        initializer: Option<&BoundExpr>,
    ) {
        self.declare_iteration_variable(name, ty);
        if let Some(BoundExpr { kind: BoundExprKind::Ref { operand, .. }, .. }) = initializer {
            let returnable = self.storage_outlives_frame(operand);
            self.declare_ref_local_from_initializer(name, returnable, readonly, initializer);
        } else {
            self.declare_refused_ref_local(name, readonly);
        }
    }

    fn immutable_iteration_binding<'a>(&self, target: &'a BoundExpr) -> Option<(&'a str, RefLocal)> {
        let BoundExprKind::Local(name) = &target.kind else { return None };
        let local = self.local_declaration(name)?.1;
        Some((name, local.iteration_reference()?))
    }

    pub(super) fn readonly_iteration_alias(&self, target: &BoundExpr) -> bool {
        self.immutable_iteration_binding(target).is_some_and(|(_, reference)| reference.is_readonly)
    }

    /// A captured write needs the same error at the name as a read. Check
    /// each use before the closure combines its reads and excludes writes
    /// (ECMA-334 7th ed 9.7.2.9, Limitations on reference variables).
    pub(super) fn bind_iteration_use(&mut self, expr: &Expr) -> Option<BoundExpr> {
        let operand = match &expr.kind {
            ExprKind::Name { name, .. } if !self.in_nameof => {
                let floor = self.lambda_frames.last()?.scope_floor;
                let (depth, local) = self.local_declaration(name)?;
                if depth >= floor || local.iteration_reference().is_none() {
                    return None;
                }
                let ty = local.ty.clone();
                self.report(Diagnostic::new(
                    DiagnosticKind::LambdaCapturesRefLocal { name: name.clone() },
                    expr.span,
                ));
                return Some(BoundExpr { kind: BoundExprKind::Local(name.clone()), ty });
            }
            ExprKind::Unary { operator: UnaryOperator::PreIncrement | UnaryOperator::PreDecrement, operand }
            | ExprKind::PostfixUnary { operand, .. } => without_parentheses(operand),
            _ => return None,
        };
        // Diagnose the step as a write to the iteration variable
        // (ECMA-334 7th ed 13.9.5, The foreach statement).
        let ExprKind::Name { name, .. } = &operand.kind else { return None };
        if !self.local_declaration(name)?.1.iteration_reference()?.is_readonly {
            return None;
        }
        let target = self.bind_expression(operand);
        self.check_variable(&target, operand, WritePosition::Step);
        Some(error_expr())
    }

    /// Member lookup can bind a receiver directly. Its capture list
    /// keeps the locations of those reads.
    pub(super) fn report_iteration_capture(&mut self, capture: &Capture) -> bool {
        let Some(reads) = &capture.callback_reads else { return false };
        if reads.is_empty() {
            return false;
        }
        let Some(depth) = self.scope_ids.iter().position(|id| *id == capture.scope) else {
            return false;
        };
        let Some(local) = self.scopes[depth].get(&*capture.name) else { return false };
        if local.iteration_reference().is_none() {
            return false;
        }
        for &span in reads {
            if !self.diagnostics.iter().any(|d| d.span == span
                && matches!(d.kind, DiagnosticKind::LambdaCapturesRefLocal { .. }))
            {
                self.report(Diagnostic::new(
                    DiagnosticKind::LambdaCapturesRefLocal { name: capture.name.clone() },
                    span,
                ));
            }
        }
        true
    }

    pub(super) fn check_iteration_rebinding(&mut self, target: &BoundExpr, span: Span) -> bool {
        let Some((name, _)) = self.immutable_iteration_binding(target) else { return false };
        self.report(Diagnostic::new(
            DiagnosticKind::ReadonlyLocalWrite {
                name: name.into(),
                kind: "foreach iteration variable",
                member: false,
                write: WriteUse::Assign,
            },
            span,
        ));
        true
    }

    pub(super) fn reject_iteration_argument(
        &mut self,
        source: &BoundExpr,
        span: Span,
        position: RefPosition,
    ) -> bool {
        if position != RefPosition::Argument {
            return false;
        }
        let Some((name, reference)) = self.immutable_iteration_binding(source) else { return false };
        if !reference.is_readonly {
            return false;
        }
        self.report(Diagnostic::new(
            DiagnosticKind::ReadonlyLocalWrite {
                name: name.into(),
                kind: "foreach iteration variable",
                member: false,
                write: WriteUse::Reference,
            },
            span,
        ));
        true
    }
}
