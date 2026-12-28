//! Bind each logical operand on the saved input and combine its tests.

use super::{Coverage, Relation, lower_pattern_test, pattern_assignment, store_pattern_variable};
use crate::bound::pattern_space::PatternValues;
use crate::bound::{
    BinaryOperator, Binder, BoundExpr, BoundExprKind, Diagnostic, DiagnosticKind, Expr, ExprKind,
    Feature, Literal, Pattern, Span, SpecialType, TypeSymbol, UnaryOperator, error_expr,
    is_default_literal, is_system_object, without_parentheses,
};
use crate::conversion::{can_cast, is_reference_type, nullable_underlying};
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::vec::Vec;
use lamella_syntax::ast::{
    CompositePattern, PatternClause, PatternConnective, PatternDesignation, PatternElement, PatternForm,
};

mod property;

struct TypedPattern {
    test: BoundExpr,
    narrowed: TypeSymbol,
    values: Option<PatternValues>,
    coverage: Coverage,
    known: Option<bool>,
}

/// Track which outcomes the caller can use. A switch needs the variable on the
/// path where the pattern succeeds. The proposal forbids declarations under `not`
/// (C# 9.0 proposal, Pattern-matching changes for C# 9.0, Variable definitions
/// and definite assignment). For `is`, allow them under leading negations as
/// .NET's compilers do. Each negation reverses the outcome that carries the
/// assignment.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PatternSite {
    Is,
    Nested,
    Forbidden,
}

impl PatternSite {
    fn nested(self) -> Self {
        if self == Self::Forbidden {
            self
        } else {
            Self::Nested
        }
    }

    fn negated(self) -> Self {
        if self == Self::Is {
            self
        } else {
            Self::Forbidden
        }
    }
}

fn strip_pattern_groups(mut pattern: &Pattern) -> &Pattern {
    while let Pattern::Composite(p) = pattern
        && let PatternForm::Parenthesized(child) = &p.form
    {
        pattern = child;
    }
    pattern
}

fn pattern_root(pattern: &CompositePattern) -> Option<&PatternForm> {
    match &pattern.form {
        PatternForm::Parenthesized(child) => match strip_pattern_groups(child) {
            Pattern::Composite(inner) => Some(&inner.form),
            _ => None,
        },
        form => Some(form),
    }
}

pub(super) fn is_conjunction(pattern: &CompositePattern) -> bool {
    matches!(
        pattern_root(pattern),
        Some(PatternForm::Logical {
            connective: PatternConnective::And,
            ..
        })
    )
}

fn is_logical_pattern(pattern: &CompositePattern) -> bool {
    matches!(
        pattern_root(pattern),
        Some(PatternForm::Not(..) | PatternForm::Logical { .. })
    )
}

fn pattern_boolean(value: bool) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Literal(Literal::Boolean(value)),
        ty: TypeSymbol::Special(SpecialType::Boolean),
    }
}

fn pattern_binary(operator: BinaryOperator, left: BoundExpr, right: BoundExpr) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Binary {
            operator,
            left: Box::new(left),
            right: Box::new(right),
            checked: false,
        },
        ty: TypeSymbol::Special(SpecialType::Boolean),
    }
}

/// Expand each tuple designation into a positional pattern. An
/// empty span marks the implicit `var` on a name, so lookup runs
/// only at a written keyword (C# 8.0 proposal, Recursive Pattern
/// Matching, Var Pattern).
fn positional_designation(clause: &PatternClause<PatternDesignation>) -> CompositePattern {
    let elements = clause.elements.iter().map(|designation| {
        let pattern = match designation {
            PatternDesignation::Discard(at) => Pattern::Discard(*at),
            PatternDesignation::Name(id) => Pattern::Composite(Box::new(CompositePattern {
                span: id.span,
                form: PatternForm::Var(Span::empty_at(id.span.start), designation.clone()),
            })),
            PatternDesignation::Tuple(nested) => Pattern::Composite(Box::new(
                positional_designation(nested),
            )),
        };
        PatternElement { member: None, pattern }
    }).collect();
    CompositePattern {
        span: clause.span,
        form: PatternForm::Recursive {
            ty: None,
            positional: Some(PatternClause { span: clause.span, elements }),
            properties: None,
            designation: None,
        },
    }
}

