//! A deconstructing assignment yields the converted tuple even when a
//! destination is write-only (ECMA-334 7th ed 12.21.2, Simple assignment).

use super::*;
use crate::statement::{tuple_expression_names, tuple_literal_unavailable_names};

impl Steps<'_> {
    pub(super) fn saves_part(&self, destination: &Destination) -> bool {
        self.leaves.is_some() && !matches!(destination, Destination::Nested { .. })
    }
}

impl Binder {
    /// In C# 7 through 7.3, a deconstructing assignment used as a value can
    /// declare a variable if every other target is a declaration or a simple
    /// discard (ECMA-334 7th ed 12.17, Declaration expressions, and 12.21.2,
    /// Simple assignment). From C# 8 the binder reports CS8185 for a declaration
    /// in this context.
    pub(super) fn forbidden_declaration(
        &mut self,
        targets: &[DeconstructionTarget],
        var_span: Option<Span>,
    ) -> Option<Span> {
        let at = first_declaration_span(targets, var_span)?;
        (self.language_version() >= LanguageVersion::CSharp8 || self.assigns(targets)).then_some(at)
    }

    pub(super) fn bind_assignment_result(
        &mut self,
        var_span: Option<Span>,
        targets: &[DeconstructionTarget],
        value: &Expr,
        span: Span,
    ) -> BoundExpr {
        if let Some(at) = self.forbidden_declaration(targets, var_span) {
            // Bind the variables even after this error so later reads can find them.
            self.report(Diagnostic::new(DiagnosticKind::DeclarationNotPermitted, at));
        }
        let mut statements = Vec::new();
        let mut leaves = Vec::new();
        let mark = self.diagnostic_count();
        let types = self.lower_deconstruction(targets, value, span, &mut statements, Some(&mut leaves));
        if types.is_none() || self.errors_since(mark) {
            return Self::deconstruction_sequence(statements, error_expr());
        }
        let result = self.result_tuple(targets, &mut leaves.into_iter());
        if self.in_async_function() {
            return async_result(statements, result);
        }
        Self::deconstruction_sequence(statements, result)
    }

    /// The binder converts a written element as it binds it. An extracted
    /// part still needs the conversion. Both the store and the result use
    /// the same copy, so a setter cannot change the value of another leaf.
    pub(super) fn save_leaf(
        &mut self,
        destination: Destination,
        value: BoundExpr,
        written: Option<&Expr>,
        steps: &mut Steps,
    ) -> TypeSymbol {
        let (target, ty, span, declares) = match destination {
            Destination::Existing { target, span, is_new } => {
                let ty = target.ty.clone();
                (Some(target), ty, span, is_new)
            }
            Destination::Declared { name, name_span, ty, span } => {
                let target = if let Some(ty) = ty {
                    self.declare_typed(&ty, &name, name_span, steps)
                } else {
                    self.declare_inferred(&name, name_span, span, written, &value);
                    BoundExpr { ty: value.ty.clone(), kind: BoundExprKind::Local(name) }
                };
                let ty = target.ty.clone();
                (Some(target), ty, span, true)
            }
            Destination::Refused { target, ty, span } => (Some(target), ty, span, false),
            Destination::Discard { ty, span } => (None, ty.unwrap_or_else(|| value.ty.clone()), span, false),
            Destination::Nested { .. } => return TypeSymbol::Error,
        };
        let (value, at, stage) = match written {
            Some(expr) => (value, expr.span, Stage::Elements),
            None => (self.convert_part(value, &ty, span), span, Stage::Converted),
        };
        let saved = if declares {
            // The emitter recognizes the first store to a new variable by
            // the name of its initializer, even when the value is constant.
            let name = holder_name(span, "$init");
            self.spill(name.clone(), ty.clone(), value, at, steps.at(stage));
            BoundExpr { ty: ty.clone(), kind: BoundExprKind::Local(name) }
        } else {
            self.hold(value, at, stage, steps)
        };
        if let Some(target) = target {
            steps.stores.push(store(target, saved.clone(), at));
        }
        if let Some(leaves) = &mut steps.leaves {
            leaves.push(BoundExpr { ty: ty.clone(), ..saved });
        }
        ty
    }

