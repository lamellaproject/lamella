//! Parse a pattern and its components without consuming the surrounding guard or expression.

use super::{
    Box, DiagnosticKind, Expr, ExprKind, Feature, Identifier, LanguageVersion, Parser, Pattern,
    PatternPosition, Punctuator, SHIFT_PRECEDENCE, Span, SwitchLabel, TokenKind, TypeRef, TypeRefKind, Vec,
    binary_operator, pattern_end,
};
use crate::ast::{
    CompositePattern, PatternClause, PatternConnective, PatternDesignation, PatternElement,
    PatternForm, PatternMember,
};

fn composite_pattern(span: Span, form: PatternForm) -> Pattern {
    Pattern::Composite(Box::new(CompositePattern { span, form }))
}

impl Parser {
    pub(super) fn pattern_underscore(&self) -> bool {
        self.current_identifier_text() == Some("_")
    }

    /// An escape or a formatting character gives the identifier a longer
    /// spelling. Keep its span but compare the decoded name (ECMA-334
    /// 7th ed 6.4.3, Identifiers). Leave a longer expression to its parser.
    pub(super) fn escaped_underscore(&mut self) -> Option<Expr> {
        let span = self.current().span;
        if span.len() == 1 || !self.pattern_underscore() {
            return None;
        }
        let verbatim = self.current().verbatim;
        self.bump();
        if self.pattern_terminator() || self.pattern_when() {
            return Some(Expr::new(ExprKind::Name { name: "_".into(), verbatim }, span));
        }
        self.position -= 1;
        None
    }

    /// Through C# 7.3, compare the decoded identifier in a declaration or `var`
    /// pattern (ECMA-334 7th ed 6.4.3, Identifiers, 11.2.2, Declaration pattern, and
    /// 11.2.4, Var pattern). From C# 8, use the original spelling for a discard
    /// designation as .NET's compilers do (C# 8.0 proposal, Recursive Pattern
    /// Matching, Var Pattern). Only a literal underscore spans one byte.
    fn parse_designation_name(&mut self) -> Option<Identifier> {
        let span = self.current().span;
        if self.at_discard_identifier() {
            self.bump();
            return None;
        }
        let text = self.expect_declared_name().0;
        self.gate_initializer_expression_variable(&text, span);
        Some(Identifier { text, span })
    }

    pub(super) fn parse_typed_designation(&mut self, ty: TypeRef) -> Pattern {
        let span = self.current().span;
        match self.parse_designation_name() {
            Some(id) => Pattern::Declaration { ty, name: id.text, span },
            None => composite_pattern(ty.span.cover(span), PatternForm::TypedDiscard(ty)),
        }
    }

    fn pattern_when(&self) -> bool {
        self.current_contextual_keyword() == Some("when")
    }

    fn pattern_and(&self) -> bool {
        self.current_contextual_keyword() == Some("and")
    }

    fn pattern_or(&self) -> bool {
        self.current_contextual_keyword() == Some("or")
    }

    fn pattern_not(&self) -> bool {
        self.current_contextual_keyword() == Some("not")
    }

    fn pattern_var(&self) -> bool {
        self.current().span.len() == 3 && self.current_contextual_keyword() == Some("var")
    }

    pub(super) fn pattern_nameof(&self) -> bool {
        self.current_contextual_keyword() == Some("nameof") && self.next_is(Punctuator::OpenParen)
    }

    /// A constant can extend past the first name through a shift or
    /// a tighter operator (ECMA-334 7th ed 12.12.1, General, and 12.23,
    /// Constant expressions). In `K * 2` the type parser takes the star
    /// for a pointer suffix. Keep it as a product when an operand follows.
    pub(super) fn pattern_constant_continues(&self, ty: &TypeRef) -> bool {
        match &ty.kind {
            TypeRefKind::Predefined(_) => self.current_punctuator() == Some(Punctuator::Dot),
            TypeRefKind::Pointer(inner) if matches!(inner.kind, TypeRefKind::Name(_)) => {
                self.can_start_expression_at(self.position)
            }
            TypeRefKind::Name(_) | TypeRefKind::Generic { .. } => {
                self.current_punctuator().and_then(binary_operator)
                    .is_some_and(|(_, precedence)| precedence >= SHIFT_PRECEDENCE)
            }
            _ => false,
        }
    }

    /// Let the expression parser decide whether the parentheses
    /// enclose one expression or a tuple. Only the former belong
    /// to the statement (C# 8.0 proposal, Recursive Pattern Matching,
    /// Optional parens when switching on a tuple literal).
    pub(super) fn parse_switch_subject(&mut self) -> Expr {
        if self.version >= LanguageVersion::CSharp8
            && self.current_punctuator() == Some(Punctuator::OpenParen)
        {
            let outer = self.parse_primary();
            return match outer.kind {
                ExprKind::Parenthesized(value) => *value,
                _ => outer,
            };
        }
        self.expect(
            Punctuator::OpenParen,
            DiagnosticKind::TokenExpected { expected: "(" },
        );
        let value = self.parse_expression();
        self.expect(Punctuator::CloseParen, DiagnosticKind::CloseParenExpected);
        value
    }

    pub(super) fn parse_case_pattern(&mut self, case_at: Span) -> Option<SwitchLabel> {
        if self.pattern_underscore() && let Some(label) = self.parse_underscore_label(case_at) {
            return Some(label);
        }
        let start = self.current().span.start;
        let pattern = self
            .parse_pattern_tree(case_at, PatternPosition::Case)
            .or_else(|| self.parse_case_type_pattern(case_at))?;
        let span = Span::new(start, pattern_end(&pattern));
        Some(self.finish_pattern_case_label(pattern, span, case_at))
    }

