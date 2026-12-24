//! Spilling for a `stackalloc` nested in an expression (C# 8.0) that is lowered to `localloc`.
//!
//!
//! Only the `localloc` lowering needs this; the array one (a span type with no `(void*, int)`
//! constructor) has no such constraint, and a body with no `localloc` is left untouched.

use crate::expr::EmitError;
use crate::tokens::Tokens;
use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;
use lamella_binder::statement::BoundDeclarator;
use lamella_binder::{BoundExpr, BoundExprKind, BoundStmt, BoundStmtKind, TypeSymbol};
use lamella_syntax::ast::{AssignmentOperator, BinaryOperator};
use lamella_syntax::span::Span;

/// `body` with every nested `localloc` spilled, or `None` when it holds no `localloc` at all.
pub(crate) fn spill_stackallocs(
    body: &BoundStmt,
    tokens: &Tokens,
) -> Result<Option<BoundStmt>, EmitError> {
    let mut any = false;
    crate::awaitlower::visit_stmt_exprs(body, &mut |expr| any |= is_localloc(expr));
    if !any {
        return Ok(None);
    }
    let mut spiller = Spiller { next: 0, tokens };
    let mut out = Vec::new();
    spiller.statement(body.clone(), &mut out)?;
    Ok(Some(match out.len() {
        1 => out.pop().expect("one statement"),
        _ => BoundStmt {
            span: body.span,
            kind: BoundStmtKind::Block(out),
        },
    }))
}

struct Spiller<'t> {
    next: u32,
    tokens: &'t Tokens,
}