    /// A pair of nested targets consumes two leaves. A single target of
    /// tuple type consumes one leaf, whatever its arity.
    fn result_tuple(
        &mut self,
        targets: &[DeconstructionTarget],
        leaves: &mut impl Iterator<Item = BoundExpr>,
    ) -> BoundExpr {
        let elements: Vec<_> = targets.iter().map(|target| match target {
            DeconstructionTarget::Nested { targets, .. } => self.result_tuple(targets, leaves),
            _ => leaves.next().unwrap_or_else(error_expr),
        }).collect();
        let types: Vec<_> = elements.iter().map(|e| e.ty.clone()).collect();
        let ty = self.name_result(crate::bind::value_tuple(&types), targets);
        self.tuple_creation(&ty, elements)
    }

    /// Project only the names of the destinations. The tuple binder
    /// handles repeated names and names reserved for other positions.
    fn name_result(&mut self, ty: TypeSymbol, targets: &[DeconstructionTarget]) -> TypeSymbol {
        let projections: Vec<_> = targets.iter().map(|target| {
            let value = match target {
                DeconstructionTarget::Declaration { name, name_span, .. } => name_expr(name, *name_span),
                DeconstructionTarget::Expression(expr) if !self.names_a_discard(expr) => {
                    match &without_parentheses(expr).kind {
                        ExprKind::Name { name, .. } => name_expr(name, expr.span),
                        ExprKind::MemberAccess { name, .. } => name_expr(&name.text, name.span),
                        _ => Expr::new(ExprKind::Error, expr.span),
                    }
                }
                _ => Expr::new(ExprKind::Error, Span::empty_at(0)),
            };
            TupleElementExpr { name: None, value }
        }).collect();
        let version = self.language_version();
        if version == LanguageVersion::CSharp7 {
            let tuple = Expr::new(ExprKind::Tuple { elements: projections }, Span::empty_at(0));
            ty.with_unavailable_projections(tuple_literal_unavailable_names(&tuple, version))
        } else {
            ty.with_tuple_element_names(tuple_expression_names(&projections, version))
        }
    }
}

/// Keep the inputs in sequence temporaries, which the state machine can
/// save across suspension. Recreate their named locals where the remaining
/// conversions and stores need them. A call of Deconstruct can return void,
/// so it must run as an effect even if its receiver comes from an await.
fn async_result(mut statements: Vec<BoundStmt>, result: BoundExpr) -> BoundExpr {
    let mut holders = BTreeSet::new();
    let mut inputs = BTreeSet::new();
    for (index, statement) in statements.iter().enumerate() {
        if let BoundStmtKind::Local { declarators, .. } = &statement.kind {
            for local in declarators {
                if let Some(value) = &local.initializer {
                    let mut reads = BTreeSet::new();
                    collect_uses(value, &mut reads);
                    if reads.is_disjoint(&holders) {
                        inputs.insert(index);
                    }
                }
                holders.insert(local.name.clone());
            }
        }
    }
    let Some(last) = inputs.last() else {
        return Binder::deconstruction_sequence(statements, result);
    };
    let mut scopes = Vec::new();
    let mut operands = Vec::new();
    let mut temps = Vec::new();
    let mut restore = Vec::new();
    for (index, mut statement) in statements.drain(..=*last).enumerate() {
        let mut value = match &mut statement.kind {
            BoundStmtKind::Local { declarators, .. } => {
                let Some(value) = declarators[0].initializer.take() else { continue };
                value
            }
            BoundStmtKind::Expression(expr) => core::mem::replace(expr, error_expr()),
            _ => continue,
        };
        if !inputs.contains(&index) {
            // An address check must run before the next input. Open a
            // scope so the check can use the array and index already
            // saved, then carry those values on to the stores.
            scopes.push(core::mem::replace(&mut operands, temps.clone()));
            let mut prefix = restore.clone();
            if value.ty.is_void() {
                prefix.push(piece(BoundStmtKind::Expression(value), statement.span));
                value = BoundExpr {
                    ty: TypeSymbol::Special(SpecialType::Boolean),
                    kind: BoundExprKind::Literal(Literal::Boolean(true)),
                };
            }
            value = Binder::deconstruction_sequence(prefix, value);
        }
        let temp = BoundExpr { ty: value.ty.clone(), kind: BoundExprKind::Temp(operands.len() as u32) };
        if let BoundStmtKind::Local { declarators, .. } = &mut statement.kind {
            declarators[0].initializer = Some(temp.clone());
            restore.push(statement);
        }
        temps.push(temp);
        operands.push(value);
    }
    scopes.push(operands);
    restore.extend(statements);
    let mut inner = Binder::deconstruction_sequence(restore, result);
    for spilled in scopes.into_iter().rev() {
        inner = BoundExpr {
            ty: inner.ty.clone(),
            kind: BoundExprKind::Sequence { spilled, value: Box::new(inner) },
        };
    }
    inner
}
