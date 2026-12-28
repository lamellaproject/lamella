use super::{DiagnosticKind, Expr, ExprKind, Feature, Parser, Punctuator, TypeRef, TypeRefKind};

impl Parser {
    /// A tuple type needs at least two elements and a closing parenthesis
    /// (ECMA-334 7th ed 8.3.11, Tuple types). In `new(a[i])`, recovery can
    /// insert that parenthesis before the index. Leave the bracket inside
    /// the argument list (C# 9 proposal, Target-typed new expressions).
    /// Version and name errors still describe a complete tuple type.
    pub(super) fn complete_tuple_type(&self, ty: &TypeRef, first: usize) -> bool {
        !matches!(ty.kind, TypeRefKind::Error)
            && self.diagnostics[first..].iter().all(|d| {
                matches!(
                    d.kind,
                    DiagnosticKind::FeatureRequiresLaterVersion { .. }
                        | DiagnosticKind::InvalidTupleElementName(_)
                )
            })
    }

    /// Neither member access nor element access supplies a target for
    /// `new(...)` (C# 9 proposal, Target-typed new expressions). Report
    /// CS8754 here when a version error prevents the binder from running.
    pub(super) fn parse_postfix_operand(&mut self) -> Expr {
        let first = self.diagnostics.len();
        let primary = self.parse_primary();
        if let ExprKind::ObjectCreation { target: None, arguments, .. } = &primary.kind
            && matches!(self.current_punctuator(), Some(Punctuator::OpenBracket | Punctuator::Dot))
        {
            // After the tuple trial fails, a bare type keyword such as
            // `int` in `new (int,)[1]` occupies an argument slot. Report
            // it before any missing argument that follows it.
            let before = self.diagnostics.len();
            for argument in arguments {
                if matches!(argument.value.kind, ExprKind::PredefinedType(_)) {
                    self.report(DiagnosticKind::ExpressionExpected, argument.value.span);
                }
            }
            if self.diagnostics.len() != before {
                self.diagnostics[first..].sort_by_key(|d| d.span.start);
            } else if !self.version.supports(Feature::TargetTypedNew) {
                self.report(DiagnosticKind::NoTargetTypeForNew, primary.span);
            }
        }
        primary
    }
}

impl DiagnosticKind {
    pub(crate) fn is_target_typed_new_error(&self) -> bool {
        matches!(self, Self::NoTargetTypeForNew)
            || matches!(self, Self::FeatureRequiresLaterVersion { feature, .. }
                if *feature == Feature::TargetTypedNew.description())
    }
}