impl Spiller<'_> {
    /// Lowers `stmt` into `out`, preceded by whatever its expressions need spilled.
    fn statement(&mut self, stmt: BoundStmt, out: &mut Vec<BoundStmt>) -> Result<(), EmitError> {
        let span = stmt.span;
        let mut kind = stmt.kind;
        match &mut kind {
            BoundStmtKind::Block(statements) => {
                *statements = self.statements(core::mem::take(statements))?;
            }
            BoundStmtKind::Expression(expr)
            | BoundStmtKind::Yield(Some(expr), _)
            | BoundStmtKind::Return(Some(expr))
            | BoundStmtKind::Throw(Some(expr))
            | BoundStmtKind::Lock {
                expression: expr, ..
            }
            | BoundStmtKind::ForEach {
                collection: expr, ..
            } => self.root(expr, span, out)?,
            BoundStmtKind::Local { ty, declarators } if declarators.len() > 1 => {
                for declarator in core::mem::take(declarators) {
                    self.statement(
                        BoundStmt {
                            span,
                            kind: BoundStmtKind::Local {
                                ty: ty.clone(),
                                declarators: alloc::vec![declarator],
                            },
                        },
                        out,
                    )?;
                }
                return Ok(());
            }
            BoundStmtKind::Local { declarators, .. } => {
                for declarator in declarators.iter_mut() {
                    if let Some(initializer) = &mut declarator.initializer {
                        self.root(initializer, span, out)?;
                    }
                }
            }
            BoundStmtKind::If { condition, .. } => self.root(condition, span, out)?,
            BoundStmtKind::Switch { expression, .. } => self.root(expression, span, out)?,
            BoundStmtKind::While { condition, .. } | BoundStmtKind::DoWhile { condition, .. } => {
                refuse_nested(condition)?;
            }
            BoundStmtKind::For {
                condition,
                iterators,
                ..
            } => {
                if let Some(condition) = condition {
                    refuse_nested(condition)?;
                }
                for iterator in iterators.iter() {
                    if let BoundStmtKind::Expression(expr) = &iterator.kind {
                        refuse_nested(expr)?;
                    }
                }
            }
            _ => {}
        }
        match &mut kind {
            BoundStmtKind::If {
                then_branch,
                else_branch,
                ..
            } => {
                self.nested(then_branch)?;
                if let Some(branch) = else_branch {
                    self.nested(branch)?;
                }
            }
            BoundStmtKind::Switch { sections, .. } => {
                for section in sections.iter_mut() {
                    section.statements = self.statements(core::mem::take(&mut section.statements))?;
                }
            }
            BoundStmtKind::For {
                initializer, iterators, body, ..
            } => {
                *initializer = self.statements(core::mem::take(initializer))?;
                *iterators = self.statements(core::mem::take(iterators))?;
                self.nested(body)?;
            }
            BoundStmtKind::Using { resource, body } => {
                *resource = self.statements(core::mem::take(resource))?;
                self.nested(body)?;
            }
            BoundStmtKind::While { body, .. }
            | BoundStmtKind::DoWhile { body, .. }
            | BoundStmtKind::ForEach { body, .. }
            | BoundStmtKind::Lock { body, .. }
            | BoundStmtKind::Try { body, .. }
            | BoundStmtKind::Labeled { body, .. }
            | BoundStmtKind::Checked(body)
            | BoundStmtKind::Unchecked(body) => self.nested(body)?,
            _ => {}
        }
        out.push(BoundStmt { span, kind });
        Ok(())
    }

    fn statements(&mut self, statements: Vec<BoundStmt>) -> Result<Vec<BoundStmt>, EmitError> {
        let mut out = Vec::with_capacity(statements.len());
        for stmt in statements {
            self.statement(stmt, &mut out)?;
        }
        Ok(out)
    }

    /// A statement in a position that holds exactly one -- a branch, a loop body -- lowered, and
    /// wrapped in a block when its spills made it several.
    fn nested(&mut self, stmt: &mut Box<BoundStmt>) -> Result<(), EmitError> {
        let span = stmt.span;
        let taken = core::mem::replace(
            &mut **stmt,
            BoundStmt {
                span,
                kind: BoundStmtKind::Empty,
            },
        );
        let mut out = Vec::new();
        self.statement(taken, &mut out)?;
        **stmt = match out.len() {
            1 => out.pop().expect("one statement"),
            _ => BoundStmt {
                span,
                kind: BoundStmtKind::Block(out),
            },
        };
        Ok(())
    }

    /// A statement's expression, which starts on an empty stack: left alone when every `localloc`
    /// in it is reached with nothing pushed before it, else spilled into `out`.
    fn root(&mut self, expr: &mut BoundExpr, span: Span, out: &mut Vec<BoundStmt>) -> Result<(), EmitError> {
        if holds(expr) && !reached_empty(expr) {
            self.hoist(expr, span, out)?;
        }
        Ok(())
    }

    /// Rewrites `expr` so that each `localloc` in it is built into a temporary by a statement in
    /// `out`, after every operand evaluated before it has been spilled there too, in order.
    fn hoist(&mut self, expr: &mut BoundExpr, span: Span, out: &mut Vec<BoundStmt>) -> Result<(), EmitError> {
        if !holds(expr) {
            return Ok(());
        }
        if is_localloc(expr) {
            self.spill(expr, span, out);
            return Ok(());
        }
        if let BoundExprKind::Sequence { spilled, value } = &mut expr.kind
            && let [saved, named @ ..] = &mut spilled[..]
        {
            if let BoundExprKind::Call { callee, arguments, .. } = &mut value.kind
                && let BoundExprKind::MethodGroup { receiver, .. } = &callee.kind
                && crate::expr::is_value_type(&receiver.ty, self.tokens)
                && let Some(target) = saved_receiver(receiver, saved)
            {
                // Evaluate a call that supplies a copy now. For a variable
                // keep its location until the call reads the receiver.
                self.hoist(target, span, out)?;
                if matches!(receiver.kind, BoundExprKind::Temp(0))
                    && matches!(target.kind, BoundExprKind::Dereference { .. })
                {
                    self.spill(target, span, out);
                } else {
                    self.spill_input(target, span, out);
                }
                let written = if named.is_empty() { &mut arguments[..] } else { named };
                let mut operands: Vec<_> = written.iter_mut().map(Operand::value).collect();
                return self.hoist_operands(&mut operands, span, out);
            }
            if named.is_empty()
                && let BoundExprKind::Sequence { spilled: stores, value: result } = &mut value.kind
                && matches!(stores.last().map(|e| &e.kind), Some(BoundExprKind::Temp(0)))
                && matches!(result.kind, BoundExprKind::Temp(i) if i as usize + 1 == stores.len())
            {
                self.hoist_record_stores(saved, stores, span, out)?;
                *expr = saved.clone();
                return Ok(());
            }
        }
        if let BoundExprKind::Conditional {
            condition,
            when_true,
            when_false,
        } = &mut expr.kind
        {
            if !(arm_starts_empty(when_true) && arm_starts_empty(when_false)) {
                return Err(unsupported());
            }
            self.hoist(condition, span, out)?;
            self.spill(expr, span, out);
            return Ok(());
        }
        if let BoundExprKind::ElementAccess { receiver, indices } = &mut expr.kind
            && matches!(receiver.ty, TypeSymbol::ByRef(_))
            && let BoundExprKind::AddressOf { operand: first } = &mut receiver.kind
            && let [index] = &mut indices[..]
        {
            // Indexing a movable buffer starts with a pointer to its first
            // element (ECMA-334 7th ed 23.8.3, Fixed-size buffers in expressions).
            // Save that address before evaluating an index that can change the owner.
            self.hoist(first, span, out)?;
            if holds(index) {
                self.spill(receiver, span, out);
                self.hoist(index, span, out)?;
            }
            return Ok(());
        }
        if let BoundExprKind::Assignment { operator, target, value, .. } = &mut expr.kind
            && *operator != AssignmentOperator::Assign
            && let Some(address) = buffer_element_address(target)
        {
            self.hoist(address, span, out)?;
            if holds(value) {
                // Save the address and the old element before evaluating the
                // right operand (ECMA-334 2nd ed 14.13.2, Compound assignment).
                // Update the saved value so the operator keeps its conversions.
                self.spill(address, span, out);
                let destination = target.clone();
                self.spill(target, span, out);
                self.hoist(value, span, out)?;
                let update = core::mem::replace(&mut expr.kind, BoundExprKind::Error);
                expr.kind = BoundExprKind::Assignment {
                    operator: AssignmentOperator::Assign,
                    target: destination,
                    value: Box::new(BoundExpr { kind: update, ty: expr.ty.clone() }),
                    checked: false,
                };
            }
            return Ok(());
        }
        // A property's or an event's receiver saved by its address, `*(ref place, Temp(0))`: the
        // allocations inside the place run first, and the address is still taken from the place,
        // so the accessor sees the storage the place names (ECMA-334 7th ed 12.8.21, Stack allocation).
        if let BoundExprKind::Dereference { operand } = &mut expr.kind
            && let BoundExprKind::Sequence { spilled, value } = &mut operand.kind
            && matches!(value.kind, BoundExprKind::Temp(0))
            && let [BoundExpr { kind: BoundExprKind::Ref { operand: place, .. }, .. }] = &mut spilled[..]
        {
            return self.hoist(place, span, out);
        }
        let is_value_type = |ty: &TypeSymbol| crate::expr::is_value_type(ty, self.tokens);
        let Some(mut operands) = ordered_operands(&mut expr.kind, &is_value_type) else {
            return Err(unsupported());
        };
        self.hoist_operands(&mut operands, span, out)
    }

    /// The outer sequence saves the clone. The inner one stores each member
    /// and returns that same clone. Give the clone a local so each store can
    /// run as a statement before the next allocation (C# 9.0 proposal,
    /// Records, `with` expression).
    fn hoist_record_stores(
        &mut self, copy: &mut BoundExpr, stores: &mut Vec<BoundExpr>, span: Span, out: &mut Vec<BoundStmt>,
    ) -> Result<(), EmitError> {
        self.hoist(copy, span, out)?;
        self.spill(copy, span, out);
        stores.pop();
        for mut store in core::mem::take(stores) {
            let BoundExprKind::Assignment { target, value, .. } = &mut store.kind else {
                return Err(unsupported());
            };
            match &mut target.kind {
                BoundExprKind::FieldAccess { receiver, .. } | BoundExprKind::PropertyAccess { receiver, .. }
                    if matches!(receiver.kind, BoundExprKind::Temp(0)) => **receiver = copy.clone(),
                _ => return Err(unsupported()),
            }
            self.hoist(value, span, out)?;
            out.push(BoundStmt { span, kind: BoundStmtKind::Expression(store) });
        }
        Ok(())
    }

    fn hoist_operands(
        &mut self, operands: &mut [Operand<'_>], span: Span, out: &mut Vec<BoundStmt>,
    ) -> Result<(), EmitError> {
        let Some(last) = operands.iter().rposition(|operand| holds(operand.expr)) else {
            return Ok(());
        };
        for (index, operand) in operands.iter_mut().take(last + 1).enumerate() {
            if let BoundExprKind::Ref { operand: target, .. } = &mut operand.expr.kind
                && matches!(operand.expr.ty, TypeSymbol::ByRef(_))
            {
                self.hoist(target, span, out)?;
                if index < last {
                    self.spill_input(target, span, out);
                }
                continue;
            }
            if let BoundExprKind::Ref { operand: target, .. } = &mut operand.expr.kind
                && let Some(address) = buffer_element_address(target)
            {
                self.hoist(address, span, out)?;
                if index < last {
                    self.spill(address, span, out);
                }
                continue;
            }
            if holds(operand.expr) {
                // Evaluate operands from left to right (ECMA-334 2nd ed 14.2,
                // Operators). Finish the index and save the element before a
                // later allocation can change it.
                let save = index < last && operand.spills && holds_buffer_address(operand.expr);
                self.hoist(operand.expr, span, out)?;
                if save {
                    self.spill(operand.expr, span, out);
                }
            } else if operand.spills && operand.by_address {
                // A receiver a reference names is stored as that reference: a copy of the struct would
                // leave the call changing the copy (ECMA-334 7th ed 12.6.6, Function member invocation).
                self.spill_input(operand.expr, span, out);
            } else if operand.spills {
                self.spill(operand.expr, span, out);
            }
        }
        Ok(())
    }

    /// Save the input address before a later allocation evaluates its size.
    /// Evaluating the operand as a call argument preserves the alias to a
    /// variable or the temporary holding a converted value (ECMA-334 7th ed
    /// 12.6.2.3, Run-time evaluation of argument lists).
    fn spill_input(&mut self, target: &mut BoundExpr, span: Span, out: &mut Vec<BoundStmt>) {
        let ty = TypeSymbol::ByRef(Box::new(target.ty.clone()));
        let kind = core::mem::replace(&mut target.kind, BoundExprKind::Error);
        let operand = Box::new(BoundExpr { kind, ty: target.ty.clone() });
        let argument = BoundExpr {
            kind: BoundExprKind::Ref { out: false, operand },
            ty: ty.clone(),
        };
        let mut address = BoundExpr {
            kind: BoundExprKind::Sequence {
                spilled: alloc::vec![argument],
                value: Box::new(BoundExpr { kind: BoundExprKind::Temp(0), ty: ty.clone() }),
            },
            ty,
        };
        self.spill(&mut address, span, out);
        target.kind = address.kind;
    }

    /// Replaces `expr` with a read of a fresh temporary local, declared and initialized from it by
    /// a statement in `out`.
    fn spill(&mut self, expr: &mut BoundExpr, span: Span, out: &mut Vec<BoundStmt>) {
        let name: Box<str> = format!("<stackalloc>{}", self.next).into();
        self.next += 1;
        let ty = expr.ty.clone();
        let local = BoundExprKind::Local(name.clone());
        let kind = match &ty {
            // Reading a ref local loads the element. The saved buffer address
            // must instead reach the index calculation or store unchanged.
            TypeSymbol::ByRef(element) if matches!(expr.kind, BoundExprKind::AddressOf { .. }) => {
                BoundExprKind::AddressOf {
                    operand: Box::new(BoundExpr { kind: local, ty: (**element).clone() }),
                }
            }
            _ => local,
        };
        let read = BoundExpr { ty: ty.clone(), kind };
        let value = core::mem::replace(expr, read);
        out.push(BoundStmt {
            span,
            kind: BoundStmtKind::Local {
                ty,
                declarators: alloc::vec![BoundDeclarator {
                    name,
                    name_span: span,
                    initializer: Some(value),
                }],
            },
        });
    }
}