    /// A single name in a label needs lookup even when a guard follows
    /// (ECMA-334 7th ed 11.2.3, Constant pattern, and 13.8.3, The switch
    /// statement). Keep an unguarded label on the constant switch path.
    fn parse_underscore_label(&mut self, case_at: Span) -> Option<SwitchLabel> {
        let span = self.current().span;
        let verbatim = self.current().verbatim;
        self.bump();
        let name = || Expr::new(ExprKind::Name { name: "_".into(), verbatim }, span);
        if self.eat(Punctuator::Colon) {
            return Some(SwitchLabel::Case(name()));
        }
        if !self.pattern_when() {
            self.position -= 1;
            return None;
        }
        self.gate_feature(Feature::PatternCaseLabel, case_at);
        if self.version < LanguageVersion::CSharp8 {
            // The first "when" can designate a variable. A guard requires
            // an expression after its keyword (ECMA-334 7th ed 13.8.3,
            // The switch statement, and 11.2.2, Declaration pattern).
            self.bump();
            let designation = self.current_punctuator() == Some(Punctuator::Colon)
                || self.pattern_when() && self.can_start_expression_at(self.position + 1);
            self.position -= 1;
            if designation {
                let ty = TypeRef::new(TypeRefKind::Name(alloc::vec!["_".into()]), span)
                    .with_verbatim_name(verbatim);
                let full = span.cover(self.current().span);
                let pattern = self.parse_typed_designation(ty);
                return Some(self.finish_pattern_case_label(pattern, full, case_at));
            }
        }
        let pattern = Pattern::Constant(Box::new(name()));
        Some(self.finish_pattern_case_label(pattern, span, case_at))
    }

    /// Leave operators that combine patterns to the enclosing parser (C# 9.0
    /// proposal, Pattern-matching changes for C# 9.0, Pattern Combinators). A discard
    /// cannot stand alone after `is` (C# 8.0 proposal, Recursive Pattern Matching,
    /// Discard Pattern). From C# 8, end the type name at a plain `_` as .NET's
    /// compilers do, even before a dot, type arguments or a designation.
    fn parse_underscore_head(&mut self, position: PatternPosition) -> Option<Pattern> {
        let span = self.current().span;
        self.bump();
        if self.pattern_and() || self.pattern_or() || self.pattern_terminator() {
            self.position -= 1;
            return None;
        }
        if position != PatternPosition::TypeTest {
            return Some(Pattern::Discard(span));
        }
        if matches!(self.current().kind, TokenKind::Identifier(_)) {
            let token = super::token_spelling(&self.current().kind);
            self.report(DiagnosticKind::UnexpectedToken { token }, self.current().span);
            self.bump();
        } else if self.current_punctuator() == Some(Punctuator::Dot) {
            self.report(DiagnosticKind::UnexpectedToken { token: "".into() }, self.current().span);
            self.position -= 1;
            return Some(Pattern::Type(self.parse_is_target_type()));
        }
        Some(Pattern::Type(TypeRef::new(TypeRefKind::Name(alloc::vec!["_".into()]), span)))
    }

    /// In `case B ? A : C:`, the first colon belongs to the conditional
    /// expression (ECMA-334 2nd ed 14.12, Conditional operator, and 15.7.2,
    /// The switch statement). A guard after the name instead leaves a
    /// nullable type for the binder to diagnose (ECMA-334 7th ed 11.2.2,
    /// Declaration pattern).
    pub(super) fn nullable_case_conditional(&mut self, ty: &TypeRef) -> bool {
        if !matches!(ty.kind, TypeRefKind::Nullable(_))
            || !matches!(self.current().kind, TokenKind::Identifier(_))
        {
            return false;
        }
        self.bump();
        let guarded = self.pattern_when();
        self.position -= 1;
        !guarded
    }

    /// A name can also denote a constant. Leave it to the binder, and
    /// keep a following member access such as `int.MaxValue` intact
    /// (C# 9.0 proposal, Pattern-matching changes for C# 9.0, Type Patterns).
    fn parse_case_type_pattern(&mut self, case_at: Span) -> Option<Pattern> {
        if !self.at_type_start() {
            return None;
        }
        let start = self.position;
        let before = self.diagnostics.len();
        let ty = self.parse_is_target_type();
        if self.current_punctuator() == Some(Punctuator::Question)
            && self.unambiguous_pattern_type(&ty)
            && let Some([name, colon]) = self.tokens.get(self.position + 1..self.position + 3)
            && matches!(name.kind, TokenKind::Identifier(_))
            && matches!(colon.kind, TokenKind::Punctuator(Punctuator::Colon))
        {
            // Recover at the label's colon so the next statement stays intact.
            let at = self.current().span;
            self.report(DiagnosticKind::TokenExpected { expected: ":" }, at);
            self.report(DiagnosticKind::CloseBraceExpected, at);
            self.bump();
            self.bump();
            return Some(Pattern::Type(ty));
        }
        if self.pattern_underscore()
            && !matches!(ty.kind, TypeRefKind::Error)
            && !self.nullable_case_conditional(&ty)
            && !self.pattern_constant_continues(&ty)
        {
            self.gate_feature(Feature::PatternCaseLabel, case_at);
            return Some(self.parse_typed_designation(ty));
        }
        if self.unambiguous_pattern_type(&ty)
            && (self.current_punctuator() == Some(Punctuator::Colon)
                || self.pattern_when() && !self.next_is(Punctuator::Colon))
        {
            self.gate_feature(Feature::PatternCaseLabel, case_at);
            return Some(self.gate_type_pattern(ty));
        }
        self.position = start;
        self.diagnostics.truncate(before);
        None
    }

    /// In `Box<int>.K`, the type arguments belong to the receiver.
    /// Only lookup can distinguish a nested type from a constant
    /// (C# 9.0 proposal, Pattern-matching changes for C# 9.0, Type Patterns).
    pub(super) fn unambiguous_pattern_type(&self, ty: &TypeRef) -> bool {
        if self.current_punctuator() == Some(Punctuator::Dot) {
            return false;
        }
        match &ty.kind {
            TypeRefKind::Name(_) | TypeRefKind::Error => false,
            TypeRefKind::Generic { parts } => {
                parts.last().is_some_and(|part| !part.arguments.is_empty())
            }
            _ => true,
        }
    }

