//! A projection carries its previous input in one member and the new
//! range variable in another (C# 3.0 spec 7.15.2.7, Transparent identifiers).

use super::*;
use crate::ast::query::QueryUse;
use crate::ast::{PatternDesignation, PatternForm};
use alloc::{format, vec};

mod statements;

pub(super) struct RangeScope {
    names: Vec<Identifier>,
    // Each entry names the parameter after one more projection. The first
    // entry is the original range variable.
    parameters: Vec<Identifier>,
}

impl RangeScope {
    pub(super) fn new(first: Identifier) -> Self {
        Self {
            names: vec![first.clone()],
            parameters: vec![first],
        }
    }

    pub(super) fn parameter(&self) -> &Identifier {
        self.parameters.last().unwrap()
    }

    pub(super) fn project(&mut self, name: Identifier) {
        // The offset also distinguishes nested queries at the same depth.
        let text = format!("<>query{}", name.span.start).into_boxed_str();
        self.parameters.push(Identifier {
            text,
            span: name.span,
        });
        self.names.push(name);
    }

    pub(super) fn contains(&self, name: &Identifier) -> bool {
        self.names.iter().any(|n| n.text == name.text)
    }

    fn access(&self, name: &str, span: Span) -> Option<Expr> {
        let last = self.parameters.len() - 1;
        if last == 0 {
            return None;
        }
        let index = self.names.iter().rposition(|n| n.text.as_ref() == name)?;
        let mut result = Expr::name(self.parameter().text.clone(), span);
        // The first two variables share the innermost pair. Every
        // subsequent pair wraps the preceding one in its first member.
        for field in self.parameters[index.max(1)..last]
            .iter()
            .rev()
            .chain([&self.names[index]])
        {
            let name = Identifier {
                text: field.text.clone(),
                span,
            };
            result = Expr::new(
                ExprKind::MemberAccess {
                    receiver: Box::new(result),
                    name,
                },
                span,
            );
        }
        Some(result)
    }

    pub(super) fn rewrite(
        &self,
        uses: &mut Vec<QueryUse>,
        value: &mut Expr,
        second: Option<&Identifier>,
    ) {
        Rewriter::new(self, uses, second, None).expr(value);
    }

    pub(super) fn rewrite_key(
        &self,
        uses: &mut Vec<QueryUse>,
        value: &mut Expr,
        opposite: &Self,
        right: bool,
    ) {
        Rewriter::new(self, uses, None, Some((opposite, right))).expr(value);
    }
}

struct Rewriter<'a> {
    scope: &'a RangeScope,
    uses: &'a mut Vec<QueryUse>,
    second: Option<&'a Identifier>,
    opposite: Option<(&'a RangeScope, bool)>,
    hidden: Vec<Box<str>>,
    in_function: bool,
}