/// Flatten the left-associative syntax before selecting a common type.
/// Each alternative tests the original input, even if the preceding
/// alternative narrows it (C# 9.0 proposal, Pattern-matching changes
/// for C# 9.0, Flowing type information from the left to the right of
/// `and`).
fn collect_alternatives(pattern: &CompositePattern) -> Vec<&Pattern> {
    let mut alternatives = Vec::new();
    let PatternForm::Logical { left, right, .. } = &pattern.form else {
        unreachable!("expected alternatives")
    };
    let mut pending = alloc::vec![right, left];
    while let Some(part) = pending.pop() {
        let part = strip_pattern_groups(part);
        if let Pattern::Composite(child) = part
            && let PatternForm::Logical {
                connective: PatternConnective::Or,
                left,
                right,
                ..
            } = &child.form
        {
            pending.push(right);
            pending.push(left);
        } else {
            alternatives.push(part);
        }
    }
    alternatives
}

impl Binder {
    pub(super) fn bind_logical_pattern(
        &mut self,
        operand: &Expr,
        pattern: &CompositePattern,
        is_expression: bool,
    ) -> (BoundExpr, Option<Coverage>) {
        let Some(input) = self.bind_pattern_operand(operand, pattern.span, None) else {
            return (error_expr(), None);
        };
        // Both forms of switch already have a local for the subject.
        let mut saved = None;
        let subject = if is_expression {
            let name: Box<str> = alloc::format!("<pattern-input>{}", pattern.span.start).into();
            self.declare_pattern_subject(&name, &input);
            saved = Some(name.clone());
            Expr::new(
                ExprKind::Name {
                    name,
                    verbatim: false,
                },
                operand.span,
            )
        } else {
            operand.clone()
        };
        let site = if is_expression {
            PatternSite::Is
        } else {
            PatternSite::Nested
        };
        let TypedPattern {
            test,
            values,
            coverage,
            mut known,
            ..
        } = self.bind_pattern_form(&subject, &input.ty, pattern, site);
        let range = values.and_then(|values| {
            known = known.or_else(|| values.known(&input.ty));
            values.into_relation(&input.ty)
        });
        if is_expression {
            if let Some(intervals) = &range {
                known = self
                    .relation_result(&input, intervals, operand.span)
                    .or(known);
            } else if let Some(matches) = known
                && (is_logical_pattern(pattern)
                    || !matches
                        && matches!(pattern_root(pattern), Some(PatternForm::Recursive { .. })))
            {
                let ty = input.ty.to_string().into();
                let diagnostic = if matches {
                    DiagnosticKind::InevitablePattern(ty)
                } else {
                    DiagnosticKind::ImpossiblePattern(ty)
                };
                self.report(Diagnostic::new(diagnostic, operand.span));
            }
        }
        let test = if let Some(name) = saved {
            let test = self.use_pattern_local(&name, &input, test, pattern.span);
            let (slot, store) = pattern_assignment(name, input);
            lower_pattern_test(alloc::vec![slot], alloc::vec![store], test, known)
        } else {
            lower_pattern_test(Vec::new(), Vec::new(), test, known)
        };
        (test, Some(range.map_or(coverage, Coverage::Relation)))
    }

