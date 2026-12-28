//! Select the builder for an async function and use it to start and resume
//! the state machine (ECMA-334 7th ed 15.15.2, Task-type builder pattern).

use super::{
    AsyncReturn, Binder, BoundExpr, BoundExprKind, BoundStmt, BoundStmtKind, Box, Builder,
    EmitError, MethodReference, Rewriter, Span, TaskRead, TypeSymbol, Vec, BUILDER,
    call, declare_local, field_access, stmt, task_symbol,
};
use alloc::vec;
use lamella_binder::{definition_metadata_name, mangled_arity, task_result_type};

/// A caller that supplies only the result kind selects a standard builder.
/// A source declaration retains the task type that selects its own builder.
pub trait Selection {
    /// Describe the value that a return statement supplies to the builder.
    fn kind(&self) -> AsyncReturn;

    /// Return the declared task type when it supplies its own builder.
    fn custom_task(&self) -> Option<&TypeSymbol> {
        None
    }
}

impl Selection for AsyncReturn {
    fn kind(&self) -> AsyncReturn {
        self.clone()
    }
}

impl Selection for TypeSymbol {
    fn kind(&self) -> AsyncReturn {
        return_kind(self)
    }

    fn custom_task(&self) -> Option<&TypeSymbol> {
        (!self.is_void() && self != &task_symbol() && task_result_type(self).is_none()).then_some(self)
    }
}

// The delegate result has already passed the async return check. Only the
// type arguments of the task itself count toward its result.
pub(crate) fn return_kind(ty: &TypeSymbol) -> AsyncReturn {
    if let TypeSymbol::Instantiation { definition, arguments } = ty
        && mangled_arity(&definition_metadata_name(definition, arguments.len())) == 1
        && let Some(result) = arguments.last()
    {
        return AsyncReturn::TaskOf(result.clone());
    }
    AsyncReturn::of(ty)
}

fn member(
    binder: &Binder, builder: &TypeSymbol, name: &str, arguments: &[TypeSymbol],
) -> Result<MethodReference, EmitError> {
    binder.task_builder_member(builder, name, arguments)
        .ok_or(EmitError::Unsupported("missing signature for an async builder member"))
}

pub(super) fn unpack(
    selection: &impl Selection, machine: &TypeSymbol, binder: &Binder,
) -> Result<(AsyncReturn, Builder), EmitError> {
    let returns = selection.kind();
    let Some(task) = selection.custom_task() else {
        let builder = Builder::new(&returns, binder);
        return Ok((returns, builder));
    };
    let ty = binder.custom_task_builder(task)
        .ok_or(EmitError::Unsupported("missing builder for a custom task"))?;
    let task = TaskRead {
        getter_instantiation: binder.property_accessor_instantiations(&ty, &ty, "Task", task).0,
        ty: task.clone(),
    };
    let builder = Builder {
        create: member(binder, &ty, "Create", &[])?,
        set_result: member(binder, &ty, "SetResult", &[])?,
        set_exception: member(binder, &ty, "SetException", &[])?,
        start: Some(member(binder, &ty, "Start", core::slice::from_ref(machine))?),
        task: Some(task),
        ty,
    };
    Ok((returns, builder))
}

fn by_ref(value: BoundExpr) -> BoundExpr {
    BoundExpr {
        ty: value.ty.clone(),
        kind: BoundExprKind::Ref { out: false, operand: Box::new(value) },
    }
}

// Start can complete the operation before it returns. Read Task from the
// same field afterwards so a struct builder keeps changes to its state.
pub(super) fn start(
    builder: &Builder, start: &MethodReference, machine: BoundExpr,
    mut statements: Vec<BoundStmt>, span: Span,
) -> BoundStmt {
    let receiver = field_access(&machine.ty, machine.clone(), BUILDER, &builder.ty);
    let invoke = call(receiver.clone(), start.clone(), vec![by_ref(machine)]);
    statements.push(stmt(BoundStmtKind::Expression(invoke), span));
    let task = builder.task.as_ref().expect("a custom builder returns a task");
    let read = BoundExpr {
        kind: BoundExprKind::PropertyAccess {
            receiver: Box::new(receiver),
            declaring_type: builder.ty.clone(),
            setter_declaring_type: builder.ty.clone(),
            getter_instantiation: task.getter_instantiation.clone(),
            setter_instantiation: None,
            name: Box::from("Task"),
        },
        ty: task.ty.clone(),
    };
    statements.push(stmt(BoundStmtKind::Return(Some(read)), span));
    stmt(BoundStmtKind::Block(statements), span)
}

impl Rewriter<'_> {
    // Both paths save the awaiter before registering a continuation. A
    // builder takes the two locals by reference and supplies the continuation
    // itself. The original field remains available to a synchronous resumption.
    pub(super) fn registration(
        &self, on_completed: &MethodReference, copy: &BoundExpr, index: usize,
        action: BoundStmt, direct: BoundStmt,
    ) -> Result<(BoundStmt, BoundStmt), EmitError> {
        if self.builder.start.is_none() {
            return Ok((action, direct));
        }
        let name = if &*on_completed.name == "UnsafeOnCompleted" {
            "AwaitUnsafeOnCompleted"
        } else {
            "AwaitOnCompleted"
        };
        let types = [copy.ty.clone(), self.machine.clone()];
        let register = member(self.binder, &self.builder.ty, name, &types)?;
        let local = alloc::format!("<>a__machine{index}");
        let declare = declare_local(&local, &self.machine, Some(self.machine_this()), direct.span);
        let machine = BoundExpr { kind: BoundExprKind::Local(local.into()), ty: self.machine.clone() };
        let args = vec![by_ref(copy.clone()), by_ref(machine)];
        Ok((declare, self.builder_call(&register, args, direct.span)))
    }
}

// If the builder identifies a state machine, pass it back to this same
// builder (ECMA-334 7th ed 15.15.2, Task-type builder pattern).
pub(crate) fn forwarder(
    binder: &Binder, lowering: &super::AsyncLowering, slots: &[lamella_binder::TypeParameterSymbol],
) -> Result<(TypeSymbol, BoundStmt), EmitError> {
    let (_, builder) = lowering.fields.iter().find(|(name, _)| &**name == BUILDER)
        .ok_or(EmitError::Unsupported("missing builder field on an async state machine"))?;
    let method = member(binder, builder, "SetStateMachine", &[])?;
    let interface = super::compiler_services("IAsyncStateMachine");
    let argument = BoundExpr { kind: BoundExprKind::Local("stateMachine".into()), ty: interface.clone() };
    let machine = if slots.is_empty() {
        lowering.machine_symbol.clone()
    } else {
        crate::lambdalower::generic::constructed(&lowering.machine_symbol, slots)
    };
    let this = BoundExpr { kind: BoundExprKind::This, ty: machine.clone() };
    let mut receiver = field_access(&machine, this, BUILDER, builder);
    if !slots.is_empty()
        && let BoundExprKind::FieldAccess { field: Some(field), .. } = &mut receiver.kind
    {
        field.declaring_instantiation = Some(Box::new(lamella_binder::FieldInstantiation {
            type_parameters: slots.to_vec(),
            ty: builder.clone(),
        }));
    }
    let body = stmt(BoundStmtKind::Expression(call(receiver, method, vec![argument])), Span::empty_at(0));
    Ok((interface, body))
}