    pub(super) fn gate_type_pattern(&mut self, ty: TypeRef) -> Pattern {
        if matches!(ty.kind, TypeRefKind::Predefined(crate::ast::PredefinedType::Void)) {
            self.report(DiagnosticKind::VoidByReference, ty.span);
        } else {
            self.gate_feature(Feature::TypePattern, Span::empty_at(ty.span.start));
        }
        Pattern::Type(ty)
    }

    /// A label can contain a name spelled `and` or `or` (C# 9.0 proposal,
    /// Pattern-matching changes for C# 9.0, Pattern Combinators). Keep the trial
    /// parse only when it joins two patterns or starts with an unambiguous pattern.
    /// Otherwise let the caller read the type or expression.
    pub(super) fn parse_pattern_tree(
        &mut self,
        operator: Span,
        position: PatternPosition,
    ) -> Option<Pattern> {
        if self.version >= LanguageVersion::CSharp8
            && self.current().span.len() == 1
            && self.pattern_underscore()
            && let Some(pattern) = self.parse_underscore_head(position)
        {
            return Some(pattern);
        }
        if self.current_punctuator() == Some(Punctuator::OpenParen)
            && let Some(pattern) = self.tuple_type_pattern(position)
        {
            return Some(pattern);
        }
        let list = self.current_punctuator() == Some(Punctuator::OpenBracket);
        let var = self.pattern_var() && matches!(
            self.tokens.get(self.position + 1).map(|token| &token.kind),
            Some(TokenKind::Identifier(_))
        );
        let trial = if var {
            true
        } else if self.pattern_not() {
            self.starts_negated_pattern(position)
        } else {
            self.pattern_connective_ahead() || self.pattern_group_ahead()
        };
        if !list && !self.at_relation() && !trial {
            return None;
        }
        let start = self.position;
        let before = self.diagnostics.len();
        match position {
            PatternPosition::TypeTest if var => self.gate_feature(Feature::DeclarationPattern, operator),
            PatternPosition::TypeTest => self.gate_feature(Feature::ConstantPattern, operator),
            PatternPosition::Case => self.gate_feature(Feature::PatternCaseLabel, operator),
            PatternPosition::SwitchArm | PatternPosition::Nested => {}
        }
        Some(if trial {
            let pattern = self.parse_pattern_or(position);
            if var && matches!(pattern, Pattern::Constant(_)) && self.pattern_when() {
                return Some(pattern);
            }
            if position == PatternPosition::Case
                && matches!(&pattern, Pattern::Constant(value) if matches!(value.kind, ExprKind::Error))
                && self.diagnostics.len() > before
            {
                return Some(pattern);
            }
            if matches!(&pattern, Pattern::Constant(value) if matches!(value.kind, ExprKind::Parenthesized(_)))
                && (position == PatternPosition::SwitchArm
                    || position == PatternPosition::Case && self.pattern_when())
            {
                return Some(pattern);
            }
            if !matches!(&pattern, Pattern::Composite(p) if matches!(
                p.form, PatternForm::Logical { .. }
                    | PatternForm::Not(..) | PatternForm::Parenthesized(_)
                    | PatternForm::List(..) | PatternForm::Relational { .. }
                    | PatternForm::Recursive { .. }
                    | PatternForm::Var(..)
            )) {
                self.position = start;
                self.diagnostics.truncate(before);
                return None;
            }
            pattern
        } else if list {
            self.parse_list_pattern(position)
        } else {
            self.parse_relational_pattern()
        })
    }

    /// A tuple type can be the target of a type test or declaration (ECMA-334 7th ed
    /// 8.3.11, Tuple types, 12.12.12.1, The is-type operator, and 11.2.2, Declaration
    /// pattern). From C# 8, an array suffix still identifies a type when the
    /// parentheses alone would start a positional pattern (C# 8.0 proposal, Recursive
    /// Pattern Matching, Positional Pattern).
    fn tuple_type_pattern(&mut self, position: PatternPosition) -> Option<Pattern> {
        if self.version < LanguageVersion::CSharp7 {
            return None;
        }
        let start = self.position;
        let before = self.diagnostics.len();
        let ty = self.parse_type_inner(false);
        if self.diagnostics.len() == before
            && (matches!(ty.kind, TypeRefKind::Array { .. })
                || self.version < LanguageVersion::CSharp8
                    && matches!(ty.kind, TypeRefKind::Tuple(_))
                    && self.current_punctuator() != Some(Punctuator::OpenBrace))
        {
            if self.at_pattern_designator(position)
                && !(position == PatternPosition::Case && self.pattern_when())
            {
                return Some(self.parse_typed_designation(ty));
            }
            if position == PatternPosition::TypeTest {
                return Some(Pattern::Type(ty));
            }
            if matches!(ty.kind, TypeRefKind::Array { .. }) {
                return Some(self.gate_type_pattern(ty));
            }
        }
        self.position = start;
        self.diagnostics.truncate(before);
        None
    }

    /// Stop looking for a group when its first expression continues
    /// with an operator such as `is` or `switch`. Trying both grammars
    /// there would parse a nested switch twice at every level.
    fn pattern_group_ahead(&mut self) -> bool {
        if self.current_punctuator() != Some(Punctuator::OpenParen) {
            return false;
        }
        let start = self.position;
        let mut depth = 0;
        let group = loop {
            match self.current_punctuator() {
                Some(Punctuator::OpenParen) => depth += 1,
                Some(Punctuator::CloseParen) => {
                    depth -= 1;
                    if depth == 0 {
                        break true;
                    }
                }
                Some(Punctuator::OpenBrace | Punctuator::Semicolon) => break true,
                _ if matches!(self.current().kind, TokenKind::EndOfFile) => break true,
                _ if self.pattern_not() || self.pattern_or() || self.pattern_and() => break true,
                _ if matches!(
                    self.current_keyword(),
                    Some(super::Keyword::Is | super::Keyword::As | super::Keyword::Switch)
                ) => break false,
                _ => {}
            }
            self.bump();
        };
        self.position = start;
        group
    }

