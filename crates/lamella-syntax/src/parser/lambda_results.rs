//! Recognize a written return type before a lambda's parameter list.

use super::{
    Box, Expr, ExprKind, Feature, Keyword, Parser, Punctuator, Span, TokenKind, TypeRef, TypeRefKind,
};

impl Parser {
    /// The parameter list after a return type must be parenthesized
    /// (C# 10 proposal, Lambda improvements). Until we find the arrow,
    /// the same tokens can belong to a call, cast or conditional.
    pub(super) fn try_parse_result_lambda(&mut self) -> Option<Expr> {
        let saved = self.position;
        let before = self.diagnostics.len();
        let start = self.current().span.start;
        let is_async = self.current_contextual_keyword() == Some("async");
        if is_async {
            if self.async_lambda_ahead() {
                return None;
            }
            self.gate_feature(Feature::AsyncFunction, self.current().span);
            self.bump();
        }
        // A local initializer or an argument may already have consumed
        // the leading ref. Keep its position for the diagnostic.
        let reference = if self.current_keyword() == Some(Keyword::Ref) {
            let span = self.current().span;
            self.bump();
            Some(span)
        } else {
            self.position.checked_sub(1).and_then(|i| {
                let token = &self.tokens[i];
                matches!(token.kind, TokenKind::Keyword(Keyword::Ref)).then_some(token.span)
            })
        };
        if reference.is_some() {
            self.eat_keyword(Keyword::Readonly);
        }
        let Some(result) = self.try_lambda_result_type() else {
            self.position = saved;
            self.diagnostics.truncate(before);
            return None;
        };
        if let Some(span) = reference {
            return Some(self.ref_lambda_result(span));
        }
        let enclosing = self.in_async_method;
        self.in_async_method |= is_async;
        let mut lambda = self.try_parse_lambda_after(start, is_async);
        self.in_async_method = enclosing;
        if let Some(Expr {
            kind: ExprKind::Lambda { header, .. },
            ..
        }) = &mut lambda
        {
            header.result = Some(Box::new(result));
        }
        lambda
    }

    fn try_lambda_result_type(&mut self) -> Option<TypeRef> {
        use Punctuator::*;
        if self.current_punctuator() != Some(OpenParen)
            && !(self.at_type_start()
                && matches!(
                    self.tokens.get(self.position + 1).map(|token| &token.kind),
                    Some(TokenKind::Punctuator(
                        OpenParen | Dot | ColonColon | LessThan | Question | Asterisk | OpenBracket
                    ))
                ))
        {
            return None;
        }
        let before = self.diagnostics.len();
        let ty = self.parse_type();
        if self.current_punctuator() != Some(OpenParen)
            || !self.complete_tuple_type(&ty, before)
            || !self.arrow_follows_group(self.position)
        {
            return None;
        }
        if let TypeRefKind::Nullable(base) = &ty.kind
            && !matches!(base.kind, TypeRefKind::Predefined(_))
        {
            // In flag ? () => x : () => y, the colon belongs to the
            // question mark before the parameters. A predefined type
            // such as int cannot be the condition. Start the scan at '('.
            let parameters = self.position;
            self.position -= 2;
            let conditional = self.conditional_arm_has_colon(false);
            self.position = parameters;
            if conditional {
                return None;
            }
        }
        Some(ty)
    }

    fn ref_lambda_result(&mut self, at: Span) -> Expr {
        self.gate_feature(Feature::RefLambdaReturnType, at);
        self.skip_balanced(Punctuator::OpenParen, Punctuator::CloseParen);
        self.eat(Punctuator::EqualsGreaterThan);
        let end = if self.current_punctuator() == Some(Punctuator::OpenBrace) {
            self.parse_block().span.end
        } else {
            self.eat_keyword(Keyword::Ref);
            self.parse_expression().span.end
        };
        Expr::new(ExprKind::Error, Span::new(at.start, end))
    }
}
