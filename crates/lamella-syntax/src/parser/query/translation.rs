//! Each reduction produces ordinary syntax before method lookup and
//! overload resolution (C# 3.0 spec 7.15.2, Query expression translation).

use super::ranges::RangeScope;
use super::*;
use crate::ast::lambda_header::LambdaHeader;
use crate::ast::query::{QueryCall, QueryRange};
use alloc::vec;

impl QueryOrigins {
    pub(super) fn expand_body(&mut self, source: RangeSource, body: QueryBody) -> Expr {
        self.declare(&source.name, false);
        let mut scope = RangeScope::new(source.name);
        let mut input = self.typed_source(source.value, source.ty, source.keyword);
        let initial = body.clauses.is_empty();
        let mut clauses = body.clauses.into_iter();
        while let Some(clause) = clauses.next() {
            let (at, method, mut arguments, second) = match clause {
                Clause::Where(at, mut predicate) => {
                    scope.rewrite(&mut self.uses, &mut predicate, None);
                    let test = selector(scope.parameter(), None, predicate);
                    input = self.call(input, "Where", at, vec![test], None);
                    continue;
                }
                Clause::OrderBy(keys) => {
                    for (index, (mut key, descending)) in keys.into_iter().enumerate() {
                        let method = match (index, descending) {
                            (0, false) => "OrderBy",
                            (0, true) => "OrderByDescending",
                            (_, false) => "ThenBy",
                            (_, true) => "ThenByDescending",
                        };
                        let at = key.span;
                        scope.rewrite(&mut self.uses, &mut key, None);
                        let argument = selector(scope.parameter(), None, key);
                        input = self.call(input, method, at, vec![argument], None);
                    }
                    continue;
                }
                Clause::Let(at, name, mut value) => {
                    self.declare(&name, scope.contains(&name));
                    scope.rewrite(&mut self.uses, &mut value, None);
                    let pair = projection(scope.parameter(), &name, value);
                    let argument = selector(scope.parameter(), None, pair);
                    scope.project(name.clone());
                    input = self.call(input, "Select", at, vec![argument], Some(name));
                    continue;
                }
                Clause::From(mut inner) => {
                    self.declare(&inner.name, scope.contains(&inner.name));
                    scope.rewrite(&mut self.uses, &mut inner.value, None);
                    let collection = self.typed_source(inner.value, inner.ty, inner.keyword);
                    let argument = selector(scope.parameter(), None, collection);
                    (inner.keyword, "SelectMany", vec![argument], inner.name)
                }
                Clause::Join {
                    inner,
                    mut outer_key,
                    mut inner_key,
                    into,
                } => {
                    self.declare(&inner.name, scope.contains(&inner.name));
                    let at = inner.keyword;
                    let collection = self.typed_source(inner.value, inner.ty, at);
                    let other = RangeScope::new(inner.name.clone());
                    scope.rewrite_key(&mut self.uses, &mut outer_key, &other, false);
                    other.rewrite_key(&mut self.uses, &mut inner_key, &scope, true);
                    let left = selector(scope.parameter(), None, outer_key);
                    let right = selector(&inner.name, None, inner_key);
                    let (method, second) = match into {
                        Some(group) => {
                            self.declare(&group, scope.contains(&group));
                            ("GroupJoin", group)
                        }
                        None => ("Join", inner.name),
                    };
                    (at, method, vec![collection, left, right], second)
                }
            };

            // A final select supplies the result selector directly. If more
            // clauses follow, pass both values on to them (C# 3.0 spec
            // 7.15.2.4, From, let, where, join and orderby clauses).
            if clauses.len() == 0
                && let Terminal::Select(_, mut result) = body.terminal
            {
                scope.rewrite(&mut self.uses, &mut result, Some(&second));
                arguments.push(selector(scope.parameter(), Some(&second), result));
                return self.call(input, method, at, arguments, None);
            }
            let pair = projection(scope.parameter(), &second, read(&second));
            arguments.push(selector(scope.parameter(), Some(&second), pair));
            scope.project(second);
            input = self.call(input, method, at, arguments, None);
        }

        let identity = |e: &Expr| matches!(&e.kind, ExprKind::Name { name, .. } if name == &scope.parameter().text);
        match body.terminal {
            // The first projection is required even for an identity query
            // (C# 3.0 spec 7.15.2.3, Degenerate query expressions).
            Terminal::Select(_, value) if !initial && identity(&value) => input,
            Terminal::Select(at, mut value) => {
                scope.rewrite(&mut self.uses, &mut value, None);
                let argument = selector(scope.parameter(), None, value);
                self.call(input, "Select", at, vec![argument], None)
            }
            Terminal::Group(at, mut element, mut key) => {
                scope.rewrite(&mut self.uses, &mut key, None);
                let mut arguments = vec![selector(scope.parameter(), None, key)];
                if !identity(&element) {
                    scope.rewrite(&mut self.uses, &mut element, None);
                    arguments.push(selector(scope.parameter(), None, element));
                }
                self.call(input, "GroupBy", at, arguments, None)
            }
        }
    }