    /// Keep an older type or constant named `not` when it can finish the pattern
    /// (ECMA-334 7th ed 6.4.4, Keywords, 11.2.2, Declaration pattern, and 11.2.3,
    /// Constant pattern). From C# 8, recognize a leading negation as .NET's
    /// compilers do, even before the feature is available (C# 9.0 proposal,
    /// Pattern-matching changes for C# 9.0, Pattern Combinators).
    fn starts_negated_pattern(&mut self, position: PatternPosition) -> bool {
        if self.version >= LanguageVersion::CSharp8 {
            return true;
        }
        if matches!(
            self.tokens.get(self.position + 1).map(|t| &t.kind),
            Some(TokenKind::Punctuator(
                Punctuator::Ampersand | Punctuator::Asterisk | Punctuator::Caret
            ))
        ) {
            return false;
        }
        let start = self.position;
        let before = self.diagnostics.len();
        self.parse_is_target_type();
        if self.diagnostics.len() == before
            && self.at_pattern_designator(position)
            && !(position == PatternPosition::Case && self.pattern_when())
        {
            self.bump();
        }
        let old_name = self.diagnostics.len() == before
            && (self.pattern_terminator()
                || self.pattern_when()
                || (!self.can_start_expression_at(self.position)
                    && !self.at_relation()
                    && self.current_punctuator() != Some(Punctuator::OpenBrace))
                || matches!(
                    self.current_punctuator(),
                    Some(Punctuator::Plus | Punctuator::Minus | Punctuator::Ampersand | Punctuator::Caret)
                ));
        self.position = start;
        self.diagnostics.truncate(before);
        !old_name
    }

    /// Look only at the outer level. An operator in a nested switch
    /// belongs to its own arm, and the trial parse must not recurse into
    /// that switch every time an enclosing expression tests a type.
    fn pattern_connective_ahead(&mut self) -> bool {
        let start = self.position;
        let mut depth = 0;
        let found = loop {
            if matches!(self.current().kind, TokenKind::EndOfFile) {
                break false;
            }
            if depth == 0 {
                if self.pattern_terminator() || matches!(self.current_punctuator(), Some(
                    Punctuator::Semicolon | Punctuator::Question | Punctuator::QuestionQuestion
                        | Punctuator::AmpersandAmpersand | Punctuator::BarBar
                )) {
                    break false;
                }
                if self.position > start && (self.pattern_or() || self.pattern_and()
                    || self.current_punctuator() == Some(Punctuator::OpenParen))
                {
                    break true;
                }
                if self.current_punctuator() == Some(Punctuator::OpenBrace) {
                    // A switch expression owns the braces around its arms (C# 8.0 proposal,
                    // Recursive Pattern Matching, Switch Expression).
                    break self.position == start || !matches!(
                        self.tokens[self.position - 1].kind,
                        TokenKind::Keyword(super::Keyword::Switch)
                    );
                }
                // The comma in `Pair<T,U>` and the question mark in `int?[]` belong to the type
                // (ECMA-334 4th ed 25.5.1, Type arguments, and 11.4, Nullable types). Let the
                // type parser find its end.
                if self.at_type_start()
                    && (self.next_is(Punctuator::LessThan) || self.next_is(Punctuator::Question))
                {
                    let head = self.position;
                    let before = self.diagnostics.len();
                    self.parse_is_target_type();
                    if self.diagnostics.len() == before && self.position > head {
                        continue;
                    }
                    self.diagnostics.truncate(before);
                    self.position = head;
                }
            }
            match self.current_punctuator() {
                Some(Punctuator::OpenParen | Punctuator::OpenBracket | Punctuator::OpenBrace) => depth += 1,
                Some(Punctuator::CloseParen | Punctuator::CloseBracket | Punctuator::CloseBrace) => depth -= 1,
                _ => {}
            }
            self.bump();
        };
        self.position = start;
        found
    }

    /// Read the elements between two delimiters, keeping an empty clause
    /// distinct from an absent one. A missing delimiter ends at the next token.
    fn parse_pattern_sequence<T>(
        &mut self,
        close: Punctuator,
        element: fn(&mut Self) -> T,
    ) -> PatternClause<T> {
        let start = self.current().span.start;
        self.bump();
        let mut elements = Vec::new();
        while self.current_punctuator() != Some(close)
            && !matches!(self.current().kind, TokenKind::EndOfFile)
        {
            elements.push(element(self));
            if !self.eat(Punctuator::Comma) {
                break;
            }
        }
        let missing = match close {
            Punctuator::CloseBracket => DiagnosticKind::TokenExpected { expected: "]" },
            Punctuator::CloseBrace => DiagnosticKind::CloseBraceExpected,
            Punctuator::CloseParen => DiagnosticKind::CloseParenExpected,
            _ => unreachable!(),
        };
        let end = self.expect(close, missing);
        PatternClause {
            span: Span::new(start, end),
            elements,
        }
    }

    fn parse_list_pattern(&mut self, position: PatternPosition) -> Pattern {
        self.gate_feature_here(Feature::ListPattern);
        let list = self.parse_pattern_sequence(Punctuator::CloseBracket, Self::parse_slice_pattern);
        let mut span = list.span;
        let designation = self.parse_simple_designation(position, &mut span);
        composite_pattern(span, PatternForm::List(list, designation))
    }

    /// Only a direct list element can start with two adjacent dots
    /// (C# 11.0 proposal, List patterns, Detailed design). The scanner reads
    /// them as the range operator's one token, `..`.
    fn parse_slice_pattern(&mut self) -> Pattern {
        let first = self.current().span;
        let dots = if self.current_punctuator() == Some(Punctuator::DotDot) {
            self.bump();
            first
        } else if self.current_punctuator() == Some(Punctuator::Dot)
            && self.next_is(Punctuator::Dot)
            && self.tokens[self.position + 1].span.start == first.end
        {
            self.bump();
            let dots = first.cover(self.current().span);
            self.bump();
            dots
        } else {
            return self.parse_pattern_or(PatternPosition::Nested);
        };
        let child = if self.pattern_terminator() {
            None
        } else {
            Some(self.parse_pattern_or(PatternPosition::Nested))
        };
        let end = child.as_ref().map_or(dots.end, pattern_end);
        composite_pattern(Span::new(dots.start, end), PatternForm::Slice(dots, child))
    }

