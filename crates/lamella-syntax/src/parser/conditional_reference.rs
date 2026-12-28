//! Parse each variable in a conditional reference as a full expression
//! (ECMA-334 7th ed 12.18, Conditional operator, and 9.5, Variable references).

use super::*;

impl Parser {
    pub(super) fn parse_choice_arm(&mut self, first: Option<(&Expr, Span)>) -> Expr {
        let keyword = self.current().span;
        if !self.eat_keyword(Keyword::Ref) {
            return self.parse_expression();
        }
        self.gate_feature(Feature::ByRefLocalsAndReturns, keyword);
        if let Some((other, condition)) = first
            && matches!(other.kind, ExprKind::RefArgument { .. })
        {
            self.gate_feature(Feature::RefConditional, condition);
        }
        let operand = self.parse_expression();
        let span = Span::new(keyword.start, operand.span.end);
        // Keep a lone marker for the binder. Both variables need only be
        // readable until a use of the result requires write permission
        // (ECMA-334 7th ed 12.18, Conditional operator).
        Expr::new(
            ExprKind::RefArgument {
                position: RefPosition::ReadOnlyInitializer,
                out: false,
                operand: Box::new(operand),
            },
            span,
        )
    }
}