    fn declare(&mut self, name: &Identifier, duplicate: bool) {
        self.ranges.push(QueryRange {
            name: name.clone(),
            duplicate,
        });
    }

    fn typed_source(&mut self, value: Expr, ty: Option<TypeRef>, at: Span) -> Expr {
        let Some(ty) = ty else { return value };
        let call = QueryCall {
            method: "Cast",
            at,
            source: value.span,
            arguments: Vec::new(),
            binding: None,
        };
        self.invocation(call, value, vec![ty], Vec::new())
    }

    fn call(
        &mut self,
        input: Expr,
        method: &'static str,
        at: Span,
        arguments: Vec<Expr>,
        binding: Option<Identifier>,
    ) -> Expr {
        let call = QueryCall {
            method,
            at,
            source: input.span,
            arguments: arguments.iter().map(|a| a.span).collect(),
            binding,
        };
        self.invocation(call, input, Vec::new(), arguments)
    }

    fn invocation(
        &mut self,
        call: QueryCall,
        input: Expr,
        type_arguments: Vec<TypeRef>,
        arguments: Vec<Expr>,
    ) -> Expr {
        // A zero-width call distinguishes an ordering operation from
        // a written call that occupies the entire ordering key.
        let span = Span::empty_at(call.at.start);
        let name = Identifier {
            text: Box::from(call.method),
            span: call.at,
        };
        let member = ExprKind::MemberAccess {
            receiver: Box::new(input),
            name,
        };
        self.calls.push(call);
        Expr::new(
            ExprKind::Invocation {
                receiver: Box::new(Expr::new(member, span)),
                type_arguments,
                arguments: arguments.into_iter().map(Argument::positional).collect(),
            },
            span,
        )
    }
}

fn selector(first: &Identifier, second: Option<&Identifier>, value: Expr) -> Expr {
    let span = value.span;
    let parameters = core::iter::once(first)
        .chain(second)
        .map(|p| LambdaParameter {
            modifier: None,
            ty: None,
            name: p.text.clone(),
            span: p.span,
        })
        .collect();
    Expr::new(
        ExprKind::Lambda {
            parameters,
            body: Box::new(LambdaBody::Expression(value)),
            parenthesized: second.is_some(),
            is_async: false,
            arrow: span,
            discard_parameters: Box::default(),
            header: LambdaHeader::default(),
        },
        span,
    )
}

fn read(name: &Identifier) -> Expr {
    Expr::name(name.text.clone(), name.span)
}

fn projection(first: &Identifier, second: &Identifier, value: Expr) -> Expr {
    let span = value.span;
    let members = vec![
        AnonymousMember {
            name: Some(first.clone()),
            value: read(first),
        },
        AnonymousMember {
            name: Some(second.clone()),
            value,
        },
    ];
    Expr::new(ExprKind::AnonymousObject(members), span)
}