    fn pattern_terminator(&self) -> bool {
        matches!(self.current().kind, TokenKind::EndOfFile)
            || matches!(
                self.current_punctuator(),
                Some(
                    Punctuator::Comma
                        | Punctuator::CloseBracket
                        | Punctuator::CloseBrace
                        | Punctuator::CloseParen
                        | Punctuator::EqualsGreaterThan
                        | Punctuator::Colon
                )
            )
    }

    // The grammar gives `not` higher precedence than `and`, and `and` higher
    // precedence than `or` (C# 9.0 proposal, Pattern-matching changes for C# 9.0,
    // Pattern Combinators).
    fn parse_pattern_or(&mut self, position: PatternPosition) -> Pattern {
        let start = self.current().span.start;
        let mut left = self.parse_pattern_and(position);
        while self.pattern_or() {
            let at = self.current().span;
            self.gate_feature_here(Feature::OrPattern);
            self.bump();
            let right = self.parse_pattern_and(position);
            left = composite_pattern(
                Span::new(start, pattern_end(&right)),
                PatternForm::Logical {
                    left,
                    connective: PatternConnective::Or,
                    at,
                    right,
                },
            );
        }
        left
    }

    fn parse_pattern_and(&mut self, position: PatternPosition) -> Pattern {
        let start = self.current().span.start;
        let mut left = self.parse_pattern_not(position);
        while self.pattern_and() {
            let at = self.current().span;
            self.gate_feature_here(Feature::AndPattern);
            self.bump();
            let right = self.parse_pattern_not(position);
            left = composite_pattern(
                Span::new(start, pattern_end(&right)),
                PatternForm::Logical {
                    left,
                    connective: PatternConnective::And,
                    at,
                    right,
                },
            );
        }
        left
    }

    /// Report the missing term on its own. A version error on the
    /// enclosing operator or group would obscure the syntax error.
    fn gate_pattern_operand(&mut self, feature: Feature, at: Span, before: usize) {
        if !self.diagnostics[before..].iter().any(|d| {
            matches!(
                d.kind,
                DiagnosticKind::ExpressionExpected
                    | DiagnosticKind::PatternMissing
                    | DiagnosticKind::VoidByReference
            )
        }) {
            self.gate_feature(feature, at);
        }
    }

    fn parse_pattern_not(&mut self, position: PatternPosition) -> Pattern {
        let at = self.current().span;
        if self.pattern_not()
            && (position != PatternPosition::Nested || self.starts_negated_pattern(position))
        {
            self.bump();
            if self.pattern_terminator() || self.current_punctuator() == Some(Punctuator::Semicolon) {
                let missing = Span::empty_at(self.current().span.start);
                let kind = if position == PatternPosition::Case {
                    DiagnosticKind::ExpressionExpected
                } else {
                    DiagnosticKind::PatternMissing
                };
                self.report(kind, missing);
                let child = Pattern::Constant(Box::new(Expr::new(ExprKind::Error, missing)));
                return composite_pattern(at, PatternForm::Not(at, child));
            }
            let before = self.diagnostics.len();
            let child = self.parse_pattern_not(position);
            self.gate_pattern_operand(Feature::NotPattern, at, before);
            return composite_pattern(
                at.cover(Span::empty_at(pattern_end(&child))),
                PatternForm::Not(at, child),
            );
        }
        if self.at_relation() {
            return self.parse_relational_pattern();
        }
        self.parse_pattern_primary(position)
    }

    fn at_relation(&self) -> bool {
        matches!(
            self.current_punctuator(),
            Some(Punctuator::LessThan | Punctuator::GreaterThan
                | Punctuator::LessThanEquals | Punctuator::GreaterThanEquals)
        )
    }

    /// Keep a shift in the bound. A second comparison applies to the
    /// result of the test (C# 9.0 proposal, Pattern-matching changes
    /// for C# 9.0, Relational Patterns).
    fn parse_relational_pattern(&mut self) -> Pattern {
        let at = self.current().span;
        let (operator, _) = binary_operator(self.current_punctuator().unwrap()).unwrap();
        self.bump();
        let value = Box::new(self.parse_binary(SHIFT_PRECEDENCE));
        if matches!(value.kind, ExprKind::PredefinedType(_)) {
            self.report(DiagnosticKind::ExpressionExpected, value.span);
        } else {
            self.gate_feature(Feature::RelationalPattern, Span::empty_at(at.start));
        }
        composite_pattern(at.cover(value.span), PatternForm::Relational { operator, at, value })
    }

    fn parse_pattern_primary(&mut self, position: PatternPosition) -> Pattern {
        let at = self.current().span;
        if let Some(name) = self.escaped_underscore() {
            return Pattern::Constant(Box::new(name));
        }
        if self.version >= LanguageVersion::CSharp8 && at.len() == 1 && self.pattern_underscore() {
            self.bump();
            return Pattern::Discard(at);
        }
        if self.current_punctuator() == Some(Punctuator::OpenBracket) {
            return self.parse_list_pattern(position);
        }
        if self.current_punctuator() == Some(Punctuator::OpenBrace) {
            return self.parse_recursive_pattern(position, None, None);
        }
        if self.current_punctuator() == Some(Punctuator::OpenParen) {
            return self.parse_pattern_group(position);
        }
        if self.pattern_var() {
            let start = self.position;
            self.bump();
            if self.current_punctuator() == Some(Punctuator::OpenParen)
                || self.pattern_designation_here(position)
                || position == PatternPosition::Case && self.version < LanguageVersion::CSharp8
                    && self.pattern_when() && self.next_is(Punctuator::Colon)
            {
                let designation = self.parse_pattern_designation();
                let span = at.cover(self.tokens[self.position - 1].span);
                return composite_pattern(span, PatternForm::Var(at, designation));
            }
            self.position = start;
        }
        if self.at_type_start() && !self.pattern_nameof()
            && let Some(pattern) = self.probe_pattern_head(position)
        {
            return pattern;
        }
        Pattern::Constant(Box::new(self.parse_binary(SHIFT_PRECEDENCE)))
    }