/// One operand of an expression, in the order it is evaluated, with whether evaluating it before
/// a `localloc` means storing it first.
struct Operand<'e> {
    expr: &'e mut BoundExpr,
    spills: bool,
    /// A receiver of a value type that a managed reference names, such as a call's `ref` return:
    /// storing it first stores the reference, so the call still runs on the storage it names.
    by_address: bool,
}

impl<'e> Operand<'e> {
    fn value(expr: &'e mut BoundExpr) -> Self {
        let spills = spills_as_value(expr);
        Self { expr, spills, by_address: false }
    }
}

/// Whether `expr` reads the storage a managed reference names, `*r`, as a call's `ref` return does.
fn names_referenced_storage(expr: &BoundExpr) -> bool {
    matches!(&expr.kind, BoundExprKind::Dereference { operand } if matches!(operand.ty, TypeSymbol::ByRef(_)))
}

fn saved_receiver<'e>(receiver: &BoundExpr, saved: &'e mut BoundExpr) -> Option<&'e mut BoundExpr> {
    match &receiver.kind {
        BoundExprKind::Temp(0) if matches!(saved.kind, BoundExprKind::Local(_) | BoundExprKind::This
            | BoundExprKind::FieldAccess { .. } | BoundExprKind::Dereference { .. }) => Some(saved),
        BoundExprKind::Dereference { operand } if matches!(operand.kind, BoundExprKind::Temp(0))
            && matches!(saved.ty, TypeSymbol::ByRef(_))
            && let BoundExprKind::Ref { operand, .. } = &mut saved.kind => Some(operand),
        _ => None,
    }
}

