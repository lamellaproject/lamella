//! Read initializer entries in source order, including entries in a mixed list.

use super::*;
use crate::ast::IndexInitializer;

impl Parser {
    pub(super) fn initializer_member_here(&self) -> bool {
        self.current_punctuator() == Some(Punctuator::OpenBracket)
            || (matches!(self.current().kind, TokenKind::Identifier(_))
                && self.next_is(Punctuator::Equals))
    }

    pub(super) fn parse_initializer_target(&mut self) -> (Identifier, Option<IndexInitializer>) {
        let target = if self.current_punctuator() == Some(Punctuator::OpenBracket) {
            let index = self.parse_index_target();
            (
                Identifier {
                    text: "".into(),
                    span: index.span,
                },
                Some(index),
            )
        } else {
            (self.parse_initializer_name(), None)
        };
        if self.current_punctuator() == Some(Punctuator::OpenBrace) {
            self.gate_initializer_if_unsupported();
        }
        target
    }

    // The target takes an argument list, including argument names
    // (ECMA-334 6th ed 11.7.15.3, Object initializers).
    fn parse_index_target(&mut self) -> IndexInitializer {
        let start = self.current().span.start;
        self.bump();
        let first = self.current().span.start;
        let before = self.diagnostics.len();
        let (arguments, end) = self.parse_arguments(
            Punctuator::CloseBracket,
            DiagnosticKind::TokenExpected { expected: "]" },
        );
        if arguments.is_empty() {
            self.report(
                DiagnosticKind::ValueExpectedInElementAccess,
                Span::empty_at(first),
            );
        } else {
            for diagnostic in &mut self.diagnostics[before..] {
                if matches!(diagnostic.kind, DiagnosticKind::ExpressionExpected)
                    && arguments.iter().any(|arg| {
                        matches!(arg.value.kind, ExprKind::Error)
                            && arg.value.span.start == diagnostic.span.start
                    })
                {
                    diagnostic.kind = DiagnosticKind::ValueExpectedInElementAccess;
                }
            }
        }
        self.expect(
            Punctuator::Equals,
            DiagnosticKind::TokenExpected { expected: "=" },
        );
        if self.diagnostics[before..].iter().all(|d| {
            matches!(
                d.kind,
                DiagnosticKind::FeatureRequiresLaterVersion { .. }
                    | DiagnosticKind::FeatureNotInThisBuild { .. }
            )
        }) && !matches!(
            self.current_punctuator(),
            Some(Punctuator::CloseBrace | Punctuator::Comma)
        ) {
            self.gate_feature(Feature::IndexInitializer, Span::empty_at(start));
        }
        IndexInitializer {
            arguments,
            span: Span::new(start, end),
        }
    }

    // A list must consist entirely of members or entirely of elements
    // (C# 3.0 spec, 7.5.10.2, Object initializers, and 7.5.10.3,
    // Collection initializers). A member can appear after an element in
    // invalid input. Keep the member for lookup and mark each misplaced
    // element with a missing name so the binder can report CS0747.
    pub(super) fn object_initializer_list(
        starts_with_member: bool,
        members: &mut Vec<MemberInitializer>,
        elements: &[CollectionElement],
    ) -> bool {
        if elements.is_empty() || members.is_empty() {
            return starts_with_member;
        }
        members.extend(elements.iter().map(|element| MemberInitializer {
            name: "".into(),
            value: MemberInitializerValue::Expression(Expr::new(ExprKind::Error, element.span)),
            span: element.span,
            index: None,
        }));
        members.sort_unstable_by_key(|member| member.span.start);
        true
    }
}