    /// A name such as `E.Member` can be a constant after `is` (ECMA-334 7th ed 6.2.5,
    /// Grammar ambiguities). It can also name a type pattern (C# 9.0 proposal,
    /// Pattern-matching changes for C# 9.0, Type Patterns). Discard diagnostics from
    /// the trial type parse when the expression parser must read it.
    fn probe_pattern_head(&mut self, position: PatternPosition) -> Option<Pattern> {
        let start = self.position;
        let before = self.diagnostics.len();
        let discard = self.pattern_underscore() && self.current().span.len() == 1;
        let ty = self.parse_pattern_target_type(position);
        if self.pattern_constant_continues(&ty) {
            self.position = start;
            self.diagnostics.truncate(before);
            return None;
        }
        if !matches!(ty.kind, TypeRefKind::Error) {
            if matches!(
                self.current_punctuator(),
                Some(Punctuator::OpenParen | Punctuator::OpenBrace)
            ) {
                let positional = (self.current_punctuator() == Some(Punctuator::OpenParen))
                    .then(|| self.parse_positional_clause());
                return Some(self.parse_recursive_pattern(position, Some(ty), positional));
            }
            if self.pattern_designation_here(position) {
                return Some(self.parse_typed_designation(ty));
            }
            if discard && self.position == start + 1 {
                self.gate_feature(Feature::SwitchExpression, ty.span);
                return Some(Pattern::Discard(ty.span));
            }
            if self.unambiguous_pattern_type(&ty) {
                return Some(self.gate_type_pattern(ty));
            }
        }
        self.position = start;
        self.diagnostics.truncate(before);
        None
    }

    /// In `x is not K ? y.M : z`, the negation ends at `K` (C# 9.0 proposal,
    /// Pattern-matching changes for C# 9.0, Pattern Combinators). The name after the
    /// question mark starts the true branch (ECMA-334 2nd ed 14.12, Conditional
    /// operator). Look for its colon before accepting that name as a designation on a
    /// nullable type.
    pub(super) fn parse_pattern_target_type(&mut self, position: PatternPosition) -> TypeRef {
        let ty = self.parse_is_target_type();
        if position == PatternPosition::TypeTest
            && matches!(ty.kind, TypeRefKind::Nullable(_))
            && matches!(self.current().kind, TokenKind::Identifier(_))
        {
            self.position -= 1;
            if !self.named_nullable_suffix_here()
                && let TypeRefKind::Nullable(inner) = ty.kind
            {
                return *inner;
            }
            self.position += 1;
        }
        ty
    }

    /// A single unnamed child can be a constant expression in parentheses (C# 8.0
    /// proposal, Recursive Pattern Matching, Positional Pattern). C# 9 also permits
    /// parentheses around any pattern (C# 9.0 proposal, Pattern-matching changes for
    /// C# 9.0, Parenthesized Patterns). A cast operand or an arithmetic operator can
    /// follow the closing parenthesis, so reparse the expression at the usual
    /// constant precedence.
    fn parse_pattern_group(&mut self, position: PatternPosition) -> Pattern {
        let start = self.position;
        let before = self.diagnostics.len();
        let mut clause = self.parse_positional_clause();
        if clause.elements.len() == 1
            && clause.elements[0].member.is_none()
            && self.current_punctuator() != Some(Punctuator::OpenBrace)
        {
            let ambiguous = (self.pattern_and() || self.pattern_or())
                && self.can_start_expression_at(self.position + 1)
                && matches!(
                    self.tokens[self.position + 1].kind,
                    TokenKind::Punctuator(op) if binary_operator(op).is_some()
                );
            if ambiguous && self.version >= LanguageVersion::CSharp8 {
                return self.parse_group_designation(position, clause, before);
            }
            // A designation after a single subpattern identifies a
            // positional clause unless the parentheses start a cast
            // (C# 8.0 proposal, Recursive Pattern Matching, Positional Pattern).
            let designation = self.pattern_designation_here(position);
            let cast_name = self.version < LanguageVersion::CSharp8
                && (ambiguous
                    || position == PatternPosition::Case
                        && self.pattern_when()
                        && self.cast_operand_here());
            if (designation || cast_name) && self.pattern_starts_with_cast(start) {
                self.position = start;
                self.diagnostics.truncate(before);
                return Pattern::Constant(Box::new(self.parse_binary(SHIFT_PRECEDENCE)));
            }
            if designation {
                return self.parse_recursive_pattern(position, None, Some(clause));
            }
            let inner = clause.elements.pop().unwrap().pattern;
            if position == PatternPosition::Case
                && self.version >= LanguageVersion::CSharp8
                && self.pattern_when()
                && self.next_is(Punctuator::Colon)
            {
                self.diagnostics.truncate(before);
                self.bump();
                self.report(DiagnosticKind::ExpressionExpected, self.current().span);
                return Pattern::Constant(Box::new(Expr::new(ExprKind::Error, clause.span)));
            }
            if self.version < LanguageVersion::CSharp8 && matches!(inner, Pattern::Discard(_)) {
                // Try the parenthesized constant expression before reporting
                // a new pattern in an old case label (ECMA-334 7th ed
                // 11.2.3, Constant pattern, and 12.23, Constant expressions).
                self.position = start;
                self.diagnostics.truncate(before);
                return Pattern::Constant(Box::new(self.parse_binary(SHIFT_PRECEDENCE)));
            }
            if (matches!(inner, Pattern::Constant(_))
                || matches!(inner, Pattern::Type(_)) && self.can_start_expression_at(self.position))
                && !self.pattern_terminator()
                && !self.pattern_and()
                && !self.pattern_or()
                && !(self.pattern_when()
                    && matches!(position, PatternPosition::Case | PatternPosition::SwitchArm)
                    && !self.next_is(Punctuator::Colon))
            {
                self.position = start;
                self.diagnostics.truncate(before);
                return Pattern::Constant(Box::new(self.parse_binary(SHIFT_PRECEDENCE)));
            }
            if let Pattern::Constant(value) = inner {
                return Pattern::Constant(Box::new(Expr::new(
                    ExprKind::Parenthesized(value),
                    clause.span,
                )));
            }
            self.gate_pattern_operand(
                Feature::ParenthesizedPattern,
                Span::empty_at(clause.span.start),
                before,
            );
            return composite_pattern(clause.span, PatternForm::Parenthesized(inner));
        }
        self.parse_recursive_pattern(position, None, Some(clause))
    }