fn managed_buffer_address(expr: &BoundExpr) -> bool {
    matches!(expr.ty, TypeSymbol::ByRef(_))
        && matches!(&expr.kind, BoundExprKind::AddressOf { operand }
            if matches!(&operand.kind, BoundExprKind::ElementAccess { receiver, .. }
                if matches!(receiver.ty, TypeSymbol::ByRef(_))))
}

fn holds_buffer_address(expr: &BoundExpr) -> bool {
    let mut found = false;
    crate::awaitlower::visit_expr(expr, &mut |node| found |= managed_buffer_address(node));
    found
}

fn buffer_element_address(expr: &mut BoundExpr) -> Option<&mut BoundExpr> {
    match &mut expr.kind {
        BoundExprKind::Dereference { operand } if managed_buffer_address(operand) => Some(operand),
        _ => None,
    }
}

/// The operands of `kind` in the order the emitter evaluates them, or `None` for a form this pass
/// does not spill.
fn ordered_operands<'e>(
    kind: &'e mut BoundExprKind,
    is_value_type: &dyn Fn(&TypeSymbol) -> bool,
) -> Option<Vec<Operand<'e>>> {
    let value = Operand::value;
    let receiver = |expr: &'e mut BoundExpr| {
        let spills = spills_as_value(expr) && !(is_value_type(&expr.ty) && is_variable(expr));
        let by_address = is_value_type(&expr.ty) && names_referenced_storage(expr);
        Operand { expr, spills, by_address }
    };
    Some(match kind {
        BoundExprKind::Postfix { operand, .. } | BoundExprKind::Ref { operand, .. } => {
            alloc::vec![value(buffer_element_address(operand)?)]
        }
        BoundExprKind::Dereference { operand } if managed_buffer_address(operand) => {
            alloc::vec![value(operand)]
        }
        BoundExprKind::AddressOf { operand }
            if matches!(&operand.kind, BoundExprKind::ElementAccess { receiver, .. }
                if matches!(receiver.ty, TypeSymbol::ByRef(_))) =>
        {
            alloc::vec![value(operand)]
        }
        BoundExprKind::Conversion { operand, .. }
        | BoundExprKind::Cast { operand, .. }
        | BoundExprKind::Unary { operand, .. } => alloc::vec![value(operand)],
        BoundExprKind::Call {
            callee,
            arguments,
            method,
        } => {
            let mut operands = Vec::with_capacity(arguments.len() + 1);
            if !method.as_ref().is_some_and(|method| method.is_static) {
                match &mut callee.kind {
                    BoundExprKind::MethodGroup { receiver: target, .. } => {
                        operands.push(receiver(target));
                    }
                    _ => return None,
                }
            }
            operands.extend(arguments.iter_mut().map(value));
            operands
        }
        BoundExprKind::ObjectCreation {
            arguments,
            initializer: None,
            ..
        } => arguments.iter_mut().map(value).collect(),
        BoundExprKind::Binary {
            operator,
            left,
            right,
            ..
        } if !matches!(operator, BinaryOperator::LogicalAnd | BinaryOperator::LogicalOr) => {
            alloc::vec![value(left), value(right)]
        }
        BoundExprKind::FieldAccess { receiver: target, .. }
        | BoundExprKind::PropertyAccess { receiver: target, .. } => {
            alloc::vec![receiver(target)]
        }
        BoundExprKind::IndexerAccess {
            receiver: target,
            indices,
            ..
        }
        | BoundExprKind::ElementAccess {
            receiver: target,
            indices,
        } => {
            let mut operands = alloc::vec![receiver(target)];
            operands.extend(indices.iter_mut().map(value));
            operands
        }
        BoundExprKind::Assignment {
            operator: AssignmentOperator::Assign,
            target,
            value: assigned,
            ..
        } => {
            let mut operands = match &mut target.kind {
                BoundExprKind::Local(_) => Vec::new(),
                BoundExprKind::Dereference { operand } if managed_buffer_address(operand) => {
                    alloc::vec![value(operand)]
                }
                BoundExprKind::FieldAccess { receiver: target, .. }
                | BoundExprKind::PropertyAccess { receiver: target, .. } => {
                    alloc::vec![receiver(target)]
                }
                BoundExprKind::IndexerAccess {
                    receiver: target,
                    indices,
                    ..
                }
                | BoundExprKind::ElementAccess {
                    receiver: target,
                    indices,
                } => {
                    let mut operands = alloc::vec![receiver(target)];
                    operands.extend(indices.iter_mut().map(value));
                    operands
                }
                _ => return None,
            };
            operands.push(value(assigned));
            operands
        }
        _ => return None,
    })
}

