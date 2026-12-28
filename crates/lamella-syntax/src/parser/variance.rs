//! Read the optional keyword between a type parameter's attributes and its name
//! (C# 4.0 spec 13.1.3, Variant type parameter lists).

use super::*;
use crate::ast::VarianceAnnotation;

impl Parser {
    pub(super) fn parse_variance_annotation(
        &mut self,
        variant_list: bool,
    ) -> Option<VarianceAnnotation> {
        let span = self.current().span;
        let annotation = match self.current_keyword()? {
            Keyword::In => VarianceAnnotation::In(span),
            Keyword::Out => VarianceAnnotation::Out(span),
            _ => return None,
        };
        self.bump();
        if !variant_list {
            self.report(DiagnosticKind::InvalidVarianceModifier, span);
            return None;
        }
        // During recovery, diagnose the missing name or comma first. A second
        // keyword cannot start a valid parameter until the list resumes.
        if matches!(self.current().kind, TokenKind::Identifier(_))
            && !matches!(
                self.tokens[self.position - 2].kind,
                TokenKind::Keyword(Keyword::In | Keyword::Out)
            )
        {
            self.gate_feature(Feature::TypeVariance, span);
        }
        Some(annotation)
    }

    pub(super) fn missing_variance_comma(&mut self) -> bool {
        if !matches!(self.current_keyword(), Some(Keyword::In | Keyword::Out)) {
            return false;
        }
        self.report(
            DiagnosticKind::TokenExpected { expected: "," },
            self.current().span,
        );
        true
    }

    // A type argument is a type (C# 4.0 spec 4.4.1, Type arguments). Consume
    // the misplaced keyword so the argument and closing angles still parse.
    pub(super) fn reject_argument_variance(&mut self) {
        if matches!(self.current_keyword(), Some(Keyword::In | Keyword::Out)) {
            self.report(DiagnosticKind::InvalidVarianceModifier, self.current().span);
            self.bump();
        }
    }

    // When the generics gate skips the list, check each parameter start.
    // Commas and brackets inside attribute arguments do not separate parameters.
    pub(super) fn gate_skipped_annotations(&mut self, start: usize, variant_list: bool) {
        let mut depth = 0usize;
        for index in start..self.position {
            match self.tokens[index].kind {
                TokenKind::Punctuator(Punctuator::OpenBracket) => depth += 1,
                TokenKind::Punctuator(Punctuator::CloseBracket) if depth > 0 => depth -= 1,
                TokenKind::Punctuator(Punctuator::LessThan | Punctuator::Comma) => {}
                _ => continue,
            }
            if depth == 0 && index + 1 < self.position {
                if variant_list {
                    self.report_unavailable_variance(index + 1);
                } else {
                    let token = &self.tokens[index + 1];
                    if matches!(token.kind, TokenKind::Keyword(Keyword::In | Keyword::Out)) {
                        self.report(DiagnosticKind::InvalidVarianceModifier, token.span);
                    }
                }
            }
        }
    }
}