    /// From C# 8, let `and` name the variable in `(p) and -1` as .NET's compilers do
    /// (C# 8.0 proposal, Recursive Pattern Matching, Positional Pattern). Leave the
    /// minus sign for the enclosing expression, label or arm. A binary operator that
    /// binds more tightly than `is` cannot take the test as its left operand
    /// (ECMA-334 7th ed 12.4.2, Operator precedence and associativity).
    fn parse_group_designation(
        &mut self,
        position: PatternPosition,
        clause: PatternClause<PatternElement>,
        before: usize,
    ) -> Pattern {
        let span = clause.span.cover(self.current().span);
        let designation = self.parse_pattern_designation();
        if position != PatternPosition::TypeTest {
            self.diagnostics.truncate(before);
        } else if self.current_punctuator().and_then(binary_operator)
            .is_some_and(|(_, precedence)| precedence >= SHIFT_PRECEDENCE)
        {
            self.diagnostics.truncate(before);
            let token = super::token_spelling(&self.current().kind);
            self.report(DiagnosticKind::UnexpectedToken { token }, self.current().span);
        }
        composite_pattern(
            span,
            PatternForm::Recursive {
                ty: None,
                positional: Some(clause),
                properties: None,
                designation: Some(designation),
            },
        )
    }

    /// In an older label, `when` can supply the operand of a cast
    /// (ECMA-334 2nd ed 14.15, Constant expressions). Keep a guard
    /// such as `(N) when +x > 0` if the comparison follows the sum
    /// (ECMA-334 7th ed 13.8.3, The switch statement).
    fn cast_operand_here(&mut self) -> bool {
        let start = self.position;
        let before = self.diagnostics.len();
        self.bump();
        let operand = match self.current_punctuator().and_then(binary_operator) {
            Some((_, precedence)) if precedence >= SHIFT_PRECEDENCE => {
                self.bump();
                self.parse_binary(SHIFT_PRECEDENCE);
                self.pattern_when() || self.current_punctuator() == Some(Punctuator::Colon)
            }
            Some(_) => true,
            None => self.pattern_when(),
        };
        self.position = start;
        self.diagnostics.truncate(before);
        operand
    }

    fn pattern_starts_with_cast(&mut self, start: usize) -> bool {
        let after = self.position;
        let before = self.diagnostics.len();
        self.position = start + 1;
        let target = self.parse_type();
        let cast = !matches!(target.kind, TypeRefKind::Error)
            && self.position + 1 == after
            && self.diagnostics.len() == before;
        self.position = after;
        self.diagnostics.truncate(before);
        cast
    }

    fn parse_positional_clause(&mut self) -> PatternClause<PatternElement> {
        let clause = self.parse_pattern_sequence(Punctuator::CloseParen, Self::parse_pattern_element);
        if self.position >= 2
            && matches!(self.tokens[self.position - 2].kind, TokenKind::Punctuator(Punctuator::Comma))
            && matches!(self.tokens[self.position - 1].kind, TokenKind::Punctuator(Punctuator::CloseParen))
        {
            self.report(DiagnosticKind::PatternMissing, self.tokens[self.position - 1].span);
        }
        clause
    }

    fn parse_recursive_pattern(
        &mut self,
        position: PatternPosition,
        ty: Option<TypeRef>,
        positional: Option<PatternClause<PatternElement>>,
    ) -> Pattern {
        let properties = (self.current_punctuator() == Some(Punctuator::OpenBrace)).then(|| {
            self.parse_pattern_sequence(Punctuator::CloseBrace, Self::parse_property_element)
        });
        let mut span = match (&positional, &properties) {
            (Some(a), Some(b)) => a.span.cover(b.span),
            (Some(c), None) | (None, Some(c)) => c.span,
            (None, None) => unreachable!(),
        };
        if let Some(ty) = &ty {
            span = ty.span.cover(span);
        }
        self.gate_feature(Feature::SwitchExpression, Span::empty_at(span.start));
        let designation = self.parse_simple_designation(position, &mut span);
        composite_pattern(
            span,
            PatternForm::Recursive {
                ty,
                positional,
                properties,
                designation,
            },
        )
    }

    /// A member path holds a name between each two dots, so `{ Next..N: 3 }`, which the scanner
    /// reads with the range operator's `..`, is `Next.`, a missing identifier and `.N`. csc reports
    /// the missing identifier (CS1001) at the second dot and does not read the path as a range.
    /// Looks ahead only: nothing is consumed.
    fn report_empty_path_segments(&mut self) {
        let mut index = self.position;
        let mut doubled = Vec::new();
        while matches!(self.tokens[index].kind, TokenKind::Identifier(_)) && index + 1 < self.tokens.len() {
            index += 1;
            match &self.tokens[index].kind {
                TokenKind::Punctuator(Punctuator::Dot) => index += 1,
                TokenKind::Punctuator(Punctuator::DotDot) => {
                    doubled.push(self.tokens[index].span);
                    index += 1;
                }
                TokenKind::Punctuator(Punctuator::Colon) => {
                    for dots in doubled {
                        self.report(DiagnosticKind::IdentifierExpected, Span::new(dots.start + 1, dots.end));
                    }
                    return;
                }
                _ => return,
            }
            if index >= self.tokens.len() {
                return;
            }
        }
    }