/// Whether `expr`, evaluated before a `localloc`, has to be stored first: anything but a constant,
/// `this`, `base`, a type or an address (a `ref` argument).
fn spills_as_value(expr: &BoundExpr) -> bool {
    !matches!(
        expr.kind,
        BoundExprKind::Literal(_)
            | BoundExprKind::This
            | BoundExprKind::Base
            | BoundExprKind::BaseOf(_)
            | BoundExprKind::TypeReference(_)
            | BoundExprKind::Ref { .. }
    )
}

/// Whether `expr` names storage, whose address a value-type receiver takes.
fn is_variable(expr: &BoundExpr) -> bool {
    matches!(
        expr.kind,
        BoundExprKind::Local(_) | BoundExprKind::FieldAccess { .. } | BoundExprKind::ElementAccess { .. }
    )
}

fn unsupported() -> EmitError {
    EmitError::Unsupported("a stackalloc nested in an expression form that is not spilled yet")
}

/// A refusal when a nested `localloc` is in a loop's condition or iterator: the loop evaluates it
/// more than once, so its spills cannot run ahead of the statement.
fn refuse_nested(expr: &BoundExpr) -> Result<(), EmitError> {
    if holds(expr) && !reached_empty(expr) {
        return Err(EmitError::Unsupported(
            "a stackalloc nested in a loop's condition or iterator is not spilled yet",
        ));
    }
    Ok(())
}