impl<'a> Rewriter<'a> {
    fn new(
        scope: &'a RangeScope,
        uses: &'a mut Vec<QueryUse>,
        second: Option<&'a Identifier>,
        opposite: Option<(&'a RangeScope, bool)>,
    ) -> Self {
        Self {
            scope,
            uses,
            second,
            opposite,
            hidden: Vec::new(),
            in_function: false,
        }
    }

    fn is_hidden(&self, name: &str) -> bool {
        self.hidden.iter().rev().any(|n| n.as_ref() == name)
    }

    fn hide(&mut self, name: &str) {
        if self.scope.names.iter().any(|n| n.text.as_ref() == name)
            || self.second.is_some_and(|n| n.text.as_ref() == name)
            || self
                .opposite
                .is_some_and(|(other, _)| other.names.iter().any(|n| n.text.as_ref() == name))
        {
            self.hidden.push(name.into());
        }
    }

    fn nested_function(&mut self, f: impl FnOnce(&mut Self)) {
        let depth = self.hidden.len();
        let outer = core::mem::replace(&mut self.in_function, true);
        f(self);
        self.in_function = outer;
        self.hidden.truncate(depth);
    }

    fn name(&mut self, expr: &mut Expr) {
        let ExprKind::Name { name, .. } = &expr.kind else {
            return;
        };
        if self.is_hidden(name) || self.second.is_some_and(|n| &n.text == name) {
            return;
        }
        if let Some(access) = self.scope.access(name, expr.span) {
            *expr = access;
        } else if let Some((other, right)) = self.opposite {
            let name = Identifier {
                text: name.clone(),
                span: expr.span,
            };
            if !self.scope.contains(&name) && other.contains(&name) {
                self.uses.push(QueryUse::OppositeKey { name, right });
            }
        }
    }

    fn target(&mut self, expr: &mut Expr, reference: Option<bool>) {
        let mut operand = &*expr;
        while let ExprKind::Parenthesized(inner) = &operand.kind {
            operand = inner;
        }
        if let ExprKind::Name { name, .. } = &operand.kind
            && !self.is_hidden(name)
        {
            let name = Identifier {
                text: name.clone(),
                span: operand.span,
            };
            if self.scope.contains(&name) || self.second.is_some_and(|p| p.text == name.text) {
                self.uses.push(match reference {
                    None => QueryUse::Write(name),
                    Some(out) => QueryUse::Reference { name, out },
                });
            }
        }
        self.expr(expr);
    }

    fn expr(&mut self, expr: &mut Expr) {
        use ExprKind::*;
        match &mut expr.kind {
            Name { .. } => self.name(expr),
            Parenthesized(value)
            | Throw(value)
            | Dereference(value)
            | AddressOf(value)
            | Checked(value)
            | Unchecked(value)
            | MakeRef(value)
            | RefType(value)
            | RefValue {
                reference: value, ..
            }
            | Cast { operand: value, .. }
            | IndexFromEnd { operand: value, .. }
            | MemberAccess {
                receiver: value, ..
            } => self.expr(value),
            ConstructedType { name, .. } => {
                if let MemberAccess { receiver, .. } = &mut name.kind {
                    self.expr(receiver);
                }
            }
            ConditionalAccess { receiver, access } => {
                self.expr(receiver);
                self.expr(access);
            }
            Invocation {
                receiver,
                arguments,
                type_arguments,
            } => {
                if type_arguments.is_empty() || !matches!(receiver.kind, Name { .. }) {
                    self.expr(receiver);
                }
                self.arguments(arguments);
            }
            ElementAccess {
                receiver,
                arguments,
            } => {
                self.expr(receiver);
                self.arguments(arguments);
            }
            ArgListCall(arguments) => self.arguments(arguments),
            Tuple { elements } => {
                for element in elements {
                    self.expr(&mut element.value);
                }
            }
            Deconstruction { targets, value, .. } => {
                self.targets(targets);
                self.expr(value);
            }
            Unary {
                operator: UnaryOperator::PreIncrement | UnaryOperator::PreDecrement,
                operand,
            }
            | PostfixUnary { operand, .. } => self.target(operand, None),
            Unary { operand, .. } => self.expr(operand),
            Await(operand) => {
                if !self.in_function {
                    self.uses.push(QueryUse::Await(expr.span));
                }
                self.expr(operand);
            }
            RefArgument {
                operand,
                position: RefPosition::Argument,
                out,
            } => self.target(operand, Some(*out)),
            RefArgument { operand, .. } => self.expr(operand),
            Binary { left, right, .. } | NullCoalescing { left, right } => {
                self.expr(left);
                self.expr(right);
            }
            Lambda {
                parameters,
                body,
                discard_parameters,
                ..
            } => self.nested_function(|this| {
                for (index, p) in parameters.iter().enumerate() {
                    if !discard_parameters.contains(&index) {
                        this.hide(&p.name);
                    }
                }
                match body.as_mut() {
                    LambdaBody::Expression(value) => this.expr(value),
                    LambdaBody::Block(block) => this.stmt(block),
                }
            }),
            AnonymousMethod { parameters, body } => self.nested_function(|this| {
                for parameter in parameters.iter().flatten() {
                    this.hide(&parameter.name);
                }
                this.stmt(body);
            }),
            Conditional {
                condition,
                when_true,
                when_false,
            } => {
                self.expr(condition);
                self.expr(when_true);
                self.expr(when_false);
            }
            Assignment { target, value, .. } => {
                self.target(target, None);
                self.expr(value);
            }
            InterpolatedString(parts) => {
                for part in parts {
                    if let InterpolationPart::Hole {
                        expression,
                        alignment,
                        ..
                    } = part
                    {
                        self.expr(expression);
                        if let Some(value) = alignment {
                            self.expr(value);
                        }
                    }
                }
            }
            StackAlloc {
                count, initializer, ..
            } => {
                if let Some(value) = count {
                    self.expr(value);
                }
                if let Some(values) = initializer {
                    self.values(values);
                }
            }
            TypeTest {
                operand, target, ..
            } => {
                self.expr(operand);
                self.pattern(target);
            }
            DeclarationExpression { name, .. } => self.hide(name),
            SwitchExpression {
                governing, arms, ..
            } => {
                self.expr(governing);
                for arm in arms {
                    let depth = self.hidden.len();
                    self.pattern(&mut arm.pattern);
                    self.optional(&mut arm.guard);
                    self.expr(&mut arm.value);
                    self.hidden.truncate(depth);
                }
            }
            ObjectCreation {
                arguments,
                initializer,
                ..
            } => {
                self.arguments(arguments);
                if let Some(init) = initializer {
                    self.initializer(init);
                }
            }
            ArrayCreation {
                lengths,
                initializer,
                ..
            } => {
                self.values(lengths);
                if let Some(value) = initializer {
                    self.expr(value);
                }
            }
            ArrayInitializer(values) => self.values(values),
            Range { start, end, .. } => {
                if let Some(value) = start {
                    self.expr(value);
                }
                if let Some(value) = end {
                    self.expr(value);
                }
            }
            AnonymousObject(members) => {
                for member in members {
                    self.expr(&mut member.value);
                }
            }
            With {
                receiver,
                initializers,
                ..
            } => {
                self.expr(receiver);
                for member in initializers {
                    self.expr(&mut member.value);
                }
            }
            Query(inner) => self.expr(&mut inner.expression),
            Literal(_) | PredefinedType(_) | This | Base | ConditionalReceiver | TypeOf(_)
            | SizeOf(_) | DefaultValue(_) | ArgListHandle | Error => {}
        }
    }

    fn values(&mut self, values: &mut [Expr]) {
        for value in values {
            self.expr(value);
        }
    }

    fn optional(&mut self, value: &mut Option<Expr>) {
        if let Some(value) = value {
            self.expr(value);
        }
    }

    fn arguments(&mut self, arguments: &mut [Argument]) {
        for argument in arguments {
            self.expr(&mut argument.value);
        }
    }

    fn initializer(&mut self, list: &mut Initializer) {
        match list {
            Initializer::Object(list) => {
                for member in &mut list.members {
                    if let Some(index) = &mut member.index {
                        self.arguments(&mut index.arguments);
                    }
                    match &mut member.value {
                        MemberInitializerValue::Expression(value) => self.expr(value),
                        MemberInitializerValue::Nested(list) => self.initializer(list),
                    }
                }
            }
            Initializer::Collection(elements) => {
                for element in elements {
                    self.values(&mut element.arguments);
                }
            }
        }
    }

    fn targets(&mut self, targets: &mut [DeconstructionTarget]) {
        for target in targets {
            match target {
                DeconstructionTarget::Declaration { name, .. } => self.hide(name),
                DeconstructionTarget::Expression(value) => self.target(value, None),
                DeconstructionTarget::Nested { targets, .. } => self.targets(targets),
                DeconstructionTarget::Discard { .. } => {}
            }
        }
    }

    fn designation(&mut self, designation: &PatternDesignation) {
        match designation {
            PatternDesignation::Name(name) => self.hide(&name.text),
            PatternDesignation::Tuple(list) => {
                for element in &list.elements {
                    self.designation(element);
                }
            }
            PatternDesignation::Discard(_) => {}
        }
    }

    fn pattern(&mut self, pattern: &mut Pattern) {
        use PatternForm::*;
        match pattern {
            Pattern::Declaration { name, .. } => self.hide(name),
            Pattern::Constant(value) => self.expr(value),
            Pattern::Composite(composite) => match &mut composite.form {
                Relational { value, .. } => self.expr(value),
                Parenthesized(inner) | Not(_, inner) | Slice(_, Some(inner)) => self.pattern(inner),
                Logical { left, right, .. } => {
                    self.pattern(left);
                    self.pattern(right);
                }
                Var(_, name) => self.designation(name),
                Recursive {
                    positional,
                    properties,
                    designation,
                    ..
                } => {
                    for list in positional.iter_mut().chain(properties) {
                        for element in &mut list.elements {
                            self.pattern(&mut element.pattern);
                        }
                    }
                    if let Some(name) = designation {
                        self.designation(name);
                    }
                }
                List(list, designation) => {
                    for element in &mut list.elements {
                        self.pattern(element);
                    }
                    if let Some(name) = designation {
                        self.designation(name);
                    }
                }
                Slice(_, None) | TypedDiscard(_) => {}
            },
            Pattern::Type(_) | Pattern::Discard(_) => {}
        }
    }
}