    fn parse_property_element(&mut self) -> PatternElement {
        let start = self.position;
        let before = self.diagnostics.len();
        if self.pattern_not() && (self.next_is(Punctuator::Colon) || self.next_is(Punctuator::Dot))
        {
            // Recover at the separator so the rest of the clause keeps its delimiters.
            self.report(
                DiagnosticKind::ExpressionExpected,
                self.tokens[self.position + 1].span,
            );
        }
        self.report_empty_path_segments();
        let element = self.parse_pattern_element();
        if let Some(member) = &element.member {
            // Earlier versions can stop at the recursive or relational
            // pattern gate. Otherwise let the binder report the version
            // error alongside errors in the member path.
            if self.version < LanguageVersion::CSharp9 && member.path.len() > 1 {
                self.gate_pattern_operand(Feature::ExtendedPropertyPatterns, member.colon, before);
            }
        } else if self.current_punctuator() == Some(Punctuator::Colon) {
            if self.diagnostics.len() == before {
                self.report_invalid_property_name(start);
            }
            self.bump();
            return PatternElement {
                member: None,
                pattern: self.parse_pattern_or(PatternPosition::Nested),
            };
        }
        element
    }

    /// A parenthesized pattern ends before the dot, so the next
    /// subpattern needs a comma. An expression such as `A?.B` cannot
    /// name a member path (C# 10.0 proposal, Extended property patterns,
    /// Detailed design).
    fn report_invalid_property_name(&mut self, start: usize) {
        if matches!(
            self.tokens[start].kind,
            TokenKind::Punctuator(Punctuator::OpenParen)
        ) {
            let colon = self.position;
            self.position = start;
            self.skip_balanced(Punctuator::OpenParen, Punctuator::CloseParen);
            let dot = self.position;
            self.position = colon;
            if dot + 1 < colon
                && matches!(
                    self.tokens[dot].kind,
                    TokenKind::Punctuator(Punctuator::Dot)
                )
            {
                for index in [dot, dot + 1] {
                    self.report(
                        DiagnosticKind::TokenExpected { expected: "," },
                        self.tokens[index].span,
                    );
                }
                return;
            }
        }
        self.gate_feature_here(Feature::ExtendedPropertyPatterns);
        self.report(
            DiagnosticKind::InvalidPropertyPatternName,
            self.tokens[start].span,
        );
    }

    fn parse_pattern_element(&mut self) -> PatternElement {
        let start = self.position;
        let mut path = Vec::new();
        while let TokenKind::Identifier(text) = &self.current().kind {
            path.push(Identifier {
                text: text.clone(),
                span: self.current().span,
            });
            self.bump();
            let colon = self.current().span;
            if self.eat(Punctuator::Colon) {
                return PatternElement {
                    member: Some(PatternMember { path, colon }),
                    pattern: self.parse_pattern_or(PatternPosition::Nested),
                };
            }
            if !self.eat(Punctuator::Dot) {
                break;
            }
        }
        self.position = start;
        PatternElement {
            member: None,
            pattern: self.parse_pattern_or(PatternPosition::Nested),
        }
    }

    fn pattern_designation_here(&mut self, position: PatternPosition) -> bool {
        if !matches!(self.current().kind, TokenKind::Identifier(_)) {
            return false;
        }
        if self.pattern_when() {
            return matches!(position, PatternPosition::Nested | PatternPosition::TypeTest);
        }
        if !self.pattern_and() && !self.pattern_or() {
            return true;
        }
        // In an older case label the identifier before the guard names
        // the variable (ECMA-334 7th ed 13.8.3, The switch statement).
        if position == PatternPosition::Case && self.version < LanguageVersion::CSharp8 {
            let start = self.position;
            self.bump();
            let guard = self.pattern_when();
            self.position = start;
            if guard {
                return true;
            }
        }
        // In `[int and]` the closing bracket leaves no right operand.
        // Keep the name as a designation in that case (C# 9.0 proposal,
        // Pattern-matching changes for C# 9.0, Pattern Combinators).
        !self.can_start_expression_at(self.position + 1)
            && !matches!(
                self.tokens.get(self.position + 1).map(|t| &t.kind),
                Some(TokenKind::Punctuator(
                    Punctuator::OpenBrace
                        | Punctuator::OpenBracket
                        | Punctuator::LessThan
                        | Punctuator::GreaterThan
                        | Punctuator::LessThanEquals
                        | Punctuator::GreaterThanEquals
                ))
            )
    }

    fn parse_simple_designation(
        &mut self,
        position: PatternPosition,
        span: &mut Span,
    ) -> Option<PatternDesignation> {
        if !self.pattern_designation_here(position) {
            return None;
        }
        *span = span.cover(self.current().span);
        Some(self.parse_pattern_designation())
    }

    fn parse_pattern_designation(&mut self) -> PatternDesignation {
        if self.current_punctuator() == Some(Punctuator::OpenParen) {
            self.gate_feature_here(Feature::SwitchExpression);
            let clause = self.parse_pattern_sequence(
                Punctuator::CloseParen,
                Self::parse_pattern_designation,
            );
            if self.position >= 2
                && matches!(self.tokens[self.position - 2].kind, TokenKind::Punctuator(Punctuator::Comma))
                && matches!(self.tokens[self.position - 1].kind, TokenKind::Punctuator(Punctuator::CloseParen))
            {
                self.report(DiagnosticKind::IdentifierExpected, self.tokens[self.position - 1].span);
            }
            return PatternDesignation::Tuple(clause);
        }
        let span = self.current().span;
        match self.parse_designation_name() {
            Some(id) => PatternDesignation::Name(id),
            None => PatternDesignation::Discard(span),
        }
    }
}