/// Whether `expr` is a `stackalloc` lowered to `localloc`: its span constructor takes a pointer.
fn is_localloc(expr: &BoundExpr) -> bool {
    matches!(&expr.kind, BoundExprKind::StackAlloc { span_constructor: Some(ctor), .. }
        if matches!(ctor.parameters.first(), Some(TypeSymbol::Pointer(_))))
}

/// Whether a `localloc` is anywhere in `expr`.
fn holds(expr: &BoundExpr) -> bool {
    let mut found = false;
    crate::awaitlower::visit_expr(expr, &mut |node| found |= is_localloc(node));
    found
}

/// Whether every `localloc` in `expr` is reached with nothing pushed before it, when `expr` itself
/// starts on an empty stack: it is one, or converts one, or is a static call or an object creation
/// whose first argument is the only operand holding one and reaches it so.
fn reached_empty(expr: &BoundExpr) -> bool {
    match &expr.kind {
        _ if is_localloc(expr) => true,
        BoundExprKind::Conversion { operand, .. }
        | BoundExprKind::Cast { operand, .. }
        | BoundExprKind::Unary { operand, .. } => reached_empty(operand),
        BoundExprKind::Call {
            arguments, method, ..
        } if method.as_ref().is_some_and(|method| method.is_static) => first_only(arguments),
        BoundExprKind::ObjectCreation {
            arguments,
            initializer: None,
            ..
        } => first_only(arguments),
        _ => false,
    }
}

fn first_only(arguments: &[BoundExpr]) -> bool {
    arguments.first().is_some_and(reached_empty) && arguments.iter().skip(1).all(|a| !holds(a))
}

/// Whether a conditional's arm starts its `localloc`, if it has one, on the arm's empty stack.
fn arm_starts_empty(arm: &BoundExpr) -> bool {
    !holds(arm) || reached_empty(arm)
}
