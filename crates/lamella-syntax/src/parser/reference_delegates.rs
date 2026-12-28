//! Parse reference results in delegate declarations
//! (ECMA-334 7th ed 20.2, Delegate declarations).

use super::*;

impl Parser {
    // The ref keyword introduces a body of its own (ECMA-334 7th ed
    // 12.19.1, General). Keep the operand separate for return diagnostics.
    pub(super) fn parse_lambda_expression_body(&mut self) -> Expr {
        if self.current_keyword() != Some(Keyword::Ref) {
            return self.parse_expression();
        }
        let keyword = self.current().span;
        self.bump();
        self.gate_feature(Feature::ByRefLocalsAndReturns, keyword);
        let operand = self.parse_expression();
        let span = Span::new(keyword.start, operand.span.end);
        Expr::new(
            ExprKind::RefArgument {
                position: RefPosition::Return,
                out: false,
                operand: Box::new(operand),
            },
            span,
        )
    }

    pub(super) fn with_delegate_result_diagnostics(
        &mut self,
        parse: impl FnOnce(&mut Self) -> TypeRef,
    ) -> TypeRef {
        let first = self.diagnostics.len();
        let result = parse(self);
        if let TypeRefKind::ByRef { referent, .. } = &result.kind
            && Self::type_is_void(referent)
        {
            // CS1547 identifies the invalid result at void. Omit the version
            // errors on the keywords that introduce this result alone.
            let gates = self.diagnostics[first..].iter().take_while(|d| {
                matches!(d.kind, DiagnosticKind::FeatureRequiresLaterVersion { .. })
            }).count();
            self.diagnostics.drain(first..first + gates);
        }
        result
    }
}