    fn bind_alternatives(
        &mut self,
        subject: &Expr,
        ty: &TypeSymbol,
        pattern: &CompositePattern,
    ) -> TypedPattern {
        let mut tests = Vec::new();
        let mut types = Vec::new();
        let mut alternatives = Vec::new();
        let mut choices = Vec::new();
        let mut known = Some(false);
        for part in collect_alternatives(pattern) {
            let bound = self.bind_pattern_child(subject, ty, part, PatternSite::Forbidden);
            known = match (known, bound.known) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            };
            tests.push(bound.test);
            choices.push(bound.coverage);
            if !types.contains(&bound.narrowed) {
                types.push(bound.narrowed);
            }
            if let Some(values) = bound.values {
                alternatives.push(values);
            }
        }
        let narrowed = self.join_pattern_types(ty, &types).clone();
        let values = (alternatives.len() == tests.len())
            .then(|| PatternValues::alternatives(alternatives))
            .flatten();
        let test = tests
            .into_iter()
            .reduce(|a, b| pattern_binary(BinaryOperator::LogicalOr, a, b))
            .expect("an alternative has two operands");
        TypedPattern {
            test,
            narrowed,
            values,
            coverage: Coverage::Or(choices),
            known,
        }
    }

    fn join_pattern_types<'a>(
        &self,
        input: &'a TypeSymbol,
        types: &'a [TypeSymbol],
    ) -> &'a TypeSymbol {
        types
            .iter()
            .find(|to| {
                types.iter().all(|from| {
                    from == *to
                        || is_reference_type(self.model(), to)
                            && self.builtin_implicit_conversion(from, to)
                })
            })
            .unwrap_or(input)
    }

    /// The right pattern receives the type proved by the left. Its own
    /// narrowed type flows to the next pattern (C# 9.0 proposal,
    /// Pattern-matching changes for C# 9.0, Flowing type information
    /// from the left to the right of `and`).
    fn bind_conjunction(
        &mut self,
        subject: &Expr,
        ty: &TypeSymbol,
        pattern: &CompositePattern,
        site: PatternSite,
    ) -> TypedPattern {
        let PatternForm::Logical {
            left, right, at, ..
        } = &pattern.form
        else {
            unreachable!("expected a conjunction")
        };
        let site = site.nested();
        let left = self.bind_pattern_child(subject, ty, left, site);
        let right = if left.narrowed == *ty || left.narrowed.is_error() {
            self.bind_pattern_child(subject, ty, right, site)
        } else {
            let name: Box<str> = alloc::format!("<pattern-right>{}", at.start).into();
            self.declare_local(&name, left.narrowed.clone());
            let value = self.conjunction_input(subject, &left.narrowed, *at);
            let value = self.positional_conjunction_input(&left.test, value);
            let (slot, store) = pattern_assignment(name.clone(), value);
            let local = Expr::new(
                ExprKind::Name {
                    name,
                    verbatim: false,
                },
                subject.span,
            );
            let mut bound = self.bind_pattern_child(&local, &left.narrowed, right, site);
            // The right operand of `and` uses the type established by the left (C# 9.0
            // proposal, Pattern-matching changes for C# 9.0, Flowing type information from
            // the left to the right of `and`). The store can unbox the input, so execute it
            // only on the successful path.
            bound.test = lower_pattern_test(
                alloc::vec![slot],
                alloc::vec![store],
                bound.test,
                bound.known,
            );
            bound
        };
        let known = match (left.known, right.known) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        };
        let values = match (left.values, right.values) {
            (Some(a), Some(b)) => a.intersect(b),
            (Some(a), None) if right.known == Some(true) => Some(a),
            (None, Some(b)) if left.known == Some(true) => Some(b),
            _ => None,
        };
        TypedPattern {
            test: pattern_binary(BinaryOperator::LogicalAnd, left.test, right.test),
            narrowed: right.narrowed,
            values,
            coverage: left.coverage.and(right.coverage),
            known,
        }
    }

    /// Read the saved input at the type established by the left pattern (C# 9.0
    /// proposal, Pattern-matching changes for C# 9.0, Flowing type information from
    /// the left to the right of `and`). This step cannot call a user-defined
    /// conversion.
    fn conjunction_input(&mut self, subject: &Expr, target: &TypeSymbol, at: Span) -> BoundExpr {
        let input = self.bind_expression(subject);
        if nullable_underlying(&input.ty) == Some(target) {
            return self.nullable_value(input, at).unwrap_or_else(error_expr);
        }
        let input = if self.is_bare_type_parameter(&input.ty) {
            self.convert(input, &TypeSymbol::Special(SpecialType::Object))
        } else {
            input
        };
        BoundExpr {
            kind: BoundExprKind::Cast {
                operand: Box::new(input),
                checked: false,
            },
            ty: target.clone(),
        }
    }

    fn bind_pattern_child(
        &mut self,
        subject: &Expr,
        ty: &TypeSymbol,
        pattern: &Pattern,
        site: PatternSite,
    ) -> TypedPattern {
        let test = match pattern {
            Pattern::Constant(value) => {
                if let Some(target) = self.constructed_pattern_type(value) {
                    let test = self.bind_type_pattern(subject, &target);
                    return self.typed_pattern_test(ty, test);
                }
                let input = self.bind_expression(subject);
                return self
                    .bind_pattern_constant(input, value)
                    .unwrap_or_else(|| TypedPattern {
                        test: error_expr(),
                        narrowed: TypeSymbol::Error,
                        values: None,
                        coverage: Coverage::Nothing,
                        known: None,
                    });
            }
            Pattern::Discard(_) => pattern_boolean(true),
            Pattern::Type(target) => {
                let test = self.bind_type_pattern(subject, target);
                return self.typed_pattern_test(ty, test);
            }
            Pattern::Declaration { ty: target, span, .. } => {
                if site == PatternSite::Forbidden {
                    self.report(Diagnostic::new(
                        DiagnosticKind::InvalidPatternVariable,
                        *span,
                    ));
                }
                let test = self.bind_switch_type_test(subject, ty, pattern, target.span);
                return self.typed_pattern_test(ty, test);
            }
            Pattern::Composite(p) => return self.bind_pattern_form(subject, ty, p, site),
        };
        TypedPattern {
            known: matches!(pattern, Pattern::Discard(_)).then_some(true),
            test,
            narrowed: ty.clone(),
            values: None,
            coverage: Coverage::Everything,
        }
    }

    /// Keep the target type for the next test in a conjunction (C# 9.0
    /// proposal, Pattern-matching changes for C# 9.0, Flowing type
    /// information from the left to the right of `and`).
    fn typed_pattern_test(&self, input: &TypeSymbol, test: BoundExpr) -> TypedPattern {
        let BoundExprKind::TypeTest { target, .. } = &test.kind else {
            return TypedPattern {
                test,
                narrowed: TypeSymbol::Error,
                values: None,
                coverage: Coverage::Nothing,
                known: None,
            };
        };
        TypedPattern {
            narrowed: target.clone(),
            known: (self.satisfies_value_type_constraint(input)
                && self.pattern_type_covers(target, input))
            .then_some(true),
            values: self.pattern_type_values(input, target),
            coverage: Coverage::Type(target.clone()),
            test: self.with_pattern_outcome(test),
        }
    }

    fn pattern_type_values(
        &self,
        input: &TypeSymbol,
        target: &TypeSymbol,
    ) -> Option<PatternValues> {
        if self.is_value_type(input) && nullable_underlying(input).is_none() {
            return None;
        }
        if is_system_object(target) || input == target && is_reference_type(self.model(), input) {
            return Some(PatternValues::null().complement());
        }
        if *target == TypeSymbol::Special(SpecialType::String) {
            return Some(PatternValues::strings());
        }
        let kind = match target {
            TypeSymbol::Special(kind) => *kind,
            _ => self.integral_constant_type(target)?,
        };
        Relation::full(target.clone(), kind).map(PatternValues::ordered)
    }

    /// A type or type alias named `var` rules out a var pattern
    /// (ECMA-334 7th ed 11.2.4, Var pattern).
    fn check_pattern_var(&mut self, at: Span) {
        let name = TypeSymbol::Named(["var".into()].into());
        let resolved = self.resolve_named_type_quietly(&name, at);
        if self.names_a_known_type(&resolved) {
            self.report(Diagnostic::new(DiagnosticKind::VarPatternNamesType, at));
        }
    }

    fn bind_pattern_form(
        &mut self,
        subject: &Expr,
        ty: &TypeSymbol,
        p: &CompositePattern,
        site: PatternSite,
    ) -> TypedPattern {
        match &p.form {
            PatternForm::TypedDiscard(target) => {
                let test = self.bind_type_pattern(subject, target);
                self.typed_pattern_test(ty, test)
            }
            PatternForm::Parenthesized(child) => self.bind_pattern_child(subject, ty, child, site),
            PatternForm::Recursive { .. } => self.bind_property_pattern(subject, ty, p, site),
            PatternForm::Logical {
                connective: PatternConnective::Or,
                ..
            } => self.bind_alternatives(subject, ty, p),
            PatternForm::Logical {
                connective: PatternConnective::And,
                ..
            } => self.bind_conjunction(subject, ty, p, site),
            PatternForm::Not(_, child) => {
                let inner = self.bind_pattern_child(subject, ty, child, site.negated());
                let test = BoundExpr {
                    kind: BoundExprKind::Unary {
                        operator: UnaryOperator::Not,
                        operand: Box::new(inner.test),
                        checked: false,
                    },
                    ty: TypeSymbol::Special(SpecialType::Boolean),
                };
                TypedPattern {
                    test,
                    narrowed: ty.clone(),
                    values: inner.values.map(PatternValues::complement),
                    coverage: Coverage::Not(Box::new(inner.coverage)),
                    known: inner.known.map(|v| !v),
                }
            }
            PatternForm::Relational { .. } | PatternForm::List(..) => {
                let (test, coverage) = self.bind_pattern_tree(subject, p, false);
                let (narrowed, values) = match &coverage {
                    Some(Coverage::Relation(r)) => {
                        (r.target.clone(), Some(PatternValues::ordered(r.clone())))
                    }
                    _ => (ty.clone(), None),
                };
                TypedPattern {
                    test,
                    narrowed,
                    values,
                    coverage: coverage.unwrap_or(Coverage::Nothing),
                    known: None,
                }
            }
            PatternForm::Var(at, designation) => {
                if !at.is_empty() {
                    self.check_pattern_var(*at);
                }
                if let PatternDesignation::Tuple(clause) = designation {
                    let positional = positional_designation(clause);
                    return self.bind_property_pattern(subject, ty, &positional, site);
                }
                let test = if let PatternDesignation::Name(id) = designation {
                    if site == PatternSite::Forbidden {
                        self.report(Diagnostic::new(
                            DiagnosticKind::InvalidPatternVariable,
                            id.span,
                        ));
                    }
                    let value = self.bind_expression(subject);
                    self.declare_expression_variable(&id.text, ty.clone(), id.span);
                    self.gate_async_ref_struct(ty, id.span);
                    if crate::bound::is_value_tuple(ty) {
                        let names = self.tuple_names_of(&value);
                        self.record_local_tuple_names(&id.text, names);
                    }
                    store_pattern_variable(id.text.clone(), value)
                } else {
                    pattern_boolean(true)
                };
                TypedPattern {
                    test,
                    narrowed: ty.clone(),
                    values: None,
                    coverage: Coverage::Everything,
                    known: Some(true),
                }
            }
            _ => {
                self.report(Diagnostic::new(
                    DiagnosticKind::FeatureNotInThisBuild {
                        feature: "this nested pattern".into(),
                        permitted_by: self.language_version,
                        instead: None,
                    },
                    p.span,
                ));
                TypedPattern {
                    test: error_expr(),
                    narrowed: TypeSymbol::Error,
                    values: None,
                    coverage: Coverage::Nothing,
                    known: None,
                }
            }
        }
    }

    /// A non-null constant can narrow a boxed input to the type of
    /// the constant (C# 9.0 proposal, Pattern-matching changes for C# 9.0,
    /// Flowing type information from the left to the right of `and`).
    fn bind_pattern_constant(&mut self, input: BoundExpr, syntax: &Expr) -> Option<TypedPattern> {
        let value = without_parentheses(syntax);
        if is_default_literal(value) {
            self.report(Diagnostic::new(
                DiagnosticKind::DefaultLiteralPattern,
                value.span,
            ));
            return None;
        }
        let bound = self.bind_expression(value);
        if let BoundExprKind::TypeReference(target) = bound.kind {
            self.gate_feature(Feature::TypePattern, syntax.span);
            let ty = input.ty.clone();
            let test = self.bind_resolved_type_pattern(input, target, false, syntax.span);
            return Some(self.typed_pattern_test(&ty, test));
        }
        if bound.ty.is_error() {
            return None;
        }
        let bound = self.constant_pattern_value(&input.ty, value, bound);
        if bound.ty == TypeSymbol::Special(SpecialType::String) && self.is_char_span(&input.ty) {
            if !self.check_span_constant(&input.ty, &bound, syntax.span) {
                return None;
            }
            let Some(Literal::String(text)) = self.constant_value(&bound) else {
                return None;
            };
            return Some(TypedPattern {
                narrowed: input.ty.clone(),
                coverage: Coverage::Constant(bound.ty.clone(), Literal::String(text.clone())),
                test: self.bind_span_constant_pattern(input, bound),
                values: Some(PatternValues::string(text)),
                known: None,
            });
        }
        let constant = self.constant_value(&bound);
        let open = self.is_bare_type_parameter(nullable_underlying(&input.ty).unwrap_or(&input.ty));
        if open && constant.is_some() && !self.check_open_constant(&input.ty, &bound, syntax.span) {
            return None;
        }
        if constant == Some(Literal::Null) {
            let narrowed = input.ty.clone();
            let input = if self.is_bare_type_parameter(&narrowed) {
                self.convert(input, &TypeSymbol::Special(SpecialType::Object))
            } else {
                input
            };
            return Some(TypedPattern {
                test: self.bind_null_pattern(input, syntax.span),
                coverage: Coverage::Constant(TypeSymbol::Special(SpecialType::Null), Literal::Null),
                values: (!self.is_value_type(&narrowed)
                    || nullable_underlying(&narrowed).is_some())
                .then(PatternValues::null),
                narrowed,
                known: None,
            });
        }
        let input = if open { self.open_constant_operand(input) } else { input };
        let target = self.relational_target(&input.ty, &bound.ty);
        if !self.assignable(&bound, &input.ty) && !self.is_bare_type_parameter(&input.ty) {
            self.report_relational_conversion(&bound, &input.ty, value);
            if input.ty != target || !can_cast(self.model(), &bound.ty, &target) {
                return None;
            }
            let range = self.recovered_relation(
                &bound,
                &constant?,
                &target,
                BinaryOperator::Equal,
                value.span,
            )?;
            return Some(TypedPattern {
                test: error_expr(),
                narrowed: target,
                values: Some(PatternValues::ordered(range)),
                coverage: Coverage::Nothing,
                known: None,
            });
        }
        if constant.is_none()
            || !(self.builtin_implicit_conversion(&bound.ty, &target)
                || self.implicit_constant_conversion(&bound, &target)
                || self.enum_from_zero(&bound, &target))
        {
            self.report(Diagnostic::new(
                self.relation_expected(&input.ty),
                syntax.span,
            ));
            return None;
        }
        let bound = self.convert(bound, &target);
        let kind = match &target {
            TypeSymbol::Special(kind) => Some(*kind),
            _ => self.integral_constant_type(&target),
        };
        let literal = self.constant_value(&bound);
        let values = literal.clone()
            .and_then(|literal| match literal {
                Literal::String(value) => Some(PatternValues::string(value)),
                _ => Relation::interval_for_relation(
                    target.clone(),
                    kind?,
                    BinaryOperator::Equal,
                    &literal,
                )
                .map(PatternValues::ordered),
            });
        let test = self.bind_typed_relation(input, BinaryOperator::Equal, bound, syntax.span, None);
        Some(TypedPattern {
            test,
            coverage: literal.map_or(Coverage::Nothing, |v| Coverage::Constant(target.clone(), v)),
            narrowed: target,
            values,
            known: None,
        })
    }
}
