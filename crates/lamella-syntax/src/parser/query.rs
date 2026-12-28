//! The parser reads a query as a sequence of clauses. A continuation
//! supplies a new source and starts another body (C# 3.0 spec 7.15,
//! Query expressions).

use super::*;
use crate::ast::query::{QueryExpansion, QueryOrigins};

mod ranges;
mod translation;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Context {
    Outside,
    Source,
    Selector,
}

struct RangeSource {
    keyword: Span,
    ty: Option<TypeRef>,
    name: Identifier,
    value: Expr,
}

struct QueryBody {
    clauses: Vec<Clause>,
    terminal: Terminal,
}

enum Clause {
    From(RangeSource),
    Let(Span, Identifier, Expr),
    Where(Span, Expr),
    Join {
        inner: RangeSource,
        outer_key: Expr,
        inner_key: Expr,
        into: Option<Identifier>,
    },
    OrderBy(Vec<(Expr, bool)>),
}

enum Terminal {
    Select(Span, Expr),
    Group(Span, Expr, Expr),
}

fn query_word(word: &str) -> bool {
    matches!(
        word,
        "from"
            | "where"
            | "join"
            | "on"
            | "equals"
            | "into"
            | "let"
            | "orderby"
            | "ascending"
            | "descending"
            | "select"
            | "group"
            | "by"
    )
}

impl Parser {
    // A declaration such as `from x;` leaves both words available as
    // names (C# 3.0 spec 7.15.1, Ambiguities in query expressions).
    pub(super) fn starts_query(&self) -> bool {
        if self.current_contextual_keyword() != Some("from") {
            return false;
        }
        let rest = &self.tokens[self.position + 1..];
        let Some(first) = rest.first() else {
            return false;
        };
        match first.kind {
            TokenKind::Identifier(_) => !matches!(
                rest.get(1).map(|t| &t.kind),
                Some(TokenKind::Punctuator(
                    Punctuator::Semicolon | Punctuator::Equals | Punctuator::Comma
                ))
            ),
            TokenKind::Punctuator(Punctuator::OpenParen) => tuple_range(rest),
            _ => predefined_type(&first.kind).is_some(),
        }
    }

    pub(super) fn query_word_at(&self, index: usize) -> bool {
        self.query != Context::Outside
            && self.tokens.get(index).is_some_and(|token| {
                matches!(&token.kind, TokenKind::Identifier(text) if query_word(text))
                    && !token.verbatim
                    && !token.formatting_precludes_keyword(self.version)
            })
    }

    // A query keyword can follow the closing angle bracket of a method
    // group (ECMA-334 7th ed 6.2.5, Grammar ambiguities). When the whole
    // query has a version error, keep the group intact for recovery.
    pub(super) fn query_type_argument_follower(&self) -> bool {
        (self.version >= LanguageVersion::CSharp7 || self.version < LanguageVersion::CSharp3)
            && self.query_word_at(self.position)
    }

    pub(super) fn query_operand(&self) -> bool {
        self.query_word_at(self.position) || self.starts_query()
    }

    pub(super) fn parse_query_operand(&mut self) -> Expr {
        if self.starts_query() {
            // The grammar through C# 7.3 lists a query as an expression
            // outside the unary grammar (C# 3.0 spec 7.17, Expression,
            // and 7.6, Unary operators). Consume the entire query so that
            // recovery stops at the end of the operand.
            if (LanguageVersion::CSharp3..LanguageVersion::CSharp8).contains(&self.version) {
                self.report(DiagnosticKind::ExpressionExpected, self.current().span);
            }
            return self.parse_query();
        }
        // Leave the delimiter in place so the next clause can consume it.
        let span = self.current().span;
        self.report(DiagnosticKind::ExpressionExpected, span);
        Expr::new(ExprKind::Error, Span::empty_at(span.start))
    }

    pub(super) fn bad_query_identifier(&mut self) -> (Box<str>, u32) {
        let span = self.current().span;
        self.report(DiagnosticKind::ExpressionExpected, span);
        (Box::from(""), span.start)
    }

    pub(super) fn query_variable_span(&self, declaration: Span) -> Span {
        if self.query == Context::Selector {
            self.tokens[self.position - 1].span
        } else {
            declaration
        }
    }

    pub(super) fn parse_query(&mut self) -> Expr {
        let outer = self.query;
        if self.query == Context::Outside {
            self.query = Context::Source;
        }
        let keyword = self.take_query_word();
        self.gate_feature(Feature::QueryExpression, keyword);
        let mut source = self.parse_range_source(keyword, false);
        let mut origins = QueryOrigins::default();
        let expression = loop {
            let Some(body) = self.parse_query_body() else {
                break Expr::new(ExprKind::Error, Span::empty_at(self.current().span.start));
            };
            let result = origins.expand_body(source, body);
            if self.current_contextual_keyword() != Some("into") {
                break result;
            }
            source = RangeSource {
                keyword: self.take_query_word(),
                ty: None,
                name: self.query_name(),
                value: result,
            };
        };
        self.query = outer;
        let span = Span::new(keyword.start, self.tokens[self.position - 1].span.end);
        Expr::new(
            ExprKind::Query(Box::new(QueryExpansion {
                expression,
                origins,
            })),
            span,
        )
    }

    fn take_query_word(&mut self) -> Span {
        let keyword = self.current().span;
        self.bump();
        keyword
    }

    fn expect_query_word(&mut self, word: &str, error: DiagnosticKind) {
        if self.current_contextual_keyword() == Some(word) {
            self.bump();
        } else {
            self.report(error, self.current().span);
        }
    }

    fn query_name(&mut self) -> Identifier {
        let span = self.current().span;
        if self.query_word_at(self.position) {
            self.report(DiagnosticKind::IdentifierExpected, span);
            self.bump();
            return Identifier {
                text: Box::from(""),
                span,
            };
        }
        let (text, _) = self.expect_declared_name();
        Identifier { text, span }
    }

    fn parse_range_source(&mut self, keyword: Span, selector: bool) -> RangeSource {
        let ty = if matches!(
            self.tokens.get(self.position + 1).map(|t| &t.kind),
            Some(TokenKind::Keyword(Keyword::In))
        ) {
            None
        } else {
            let var = self.current_contextual_keyword() == Some("var");
            let ty = self.parse_type();
            if var && matches!(&ty.kind, TypeRefKind::Name(parts) if parts.len() == 1) {
                self.report(DiagnosticKind::QueryRangeVarType, ty.span);
            }
            Some(ty)
        };
        let name = self.query_name();
        self.expect_keyword(Keyword::In, "in");
        let value = if selector {
            self.query_selector()
        } else {
            self.parse_expression()
        };
        if !selector && self.version < LanguageVersion::CSharp9 {
            // The version error stops binding. Keep the missing target
            // diagnostic on the source as well.
            let mut source = &value;
            while let ExprKind::Parenthesized(inner) = &source.kind {
                source = inner;
            }
            if matches!(source.kind, ExprKind::ObjectCreation { target: None, .. }) {
                self.report(DiagnosticKind::NoTargetTypeForNew, source.span);
            }
        }
        RangeSource {
            keyword,
            ty,
            name,
            value,
        }
    }

    fn query_selector(&mut self) -> Expr {
        let outer = core::mem::replace(&mut self.query, Context::Selector);
        let result = self.with_member_initializer(true, Self::parse_expression);
        self.query = outer;
        result
    }

    fn parse_query_body(&mut self) -> Option<QueryBody> {
        let mut clauses = Vec::new();
        let terminal = loop {
            match self.current_contextual_keyword() {
                Some("from") => {
                    let keyword = self.take_query_word();
                    clauses.push(Clause::From(self.parse_range_source(keyword, true)));
                }
                Some("where") => {
                    let keyword = self.take_query_word();
                    clauses.push(Clause::Where(keyword, self.query_selector()));
                }
                Some("let") => {
                    let keyword = self.take_query_word();
                    let name = self.query_name();
                    self.expect(
                        Punctuator::Equals,
                        DiagnosticKind::TokenExpected { expected: "=" },
                    );
                    clauses.push(Clause::Let(keyword, name, self.query_selector()));
                }
                Some("join") => clauses.push(self.parse_query_join()),
                Some("orderby") => clauses.push(self.parse_query_orderings()),
                Some("select") => {
                    let keyword = self.take_query_word();
                    break Terminal::Select(keyword, self.query_selector());
                }
                Some("group") => {
                    let keyword = self.take_query_word();
                    let element = self.query_selector();
                    self.expect_query_word("by", DiagnosticKind::QueryByExpected);
                    break Terminal::Group(keyword, element, self.query_selector());
                }
                _ => {
                    self.report(DiagnosticKind::QueryBodyIncomplete, self.current().span);
                    return None;
                }
            }
        };
        Some(QueryBody { clauses, terminal })
    }

    fn parse_query_join(&mut self) -> Clause {
        let keyword = self.take_query_word();
        let inner = self.parse_range_source(keyword, false);
        self.expect_query_word("on", DiagnosticKind::QueryOnExpected);
        let outer_key = self.query_selector();
        self.expect_query_word("equals", DiagnosticKind::QueryEqualsExpected);
        let inner_key = self.query_selector();
        let into = if self.current_contextual_keyword() == Some("into") {
            self.bump();
            Some(self.query_name())
        } else {
            None
        };
        Clause::Join {
            inner,
            outer_key,
            inner_key,
            into,
        }
    }

    fn parse_query_orderings(&mut self) -> Clause {
        self.bump();
        let mut keys = Vec::new();
        loop {
            let expression = self.query_selector();
            let descending = match self.current_contextual_keyword() {
                Some(direction @ ("ascending" | "descending")) => {
                    let descending = direction == "descending";
                    self.bump();
                    descending
                }
                _ => false,
            };
            keys.push((expression, descending));
            if !self.eat(Punctuator::Comma) {
                return Clause::OrderBy(keys);
            }
        }
    }
}

// Distinguish a call of a method named `from` from a tuple followed by
// a range name and `in`. The type parser checks the tuple itself.
fn tuple_range(tokens: &[Token]) -> bool {
    let mut depth = 0;
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::Punctuator(Punctuator::OpenParen) => depth += 1,
            TokenKind::Punctuator(Punctuator::CloseParen) => {
                depth -= 1;
                if depth == 0 {
                    let mut suffix = tokens[i + 1..].iter().skip_while(|t| {
                        matches!(
                            t.kind,
                            TokenKind::Punctuator(
                                Punctuator::Question
                                    | Punctuator::OpenBracket
                                    | Punctuator::CloseBracket
                                    | Punctuator::Comma
                            )
                        )
                    });
                    return matches!(
                        suffix.next().map(|t| &t.kind),
                        Some(TokenKind::Identifier(_))
                    ) && matches!(
                        suffix.next().map(|t| &t.kind),
                        Some(TokenKind::Keyword(Keyword::In))
                    );
                }
            }
            TokenKind::Punctuator(Punctuator::Semicolon) => break,
            _ => {}
        }
    }
    false
}
