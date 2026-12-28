//! The async state-machine lowering (ECMA-334 5th ed, 12.8.8 and 15.15) -- a bound-tree to
//! bound-tree rewrite, so `emit_method` and the whole instruction emitter stay untouched.

pub mod builders;

use crate::expr::EmitError;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use lamella_binder::{
    Accessibility, Binder, BoundCatch, BoundDeclarator, BoundExpr, BoundExprKind, BoundInitializer,
    BoundInitializerTarget, BoundLabel, BoundMemberInitializer, BoundMemberInitializerValue, BoundStmt, BoundStmtKind, BoundSwitchArm, BoundSwitchLabel, BoundSwitchSection,
    FieldReference, MethodReference, SpecialType, TypeInstantiation, TypeSymbol,
};
use lamella_syntax::ast::{AssignmentOperator, BinaryOperator, Literal, TypeTestOperation, UnaryOperator};
use lamella_syntax::token::IntegerSuffix;
use lamella_syntax::span::Span;

mod conditional_reference;
mod receivers;

/// The output of lowering one async method: the machine to synthesize and the two bodies.
#[derive(Debug)]
pub struct AsyncLowering {
    /// The machine's simple name, `<M>d__N`.
    pub machine_name: Box<str>,
    /// The machine as a type symbol -- its simple name alone, which is how a nested TypeDef is
    /// named; the `NestedClass` row carries the enclosure.
    pub machine_symbol: TypeSymbol,
    /// The machine's instance fields, in declaration order.
    pub fields: Vec<(Box<str>, TypeSymbol)>,
    /// `MoveNext`'s bound body, for the ordinary `emit_bound_body` path with the machine as the
    /// enclosing type.
    pub move_next_body: BoundStmt,
    /// The source method's replacement body (construct, initialize, run once, return the task).
    pub stub_body: BoundStmt,
}

const STATE: &str = "<>1__state";
const BUILDER: &str = "<>t__builder";
const ACTION: &str = "<>t__action";
const THIS_FIELD: &str = "<>4__this";
const DONE_LABEL: &str = "<>a__done";
const RESULT_LOCAL: &str = "<>a__result";
/// The local that tells one run of `MoveNext` where it stands: the state it was entered with, -1 once it runs the
/// method's code, and the awaited site again when it has suspended.
const STATE_LOCAL: &str = "<>a__state";

/// What an async method returns (15.15.1), which decides its builder, what a `return` hands
/// that builder, and what the stub returns.
#[derive(Debug, Clone)]
pub enum AsyncReturn {
    /// `async void`: `AsyncVoidMethodBuilder`, and the stub returns nothing.
    Void,
    /// `async Task`: `AsyncTaskMethodBuilder`, and the stub returns its `Task`.
    Task,
    /// `async Task<T>`, carrying `T`: `AsyncTaskMethodBuilder<T>`, whose `SetResult(T)` takes the
    /// value of the `return` that completed the body, and the stub returns its `Task<T>`.
    TaskOf(TypeSymbol),
}

impl AsyncReturn {
    /// Reads a declared return type the binder already accepted for an async method (15.15.1):
    /// `void`, `Task`, or a constructed `Task<T>`.
    pub fn of(return_symbol: &TypeSymbol) -> Self {
        if return_symbol.is_void() {
            AsyncReturn::Void
        } else if let Some(result) = lamella_binder::task_result_type(return_symbol) {
            AsyncReturn::TaskOf(result.clone())
        } else {
            AsyncReturn::Task
        }
    }
}

/// Lowers one async method. `enclosing` is the DECLARING type (for `<>4__this`), `machine_name`
/// the caller-chosen `<M>d__N`, `returns` the method's return kind (which builder, what a
/// `return` hands it, and what the stub returns), `binder` the compilation's binder (for the
/// builder members' open signatures), and `bound_body` is the method's body exactly as
/// `bind_method` produced it.
pub fn lower_async_method(
    enclosing: &TypeSymbol,
    machine_name: &str,
    is_static: bool,
    returns: &impl builders::Selection,
    binder: &Binder,
    parameters: &[(Box<str>, TypeSymbol)],
    bound_body: &BoundStmt,
) -> Result<AsyncLowering, EmitError> {
    let machine_symbol = TypeSymbol::Named([Box::from(machine_name)].into());
    let (returns, builder) = builders::unpack(returns, &machine_symbol, binder)?;
    let builder_ty = builder.ty.clone();
    let result_ty = match returns {
        AsyncReturn::TaskOf(result) => Some(result.clone()),
        AsyncReturn::Void | AsyncReturn::Task => None,
    };

    let mut rewriter = Rewriter {
        machine: machine_symbol.clone(),
        enclosing: enclosing.clone(),
        builder,
        binder,
        result_ty: result_ty.clone(),
        is_static,
        hoisted: BTreeMap::new(),
        scopes: vec![BTreeMap::new()],
        latest: BTreeMap::new(),
        awaiters: Vec::new(),
        awaiter_locals: Vec::new(),
        temp_count: 0,
        try_count: 0,
        label_count: 0,
    };
    for (name, ty) in parameters {
        rewriter.declare(name, ty);
    }
    let body = rewriter.statement(bound_body)?;

    let span = bound_body.span;
    let mut move_next: Vec<BoundStmt> = Vec::new();
    if let Some(result_ty) = &result_ty {
        move_next.push(declare_local(RESULT_LOCAL, result_ty, None, span));
    }
    for (index, awaiter_ty) in rewriter.awaiter_locals.iter().enumerate() {
        move_next.push(declare_local(&awaiter_local_name(index), awaiter_ty, None, span));
    }
    let int = TypeSymbol::Special(SpecialType::Int32);
    move_next.push(declare_local(STATE_LOCAL, &int, Some(rewriter.state_field()), span));
    let exception_name: Box<str> = Box::from("<>a__ex");
    let mut protected: Vec<BoundStmt> = body
        .routes
        .iter()
        .map(|route| rewriter.dispatch_arm(route, span))
        .collect();
    protected.extend(body.statements);
    protected.push(stmt(BoundStmtKind::Goto(BoundLabel::generated(DONE_LABEL)), span));
    let catch_body = vec![
        assign(rewriter.state_field(), int_expr(-2), span),
        rewriter.builder_call(
            &rewriter.builder.set_exception,
            vec![BoundExpr {
                kind: BoundExprKind::Local(exception_name.clone()),
                ty: exception_symbol(),
            }],
            span,
        ),
        stmt(BoundStmtKind::Return(None), span),
    ];
    move_next.push(stmt(
        BoundStmtKind::Try {
            body: Box::new(stmt(BoundStmtKind::Block(protected), span)),
            catches: vec![BoundCatch {
                exception_type: Some(exception_symbol()),
                name: Some(exception_name),
                filter: None,
                body: Box::new(stmt(BoundStmtKind::Block(catch_body), span)),
                span,
            }],
            finally: None,
        },
        span,
    ));
    move_next.push(stmt(
        BoundStmtKind::Labeled {
            label: BoundLabel::generated(DONE_LABEL),
            body: Box::new(stmt(BoundStmtKind::Empty, span)),
        },
        span,
    ));
    move_next.push(assign(rewriter.state_field(), int_expr(-2), span));
    let result_arguments = match &result_ty {
        Some(result_ty) => vec![result_local(result_ty)],
        None => Vec::new(),
    };
    move_next.push(rewriter.builder_call(&rewriter.builder.set_result, result_arguments, span));
    move_next.push(stmt(BoundStmtKind::Return(None), span));

    let mut fields: Vec<(Box<str>, TypeSymbol)> = vec![
        (Box::from(STATE), TypeSymbol::Special(SpecialType::Int32)),
        (Box::from(BUILDER), builder_ty.clone()),
        (Box::from(ACTION), action_symbol()),
    ];
    if !is_static {
        fields.push((Box::from(THIS_FIELD), enclosing.clone()));
    }
    for (name, ty) in &rewriter.hoisted {
        fields.push((name.clone(), ty.clone()));
    }
    for (index, awaiter_ty) in rewriter.awaiters.iter().enumerate() {
        fields.push((awaiter_field_name(index).into(), awaiter_ty.clone()));
    }

    let stub_body = build_stub(
        &machine_symbol,
        &rewriter.builder,
        enclosing,
        is_static,
        parameters,
        span,
    );

    Ok(AsyncLowering {
        machine_name: Box::from(machine_name),
        machine_symbol,
        fields,
        move_next_body: stmt(BoundStmtKind::Block(move_next), span),
        stub_body,
    })
}

/// The stub that replaces the async method's own body (its signature is untouched, so overload
/// resolution, delegates over it and reflection names never see the rewrite).
fn build_stub(
    machine: &TypeSymbol,
    builder: &Builder,
    enclosing: &TypeSymbol,
    is_static: bool,
    parameters: &[(Box<str>, TypeSymbol)],
    span: Span,
) -> BoundStmt {
    let builder_ty = &builder.ty;
    let sm: Box<str> = Box::from("<>a__sm");
    let sm_local = || BoundExpr {
        kind: BoundExprKind::Local(sm.clone()),
        ty: machine.clone(),
    };
    let mut statements: Vec<BoundStmt> = Vec::new();
    statements.push(stmt(
        BoundStmtKind::Local {
            ty: machine.clone(),
            declarators: vec![lamella_binder::BoundDeclarator {
                name: sm.clone(),
                name_span: span,
                initializer: Some(BoundExpr {
                    kind: BoundExprKind::ObjectCreation {
                        arguments: Vec::new(),
                        constructor: Some(MethodReference {
                            declaring_type: machine.clone(),
                            name: Box::from(".ctor"),
                            parameters: Vec::new(),
                            return_type: TypeSymbol::Special(SpecialType::Void),
                            is_static: false,
                            is_vararg: false,
                            instantiation: None,
                            declaring_instantiation: None,
                        }),
                        initializer: None,
                    },
                    ty: machine.clone(),
                }),
            }],
        },
        span,
    ));
    if !is_static {
        let enclosing_this = BoundExpr {
            kind: BoundExprKind::This,
            ty: enclosing.clone(),
        };
        statements.push(assign(
            field_access(machine, sm_local(), THIS_FIELD, enclosing),
            enclosing_this,
            span,
        ));
    }
    for (name, ty) in parameters {
        statements.push(assign(
            field_access(machine, sm_local(), name, ty),
            BoundExpr {
                kind: BoundExprKind::Local(name.clone()),
                ty: ty.clone(),
            },
            span,
        ));
    }
    statements.push(assign(
        field_access(machine, sm_local(), BUILDER, builder_ty),
        call_static(&builder.create),
        span,
    ));
    statements.push(assign(
        field_access(machine, sm_local(), STATE, &TypeSymbol::Special(SpecialType::Int32)),
        int_expr(-1),
        span,
    ));
    if let Some(start) = &builder.start { return builders::start(builder, start, sm_local(), statements, span); }
    let task_local: Box<str> = Box::from("<>a__task");
    if let Some(task) = &builder.task {
        statements.push(stmt(
            BoundStmtKind::Local {
                ty: task.ty.clone(),
                declarators: vec![BoundDeclarator {
                    name: task_local.clone(),
                    name_span: span,
                    initializer: Some(BoundExpr {
                        kind: BoundExprKind::PropertyAccess {
                            receiver: Box::new(field_access(machine, sm_local(), BUILDER, builder_ty)),
                            declaring_type: builder_ty.clone(),
                            setter_declaring_type: builder_ty.clone(),
                            getter_instantiation: task.getter_instantiation.clone(),
                            setter_instantiation: None,
                            name: Box::from("Task"),
                        },
                        ty: task.ty.clone(),
                    }),
                }],
            },
            span,
        ));
    }
    statements.push(stmt(
        BoundStmtKind::Expression(call(
            sm_local(),
            instance_method(
                machine,
                "MoveNext",
                Vec::new(),
                TypeSymbol::Special(SpecialType::Void),
            ),
            Vec::new(),
        )),
        span,
    ));
    if let Some(task) = &builder.task {
        statements.push(stmt(
            BoundStmtKind::Return(Some(BoundExpr {
                kind: BoundExprKind::Local(task_local),
                ty: task.ty.clone(),
            })),
            span,
        ));
    }
    stmt(BoundStmtKind::Block(statements), span)
}

/// The builder a machine drives, and the members the lowering calls on it.
///
/// **EACH MEMBER IS NAMED THROUGH THE BINDER, AS A BOUND CALL'S IS**, so a member of
/// `AsyncTaskMethodBuilder<int>` carries the open signature its `MemberRef` is written from. The
/// substituted `SetResult(int)` alone describes a method no builder declares -- the definition's
/// is `SetResult(!0)` -- and a member of the non-generic builders answers `None` and is unchanged.
struct Builder {
    ty: TypeSymbol,
    create: MethodReference,
    set_result: MethodReference,
    set_exception: MethodReference,
    /// The `Task` property a task builder's stub returns; `None` for the void builder.
    task: Option<TaskRead>,
    start: Option<MethodReference>,
}

/// A task builder's `Task` property: the task type it yields and its getter's open signature.
struct TaskRead {
    ty: TypeSymbol,
    getter_instantiation: Option<Box<TypeInstantiation>>,
}

impl Builder {
    fn new(returns: &AsyncReturn, binder: &Binder) -> Self {
        let ty = match returns {
            AsyncReturn::Void => compiler_services("AsyncVoidMethodBuilder"),
            AsyncReturn::Task => compiler_services("AsyncTaskMethodBuilder"),
            AsyncReturn::TaskOf(result) => TypeSymbol::Instantiation {
                definition: compiler_services_name("AsyncTaskMethodBuilder"),
                arguments: [result.clone()].into(),
            },
        };
        let member = |name: &str, parameters: Vec<TypeSymbol>, return_type: TypeSymbol, is_static: bool| {
            MethodReference {
                declaring_instantiation: binder.declaring_instantiation_of(&ty, name, &parameters),
                declaring_type: ty.clone(),
                name: Box::from(name),
                parameters,
                return_type,
                is_static,
                is_vararg: false,
                instantiation: None,
            }
        };
        let void = TypeSymbol::Special(SpecialType::Void);
        let result_parameters = match returns {
            AsyncReturn::TaskOf(result) => vec![result.clone()],
            AsyncReturn::Void | AsyncReturn::Task => Vec::new(),
        };
        let task_ty = match returns {
            AsyncReturn::Void => None,
            AsyncReturn::Task => Some(task_symbol()),
            AsyncReturn::TaskOf(result) => Some(TypeSymbol::Instantiation {
                definition: task_symbol_name(),
                arguments: [result.clone()].into(),
            }),
        };
        let task = task_ty.map(|task_ty| TaskRead {
            getter_instantiation: binder
                .property_accessor_instantiations(&ty, &ty, "Task", &task_ty)
                .0,
            ty: task_ty,
        });
        Builder {
            create: member("Create", Vec::new(), ty.clone(), true),
            set_result: member("SetResult", result_parameters, void.clone(), false),
            set_exception: member("SetException", vec![exception_symbol()], void, false),
            task,
            ty,
            start: None,
        }
    }
}

/// MoveNext's result local, of the task's result type: what a `return e;` stores and the shared
/// tail's `SetResult` takes.
fn result_local(result_ty: &TypeSymbol) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Local(Box::from(RESULT_LOCAL)),
        ty: result_ty.clone(),
    }
}

/// MoveNext's own copy of the machine's state.
fn state_local() -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Local(Box::from(STATE_LOCAL)),
        ty: TypeSymbol::Special(SpecialType::Int32),
    }
}

fn awaiter_local_name(index: usize) -> String {
    format!("<>a__awaiter{index}")
}

/// A declaration of one local of MoveNext.
fn declare_local(name: &str, ty: &TypeSymbol, initializer: Option<BoundExpr>, span: Span) -> BoundStmt {
    stmt(
        BoundStmtKind::Local {
            ty: ty.clone(),
            declarators: vec![BoundDeclarator {
                name: Box::from(name),
                name_span: span,
                initializer,
            }],
        },
        span,
    )
}

fn stmt(kind: BoundStmtKind, span: Span) -> BoundStmt {
    BoundStmt { kind, span }
}

fn int_expr(value: i64) -> BoundExpr {
    let magnitude = BoundExpr {
        kind: BoundExprKind::Literal(Literal::Integer {
            value: value.unsigned_abs(),
            decimal: false,
            suffix: IntegerSuffix::None,
        }),
        ty: TypeSymbol::Special(SpecialType::Int32),
    };
    if value >= 0 {
        magnitude
    } else {
        BoundExpr {
            kind: BoundExprKind::Unary {
                operator: UnaryOperator::Minus,
                operand: Box::new(magnitude),
                checked: false,
            },
            ty: TypeSymbol::Special(SpecialType::Int32),
        }
    }
}

fn compiler_services_name(name: &str) -> Box<[Box<str>]> {
    [
        Box::from("System"),
        Box::from("Runtime"),
        Box::from("CompilerServices"),
        Box::from(name),
    ]
    .into()
}

fn compiler_services(name: &str) -> TypeSymbol {
    TypeSymbol::Named(compiler_services_name(name))
}

fn task_symbol_name() -> Box<[Box<str>]> {
    [
        Box::from("System"),
        Box::from("Threading"),
        Box::from("Tasks"),
        Box::from("Task"),
    ]
    .into()
}

fn task_symbol() -> TypeSymbol {
    TypeSymbol::Named(task_symbol_name())
}

fn action_symbol() -> TypeSymbol {
    TypeSymbol::Named([Box::from("System"), Box::from("Action")].into())
}

fn exception_symbol() -> TypeSymbol {
    TypeSymbol::Named([Box::from("System"), Box::from("Exception")].into())
}

fn awaiter_field_name(index: usize) -> String {
    format!("<>u__{index}")
}

fn resume_label(index: usize) -> String {
    format!("<>a__resume{index}")
}

fn before_try_label(id: usize) -> String {
    format!("<>a__try{id}")
}

/// A field reference on the machine, for the synthesized accesses.
fn machine_field(machine: &TypeSymbol, name: &str, ty: &TypeSymbol) -> FieldReference {
    FieldReference {
        declaring_type: machine.clone(),
        name: Box::from(name),
        ty: ty.clone(),
        is_static: false,
        is_readonly: false,
        is_volatile: false,
        accessibility: Accessibility::Public,
        constant: None,
        declaring_instantiation: None,
    }
}

fn field_access(
    machine: &TypeSymbol,
    receiver: BoundExpr,
    name: &str,
    ty: &TypeSymbol,
) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::FieldAccess {
            receiver: Box::new(receiver),
            name: Box::from(name),
            field: Some(machine_field(machine, name, ty)),
        },
        ty: ty.clone(),
    }
}

/// `if (!condition) then;`
fn unless(condition: BoundExpr, then: BoundStmtKind, span: Span) -> BoundStmt {
    stmt(
        BoundStmtKind::If {
            condition: not(condition),
            then_branch: Box::new(stmt(then, span)),
            else_branch: None,
        },
        span,
    )
}

/// `!operand`
fn not(operand: BoundExpr) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Unary {
            operator: UnaryOperator::Not,
            operand: Box::new(operand),
            checked: false,
        },
        ty: TypeSymbol::Special(SpecialType::Boolean),
    }
}

/// An empty statement that carries `label`.
fn labeled(label: BoundLabel, span: Span) -> BoundStmt {
    stmt(
        BoundStmtKind::Labeled {
            label,
            body: Box::new(stmt(BoundStmtKind::Empty, span)),
        },
        span,
    )
}

fn assign(target: BoundExpr, value: BoundExpr, span: Span) -> BoundStmt {
    let ty = target.ty.clone();
    stmt(
        BoundStmtKind::Expression(BoundExpr {
            kind: BoundExprKind::Assignment {
                operator: AssignmentOperator::Assign,
                target: Box::new(target),
                value: Box::new(value),
                checked: false,
            },
            ty,
        }),
        span,
    )
}

/// An instance call through a resolved [`MethodReference`], as the binder would have built it.
fn call(receiver: BoundExpr, method: MethodReference, arguments: Vec<BoundExpr>) -> BoundExpr {
    let return_type = method.return_type.clone();
    let name = method.name.clone();
    BoundExpr {
        kind: BoundExprKind::Call {
            callee: Box::new(BoundExpr {
                kind: BoundExprKind::MethodGroup {
                    receiver_is_explicit: false,
                    receiver: Box::new(receiver),
                    name,
                },
                ty: TypeSymbol::Error,
            }),
            arguments,
            method: Some(method),
        },
        ty: return_type,
    }
}

/// A parameterless STATIC call through a resolved [`MethodReference`].
fn call_static(method: &MethodReference) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Call {
            callee: Box::new(BoundExpr {
                kind: BoundExprKind::MethodGroup {
                    receiver_is_explicit: false,
                    receiver: Box::new(BoundExpr {
                        kind: BoundExprKind::TypeReference(method.declaring_type.clone()),
                        ty: method.declaring_type.clone(),
                    }),
                    name: method.name.clone(),
                },
                ty: TypeSymbol::Error,
            }),
            arguments: Vec::new(),
            method: Some(method.clone()),
        },
        ty: method.return_type.clone(),
    }
}

fn instance_method(
    declaring: &TypeSymbol,
    name: &str,
    parameters: Vec<TypeSymbol>,
    return_type: TypeSymbol,
) -> MethodReference {
    MethodReference {
        declaring_type: declaring.clone(),
        name: Box::from(name),
        parameters,
        return_type,
        is_static: false,
        is_vararg: false,
        instantiation: None,
        declaring_instantiation: None,
    }
}

/// Whether any await sits anywhere under `expr`.
fn expr_contains_await(expr: &BoundExpr) -> bool {
    let mut found = false;
    visit_expr(expr, &mut |e| {
        if matches!(e.kind, BoundExprKind::Await { .. }) {
            found = true;
        }
    });
    found
}

/// Whether any await sits anywhere under `statement` (expressions included).
fn stmt_contains_await(statement: &BoundStmt) -> bool {
    let mut found = false;
    visit_stmt_exprs(statement, &mut |e| {
        if matches!(e.kind, BoundExprKind::Await { .. }) {
            found = true;
        }
    });
    found
}

/// Depth-first over an expression and every child expression.
pub(crate) fn visit_expr(expr: &BoundExpr, f: &mut dyn FnMut(&BoundExpr)) {
    f(expr);
    for child in children(expr) {
        visit_expr(child, f);
    }
}

/// The expressions directly under `expr`, in the order they are evaluated.
fn children(expr: &BoundExpr) -> Vec<&BoundExpr> {
    match &expr.kind {
        BoundExprKind::PatternTest(test) => test.children().collect(),
        BoundExprKind::Ref { operand, .. }
        | BoundExprKind::Unary { operand, .. }
        | BoundExprKind::Postfix { operand, .. }
        | BoundExprKind::Cast { operand, .. }
        | BoundExprKind::Conversion { operand, .. }
        | BoundExprKind::TypeTest { operand, .. }
        | BoundExprKind::MakeRef(operand)
        | BoundExprKind::RefType(operand)
        | BoundExprKind::RefValue {
            reference: operand, ..
        }
        | BoundExprKind::Checked(operand)
        | BoundExprKind::Unchecked(operand)
        | BoundExprKind::Throw(operand)
        | BoundExprKind::Dereference { operand }
        | BoundExprKind::AddressOf { operand }
        | BoundExprKind::BaseOf(operand)
        | BoundExprKind::Await { operand, .. } => vec![&**operand],
        BoundExprKind::FieldAccess { receiver, .. }
        | BoundExprKind::PropertyAccess { receiver, .. }
        | BoundExprKind::MethodGroup { receiver, .. } => vec![&**receiver],
        BoundExprKind::Call {
            callee: first,
            arguments: rest,
            ..
        }
        | BoundExprKind::ElementAccess {
            receiver: first,
            indices: rest,
        }
        | BoundExprKind::IndexerAccess {
            receiver: first,
            indices: rest,
            ..
        }
        | BoundExprKind::StackAlloc {
            count: first,
            initializer: rest,
            ..
        } => core::iter::once(&**first).chain(rest).collect(),
        BoundExprKind::ArrayCreation { lengths, elements } => lengths.iter().chain(elements).collect(),
        BoundExprKind::ObjectCreation {
            arguments,
            initializer,
            ..
        } => {
            let mut found: Vec<&BoundExpr> = arguments.iter().collect();
            if let Some(initializer) = initializer {
                initializer_values(initializer, &mut found);
            }
            found
        }
        BoundExprKind::Initialize {
            target,
            initializer,
        } => {
            let mut found = vec![&**target];
            initializer_values(initializer, &mut found);
            found
        }
        BoundExprKind::DelegateCreation { receiver, .. } => receiver.iter().map(|receiver| &**receiver).collect(),
        BoundExprKind::Binary { left, right, .. } | BoundExprKind::NullCoalescing { left, right } => {
            vec![&**left, &**right]
        }
        BoundExprKind::Assignment { target, value, .. } => vec![&**target, &**value],
        BoundExprKind::Conditional {
            condition,
            when_true,
            when_false,
        } => vec![&**condition, &**when_true, &**when_false],
        BoundExprKind::Sequence { spilled, value } => spilled.iter().chain(core::iter::once(&**value)).collect(),
        BoundExprKind::SwitchExpression {
            governing,
            arms,
            fallback,
            ..
        } => {
            let mut found = vec![&**governing];
            for arm in arms {
                found.extend(arm.test.iter().chain(&arm.guard).chain(core::iter::once(&arm.value)));
            }
            found.extend(fallback.iter().map(|fallback| &**fallback));
            found
        }
        BoundExprKind::ArgListLiteral(elements) => elements.iter().collect(),
        BoundExprKind::Literal(_)
        | BoundExprKind::Temp(_)
        | BoundExprKind::Lambda { .. }
        | BoundExprKind::CachedDelegate { .. }
        | BoundExprKind::Local(_)
        | BoundExprKind::This
        | BoundExprKind::Base
        | BoundExprKind::TypeReference(_)
        | BoundExprKind::NamespaceReference(_)
        | BoundExprKind::TypeOf(_)
        | BoundExprKind::SizeOf(_)
        | BoundExprKind::DefaultValue(_)
        | BoundExprKind::ArgListValue
        | BoundExprKind::OmittedCall(_)
        | BoundExprKind::Error => Vec::new(),
    }
}

/// The values an object or collection initializer stores, in order.
fn initializer_values<'a>(initializer: &'a BoundInitializer, found: &mut Vec<&'a BoundExpr>) {
    match initializer {
        BoundInitializer::Object(members) => {
            for member in members {
                match &member.value {
                    BoundMemberInitializerValue::Expression(value) => found.push(value),
                    BoundMemberInitializerValue::Nested(nested) => initializer_values(nested, found),
                }
            }
        }
        BoundInitializer::Collection(elements) => {
            found.extend(elements.iter().flat_map(|element| &element.arguments));
        }
    }
}

/// The expressions `statement` holds itself; a statement inside it holds its own, and a `for` opens its scope first.
fn own_expressions(statement: &BoundStmt) -> Vec<&BoundExpr> {
    match &statement.kind {
        BoundStmtKind::Local { declarators, .. } => declarators
            .iter()
            .filter_map(|declarator| declarator.initializer.as_ref())
            .collect(),
        BoundStmtKind::Expression(expr)
        | BoundStmtKind::Yield(Some(expr), _)
        | BoundStmtKind::Return(Some(expr))
        | BoundStmtKind::Throw(Some(expr))
        | BoundStmtKind::If { condition: expr, .. }
        | BoundStmtKind::While { condition: expr, .. }
        | BoundStmtKind::DoWhile { condition: expr, .. }
        | BoundStmtKind::ForEach { collection: expr, .. }
        | BoundStmtKind::Switch { expression: expr, .. }
        | BoundStmtKind::Lock { expression: expr, .. }
        | BoundStmtKind::Fixed { init: expr, .. } => vec![expr],
        _ => Vec::new(),
    }
}

/// The variables `expr` declares: a declaration pattern's (`x is T n`), and, with `true`, an `out` argument's, which
/// may also name a variable declared before. A switch expression's arm scopes its own, so they are left out.
fn expression_variables(expr: &BoundExpr, f: &mut dyn FnMut(&Box<str>, &TypeSymbol, bool)) {
    match &expr.kind {
        BoundExprKind::PatternTest(test) => {
            for slot in &test.slots {
                f(&slot.name, &slot.ty, false);
            }
        }
        BoundExprKind::TypeTest {
            target,
            declares: Some(name),
            ..
        } => f(name, target, false),
        BoundExprKind::Ref { out: true, operand } => {
            if let BoundExprKind::Local(name) = &operand.kind {
                f(name, &operand.ty, true);
            }
        }
        BoundExprKind::SwitchExpression { governing, .. } => return expression_variables(governing, f),
        _ => {}
    }
    for child in children(expr) {
        expression_variables(child, f);
    }
}

/// Every expression a statement holds, statements recursed.
pub(crate) fn visit_stmt_exprs(statement: &BoundStmt, f: &mut dyn FnMut(&BoundExpr)) {
    match &statement.kind {
        BoundStmtKind::Block(statements) => {
            for inner in statements {
                visit_stmt_exprs(inner, f);
            }
        }
        BoundStmtKind::Local { declarators, .. } => {
            for declarator in declarators {
                if let Some(initializer) = &declarator.initializer {
                    visit_expr(initializer, f);
                }
            }
        }
        BoundStmtKind::Expression(expr) | BoundStmtKind::Throw(Some(expr)) => visit_expr(expr, f),
        BoundStmtKind::Return(Some(expr)) => visit_expr(expr, f),
        BoundStmtKind::Yield(Some(expr), _) => visit_expr(expr, f),
        BoundStmtKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            visit_expr(condition, f);
            visit_stmt_exprs(then_branch, f);
            if let Some(else_branch) = else_branch {
                visit_stmt_exprs(else_branch, f);
            }
        }
        BoundStmtKind::While { condition, body } | BoundStmtKind::DoWhile { body, condition } => {
            visit_expr(condition, f);
            visit_stmt_exprs(body, f);
        }
        BoundStmtKind::For {
            initializer,
            condition,
            iterators,
            body,
        } => {
            for inner in initializer {
                visit_stmt_exprs(inner, f);
            }
            if let Some(condition) = condition {
                visit_expr(condition, f);
            }
            for iterator in iterators {
                visit_stmt_exprs(iterator, f);
            }
            visit_stmt_exprs(body, f);
        }
        BoundStmtKind::ForEach {
            collection, body, ..
        } => {
            visit_expr(collection, f);
            visit_stmt_exprs(body, f);
        }
        BoundStmtKind::Switch {
            expression,
            sections,
            ..
        } => {
            visit_expr(expression, f);
            for section in sections {
                for label in &section.labels {
                    if let lamella_binder::BoundSwitchLabel::Pattern { test, guard, .. } = label {
                        test.iter().chain(guard).for_each(|part| visit_expr(part, f));
                    }
                }
                for inner in &section.statements {
                    visit_stmt_exprs(inner, f);
                }
            }
        }
        BoundStmtKind::Try {
            body,
            catches,
            finally,
        } => {
            visit_stmt_exprs(body, f);
            for catch in catches {
                visit_stmt_exprs(&catch.body, f);
            }
            if let Some(finally) = finally {
                visit_stmt_exprs(finally, f);
            }
        }
        BoundStmtKind::Lock { expression, body } => {
            visit_expr(expression, f);
            visit_stmt_exprs(body, f);
        }
        BoundStmtKind::Using { resource, body } => {
            for inner in resource {
                visit_stmt_exprs(inner, f);
            }
            visit_stmt_exprs(body, f);
        }
        BoundStmtKind::Fixed { init, body, .. } => {
            visit_expr(init, f);
            visit_stmt_exprs(body, f);
        }
        BoundStmtKind::Checked(body)
        | BoundStmtKind::Unchecked(body)
        | BoundStmtKind::Labeled { body, .. } => visit_stmt_exprs(body, f),
        _ => {}
    }
}

/// One await site's route from an enclosing region's dispatch: the state value and the label
/// THIS level branches to for it -- the resume label itself, or the label before a nested `try`
/// (fall in; its own dispatch continues).
#[derive(Clone)]
struct AwaitRoute {
    index: usize,
    target: String,
}

/// A rewritten region: its statements, plus the routes an ENCLOSING dispatch needs for every
/// await suspended inside them.
struct Rewritten {
    statements: Vec<BoundStmt>,
    routes: Vec<AwaitRoute>,
}

struct Rewriter<'a> {
    machine: TypeSymbol,
    /// The type that declares the method, whose object `<>4__this` holds.
    enclosing: TypeSymbol,
    builder: Builder,
    binder: &'a Binder,
    /// The task's result type `T` of a `Task<T>` method, whose `return e;` stores into
    /// [`RESULT_LOCAL`]; `None` for `void` and `Task`.
    result_ty: Option<TypeSymbol>,
    is_static: bool,
    /// Name -> type of every field-backed variable (parameters, user locals, spill temps).
    hoisted: BTreeMap<Box<str>, TypeSymbol>,
    /// The variables in scope, the innermost scope last: the field that keeps each one, or `None` for a variable that
    /// stays in an IL slot because no `await` runs while it lives (a `catch` variable, say).
    scopes: Vec<BTreeMap<Box<str>, Option<Box<str>>>>,
    /// The field each name was given last, in scope or not.
    latest: BTreeMap<Box<str>, Box<str>>,
    /// One entry per await site, in state order: that site's awaiter type.
    awaiters: Vec<TypeSymbol>,
    /// The types of MoveNext's awaiter locals. Sites with the same awaiter type share one local, because no two
    /// registrations run at the same time in one call of MoveNext.
    awaiter_locals: Vec<TypeSymbol>,
    temp_count: usize,
    try_count: usize,
    label_count: usize,
}

impl Rewriter<'_> {
    /// Gives a variable declared in the innermost scope a field, and answers the field's name: the variable's own, or
    /// `<name>5__1` and so on when another type has it.
    fn declare(&mut self, name: &Box<str>, ty: &TypeSymbol) -> Box<str> {
        let mut field = name.clone();
        let mut count = 0;
        while self.hoisted.get(&field).is_some_and(|other| other != ty) {
            count += 1;
            field = format!("<{name}>5__{count}").into();
        }
        self.hoisted.insert(field.clone(), ty.clone());
        self.bind_name(name, Some(field.clone()));
        self.latest.insert(name.clone(), field.clone());
        field
    }

    /// Records where the innermost scope keeps `name`.
    fn bind_name(&mut self, name: &Box<str>, home: Option<Box<str>>) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.clone(), home);
        }
    }

    /// The field that keeps the variable `name` means here, if one does.
    fn field_of(&self, name: &str) -> Option<&Box<str>> {
        match self.scopes.iter().rev().find_map(|scope| scope.get(name)) {
            Some(home) => home.as_ref(),
            None => self.latest.get(name),
        }
    }

    /// The field of a variable at its declaration: the one its block declared ahead, or a new one.
    fn declared_field(&mut self, name: &Box<str>, ty: &TypeSymbol) -> Box<str> {
        match self.field_of(name) {
            Some(field) if self.hoisted.get(field) == Some(ty) => field.clone(),
            _ => self.declare(name, ty),
        }
    }

    /// Opens the scope of a statement list, declaring the list's variables ahead: a switch section may use one that an
    /// earlier section declares.
    fn open_scope<'s>(&mut self, statements: impl Iterator<Item = &'s BoundStmt>) {
        self.scopes.push(BTreeMap::new());
        for statement in statements {
            let mut inner = statement;
            while let BoundStmtKind::Labeled { body, .. } = &inner.kind {
                inner = body;
            }
            if let BoundStmtKind::Local { ty, declarators } = &inner.kind {
                for declarator in declarators {
                    if !self.scopes.last().is_some_and(|scope| scope.contains_key(&declarator.name)) {
                        self.declare(&declarator.name, ty);
                    }
                }
            }
        }
    }

    /// Gives the variables that `exprs` declare their fields.
    fn declare_expression_variables<'s>(&mut self, exprs: impl IntoIterator<Item = &'s BoundExpr>) {
        let mut found: Vec<(Box<str>, TypeSymbol, bool)> = Vec::new();
        for expr in exprs {
            expression_variables(expr, &mut |name, ty, is_out| found.push((name.clone(), ty.clone(), is_out)));
        }
        for (name, ty, is_out) in found {
            let in_a_slot = self.scopes.iter().rev().find_map(|scope| scope.get(&name)).is_some_and(Option::is_none);
            if !(is_out && in_a_slot) {
                self.declared_field(&name, &ty);
            }
        }
    }

    /// A label no other statement of the body has.
    fn fresh_label(&mut self) -> BoundLabel {
        self.label_count += 1;
        BoundLabel::generated(&*format!("<>a__end_{}", self.label_count))
    }

    fn machine_this(&self) -> BoundExpr {
        BoundExpr {
            kind: BoundExprKind::This,
            ty: self.machine.clone(),
        }
    }

    fn state_field(&self) -> BoundExpr {
        field_access(
            &self.machine,
            self.machine_this(),
            STATE,
            &TypeSymbol::Special(SpecialType::Int32),
        )
    }

    /// `this.<>1__state = state = -1;`: this run executes the method's code from here.
    fn set_running(&self, span: Span) -> BoundStmt {
        let int = TypeSymbol::Special(SpecialType::Int32);
        let running = BoundExpr {
            kind: BoundExprKind::Assignment {
                operator: AssignmentOperator::Assign,
                target: Box::new(state_local()),
                value: Box::new(int_expr(-1)),
                checked: false,
            },
            ty: int,
        };
        assign(self.state_field(), running, span)
    }

    /// The local that a registration with an awaiter of type `ty` runs on.
    fn awaiter_local(&mut self, ty: &TypeSymbol) -> BoundExpr {
        let index = match self.awaiter_locals.iter().position(|other| other == ty) {
            Some(index) => index,
            None => {
                self.awaiter_locals.push(ty.clone());
                self.awaiter_locals.len() - 1
            }
        };
        BoundExpr {
            kind: BoundExprKind::Local(awaiter_local_name(index).into()),
            ty: ty.clone(),
        }
    }

    /// `this.<>t__builder.M(arguments);` for one of [`Builder`]'s instance members.
    fn builder_call(&self, method: &MethodReference, arguments: Vec<BoundExpr>, span: Span) -> BoundStmt {
        let receiver = field_access(&self.machine, self.machine_this(), BUILDER, &self.builder.ty);
        stmt(
            BoundStmtKind::Expression(call(receiver, method.clone(), arguments)),
            span,
        )
    }

    /// `if (state == index) goto target;`
    fn dispatch_arm(&self, route: &AwaitRoute, span: Span) -> BoundStmt {
        stmt(
            BoundStmtKind::If {
                condition: BoundExpr {
                    kind: BoundExprKind::Binary {
                        operator: BinaryOperator::Equal,
                        left: Box::new(state_local()),
                        right: Box::new(int_expr(route.index as i64)),
                        checked: false,
                    },
                    ty: TypeSymbol::Special(SpecialType::Boolean),
                },
                then_branch: Box::new(stmt(
                    BoundStmtKind::Goto(BoundLabel::generated(&*route.target)),
                    span,
                )),
                else_branch: None,
            },
            span,
        )
    }

    fn fresh_temp(&mut self, ty: &TypeSymbol) -> Box<str> {
        let name: Box<str> = format!("<>s__{}", self.temp_count).into();
        self.temp_count += 1;
        self.hoisted.insert(name.clone(), ty.clone());
        if let Some(scope) = self.scopes.first_mut() {
            scope.insert(name.clone(), Some(name.clone()));
        }
        name
    }

    /// A read of the object `this` means in the source.
    fn enclosing_instance(&self) -> BoundExpr {
        field_access(&self.machine, self.machine_this(), THIS_FIELD, &self.enclosing)
    }

    fn temp_field(&self, name: &Box<str>) -> BoundExpr {
        let ty = self.hoisted.get(name).cloned().unwrap_or(TypeSymbol::Error);
        field_access(&self.machine, self.machine_this(), name, &ty)
    }

    /// Rewrites one statement (the entry point for the whole body too).
    fn statement(&mut self, statement: &BoundStmt) -> Result<Rewritten, EmitError> {
        let span = statement.span;
        let mut out = Rewritten {
            statements: Vec::new(),
            routes: Vec::new(),
        };
        self.declare_expression_variables(own_expressions(statement));
        match &statement.kind {
            BoundStmtKind::Block(statements) => {
                self.open_scope(statements.iter());
                for inner in statements {
                    let mut rewritten = self.statement(inner)?;
                    out.statements.append(&mut rewritten.statements);
                    out.routes.append(&mut rewritten.routes);
                }
                self.scopes.pop();
            }
            BoundStmtKind::LocalFunction(_) => {
                return Err(EmitError::Unsupported(
                    "a local function reached the async lowering before the closure lowering",
                ));
            }
            BoundStmtKind::Local { ty, declarators } => {
                for declarator in declarators {
                    let field = self.declared_field(&declarator.name, ty);
                    if let Some(initializer) = &declarator.initializer {
                        let value =
                            self.expression(initializer, &mut out.statements, &mut out.routes)?;
                        let target = self.temp_field(&field);
                        out.statements.push(assign(target, value, span));
                    }
                }
            }
            BoundStmtKind::Expression(expr) => {
                self.effect(expr, &mut out.statements, &mut out.routes, span)?;
            }
            BoundStmtKind::Yield(value, operand) => {
                let value = value.as_ref()
                    .map(|expr| self.expression(expr, &mut out.statements, &mut out.routes))
                    .transpose()?;
                out.statements.push(stmt(BoundStmtKind::Yield(value, *operand), span));
            }
            BoundStmtKind::Return(None) => {
                out.statements
                    .push(stmt(BoundStmtKind::Goto(BoundLabel::generated(DONE_LABEL)), span));
            }
            BoundStmtKind::Return(Some(value)) => {
                let Some(result_ty) = self.result_ty.clone() else {
                    return Err(EmitError::Unsupported(
                        "a value-returning return in an async method survived binding",
                    ));
                };
                let value = self.expression(value, &mut out.statements, &mut out.routes)?;
                out.statements
                    .push(assign(result_local(&result_ty), value, span));
                out.statements
                    .push(stmt(BoundStmtKind::Goto(BoundLabel::generated(DONE_LABEL)), span));
            }
            BoundStmtKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let condition =
                    self.expression(condition, &mut out.statements, &mut out.routes)?;
                let mut then_branch = self.statement(then_branch)?;
                out.routes.append(&mut then_branch.routes);
                let else_rewritten = match else_branch {
                    Some(else_branch) => {
                        let mut rewritten = self.statement(else_branch)?;
                        out.routes.append(&mut rewritten.routes);
                        Some(Box::new(stmt(
                            BoundStmtKind::Block(rewritten.statements),
                            span,
                        )))
                    }
                    None => None,
                };
                out.statements.push(stmt(
                    BoundStmtKind::If {
                        condition,
                        then_branch: Box::new(stmt(
                            BoundStmtKind::Block(then_branch.statements),
                            span,
                        )),
                        else_branch: else_rewritten,
                    },
                    span,
                ));
            }
            BoundStmtKind::While { condition, body } => {
                if expr_contains_await(condition) {
                    let mut head: Vec<BoundStmt> = Vec::new();
                    let condition =
                        self.expression(condition, &mut head, &mut out.routes)?;
                    head.push(stmt(
                        BoundStmtKind::If {
                            condition: BoundExpr {
                                kind: BoundExprKind::Unary {
                                    operator: UnaryOperator::Not,
                                    operand: Box::new(condition),
                                    checked: false,
                                },
                                ty: TypeSymbol::Special(SpecialType::Boolean),
                            },
                            then_branch: Box::new(stmt(BoundStmtKind::Break, span)),
                            else_branch: None,
                        },
                        span,
                    ));
                    let mut body = self.statement(body)?;
                    out.routes.append(&mut body.routes);
                    head.append(&mut body.statements);
                    out.statements.push(stmt(
                        BoundStmtKind::While {
                            condition: BoundExpr {
                                kind: BoundExprKind::Literal(Literal::Boolean(true)),
                                ty: TypeSymbol::Special(SpecialType::Boolean),
                            },
                            body: Box::new(stmt(BoundStmtKind::Block(head), span)),
                        },
                        span,
                    ));
                } else {
                    let condition = self.map_variables(condition);
                    let mut body = self.statement(body)?;
                    out.routes.append(&mut body.routes);
                    out.statements.push(stmt(
                        BoundStmtKind::While {
                            condition,
                            body: Box::new(stmt(BoundStmtKind::Block(body.statements), span)),
                        },
                        span,
                    ));
                }
            }
            BoundStmtKind::DoWhile { body, condition } => {
                if expr_contains_await(condition) {
                    let mut body = self.statement(body)?;
                    out.routes.append(&mut body.routes);
                    let mut test: Vec<BoundStmt> = Vec::new();
                    let condition = self.expression(condition, &mut test, &mut out.routes)?;
                    let end = self.fresh_label();
                    test.push(unless(condition, BoundStmtKind::Goto(end.clone()), span));
                    out.statements.push(stmt(
                        BoundStmtKind::For {
                            initializer: Vec::new(),
                            condition: None,
                            iterators: test,
                            body: Box::new(stmt(BoundStmtKind::Block(body.statements), span)),
                        },
                        span,
                    ));
                    out.statements.push(labeled(end, span));
                    return Ok(out);
                }
                let condition = self.map_variables(condition);
                let mut body = self.statement(body)?;
                out.routes.append(&mut body.routes);
                out.statements.push(stmt(
                    BoundStmtKind::DoWhile {
                        body: Box::new(stmt(BoundStmtKind::Block(body.statements), span)),
                        condition,
                    },
                    span,
                ));
            }
            BoundStmtKind::For {
                initializer,
                condition,
                iterators,
                body,
            } => {
                self.open_scope(initializer.iter());
                self.declare_expression_variables(condition);
                let mut rewritten_init: Vec<BoundStmt> = Vec::new();
                for inner in initializer {
                    let mut rewritten = self.statement(inner)?;
                    rewritten_init.append(&mut rewritten.statements);
                    out.routes.append(&mut rewritten.routes);
                }
                out.statements.append(&mut rewritten_init);
                let mut head: Vec<BoundStmt> = Vec::new();
                let condition = match condition {
                    Some(condition) if expr_contains_await(condition) => {
                        let condition = self.expression(condition, &mut head, &mut out.routes)?;
                        head.push(unless(condition, BoundStmtKind::Break, span));
                        None
                    }
                    Some(condition) => Some(self.map_variables(condition)),
                    None => None,
                };
                let mut rewritten_iterators = Vec::with_capacity(iterators.len());
                for iterator in iterators {
                    let mut rewritten = self.statement(iterator)?;
                    rewritten_iterators.append(&mut rewritten.statements);
                    out.routes.append(&mut rewritten.routes);
                }
                let mut body = self.statement(body)?;
                out.routes.append(&mut body.routes);
                head.append(&mut body.statements);
                out.statements.push(stmt(
                    BoundStmtKind::For {
                        initializer: Vec::new(),
                        condition,
                        iterators: rewritten_iterators,
                        body: Box::new(stmt(BoundStmtKind::Block(head), span)),
                    },
                    span,
                ));
                self.scopes.pop();
            }
            BoundStmtKind::ForEach {
                name,
                element_type,
                collection,
                element_conversion,
                body,
            } => {
                let collection =
                    self.expression(collection, &mut out.statements, &mut out.routes)?;
                self.scopes.push(BTreeMap::new());
                if stmt_contains_await(body) {
                    self.foreach_over_fields(
                        name,
                        element_type,
                        collection,
                        element_conversion.as_deref(),
                        body,
                        &mut out,
                        span,
                    )?;
                    self.scopes.pop();
                    return Ok(out);
                }
                self.bind_name(name, None);
                let mut body = self.statement(body)?;
                self.scopes.pop();
                out.routes.append(&mut body.routes);
                out.statements.push(stmt(
                    BoundStmtKind::ForEach {
                        name: name.clone(),
                        element_type: element_type.clone(),
                        collection,
                        element_conversion: element_conversion.clone(),
                        body: Box::new(stmt(BoundStmtKind::Block(body.statements), span)),
                    },
                    span,
                ));
            }
            BoundStmtKind::Try {
                body,
                catches,
                finally,
            } => {
                let try_id = self.try_count;
                self.try_count += 1;
                let mut inner = self.statement(body)?;
                let mut protected: Vec<BoundStmt> = inner
                    .routes
                    .iter()
                    .map(|route| self.dispatch_arm(route, span))
                    .collect();
                protected.append(&mut inner.statements);
                let mut rewritten_catches: Vec<BoundCatch> = Vec::new();
                for catch in catches {
                    if stmt_contains_await(&catch.body) {
                        return Err(EmitError::Unsupported(
                            "an await inside a catch clause survived binding",
                        ));
                    }
                    self.scopes.push(BTreeMap::new());
                    if let Some(name) = &catch.name {
                        self.bind_name(name, None);
                    }
                    self.declare_expression_variables(&catch.filter);
                    let filter = catch.filter.as_ref().map(|filter| self.map_variables(filter));
                    let mut rewritten = self.statement(&catch.body)?;
                    self.scopes.pop();
                    out.routes.append(&mut rewritten.routes);
                    rewritten_catches.push(BoundCatch {
                        exception_type: catch.exception_type.clone(),
                        name: catch.name.clone(),
                        filter,
                        body: Box::new(stmt(BoundStmtKind::Block(rewritten.statements), span)),
                        span: catch.span,
                    });
                }
                let rewritten_finally = match finally {
                    Some(finally) => {
                        if stmt_contains_await(finally) {
                            return Err(EmitError::Unsupported(
                                "an await inside a finally clause survived binding",
                            ));
                        }
                        let mut rewritten = self.statement(finally)?;
                        out.routes.append(&mut rewritten.routes);
                        Some(Box::new(stmt(
                            BoundStmtKind::If {
                                condition: BoundExpr {
                                    kind: BoundExprKind::Binary {
                                        operator: BinaryOperator::LessThan,
                                        left: Box::new(state_local()),
                                        right: Box::new(int_expr(0)),
                                        checked: false,
                                    },
                                    ty: TypeSymbol::Special(SpecialType::Boolean),
                                },
                                then_branch: Box::new(stmt(
                                    BoundStmtKind::Block(rewritten.statements),
                                    span,
                                )),
                                else_branch: None,
                            },
                            span,
                        )))
                    }
                    None => None,
                };
                let had_inner_awaits = !inner.routes.is_empty();
                if had_inner_awaits {
                    let label = before_try_label(try_id);
                    out.statements.push(stmt(
                        BoundStmtKind::Labeled {
                            label: BoundLabel::generated(&*label),
                            body: Box::new(stmt(BoundStmtKind::Empty, span)),
                        },
                        span,
                    ));
                    for route in &inner.routes {
                        out.routes.push(AwaitRoute {
                            index: route.index,
                            target: label.clone(),
                        });
                    }
                }
                out.statements.push(stmt(
                    BoundStmtKind::Try {
                        body: Box::new(stmt(BoundStmtKind::Block(protected), span)),
                        catches: rewritten_catches,
                        finally: rewritten_finally,
                    },
                    span,
                ));
            }
            BoundStmtKind::Switch {
                expression,
                sections,
                subject,
            } => {
                let label_awaits = sections.iter().flat_map(|section| &section.labels).any(|label| {
                    matches!(label, lamella_binder::BoundSwitchLabel::Pattern { test, guard, .. }
                        if test.iter().chain(guard).any(expr_contains_await))
                });
                if label_awaits {
                    return Err(EmitError::Unsupported("an await in a case label's guard"));
                }
                let expression =
                    self.expression(expression, &mut out.statements, &mut out.routes)?;
                let mut rewritten_sections = Vec::new();
                self.open_scope(sections.iter().flat_map(|section| &section.statements));
                for section in sections {
                    self.scopes.push(BTreeMap::new());
                    let mut labels = Vec::with_capacity(section.labels.len());
                    for label in &section.labels {
                        labels.push(match label {
                            BoundSwitchLabel::Pattern {
                                test,
                                guard,
                                ..
                            } => {
                                self.declare_expression_variables(test.iter().chain(guard));
                                let mut label = label.clone();
                                if let BoundSwitchLabel::Pattern { test, guard, .. } = &mut label {
                                    for part in test.iter_mut().chain(guard) {
                                        *part = self.map_variables(part);
                                    }
                                }
                                label
                            }
                            _ => label.clone(),
                        });
                    }
                    let mut statements = Vec::new();
                    for inner in &section.statements {
                        let mut rewritten = self.statement(inner)?;
                        statements.append(&mut rewritten.statements);
                        out.routes.append(&mut rewritten.routes);
                    }
                    self.scopes.pop();
                    rewritten_sections.push(BoundSwitchSection {
                        labels,
                        label_variables: Default::default(),
                        has_incoming_jump: section.has_incoming_jump,
                        statements,
                    });
                }
                self.scopes.pop();
                out.statements.push(stmt(
                    BoundStmtKind::Switch {
                        expression,
                        sections: rewritten_sections,
                        subject: subject.clone(),
                    },
                    span,
                ));
            }
            BoundStmtKind::Throw(Some(expr)) => {
                let rewritten = self.expression(expr, &mut out.statements, &mut out.routes)?;
                out.statements
                    .push(stmt(BoundStmtKind::Throw(Some(rewritten)), span));
            }
            BoundStmtKind::Labeled { label, body } => {
                let mut body = self.statement(body)?;
                out.routes.append(&mut body.routes);
                out.statements.push(stmt(
                    BoundStmtKind::Labeled {
                        label: label.clone(),
                        body: Box::new(stmt(BoundStmtKind::Block(body.statements), span)),
                    },
                    span,
                ));
            }
            BoundStmtKind::Checked(body) => {
                let mut body = self.statement(body)?;
                out.routes.append(&mut body.routes);
                out.statements.push(stmt(
                    BoundStmtKind::Checked(Box::new(stmt(
                        BoundStmtKind::Block(body.statements),
                        span,
                    ))),
                    span,
                ));
            }
            BoundStmtKind::Unchecked(body) => {
                let mut body = self.statement(body)?;
                out.routes.append(&mut body.routes);
                out.statements.push(stmt(
                    BoundStmtKind::Unchecked(Box::new(stmt(
                        BoundStmtKind::Block(body.statements),
                        span,
                    ))),
                    span,
                ));
            }
            BoundStmtKind::Using { resource, body } => {
                let mut rewritten_resource: Vec<BoundStmt> = Vec::new();
                self.open_scope(resource.iter());
                for inner in resource {
                    let mut rewritten = self.statement(inner)?;
                    rewritten_resource.append(&mut rewritten.statements);
                    out.routes.append(&mut rewritten.routes);
                }
                let mut body = self.statement(body)?;
                self.scopes.pop();
                out.routes.append(&mut body.routes);
                out.statements.push(stmt(
                    BoundStmtKind::Using {
                        resource: rewritten_resource,
                        body: Box::new(stmt(BoundStmtKind::Block(body.statements), span)),
                    },
                    span,
                ));
            }
            BoundStmtKind::Lock { expression, body } => {
                let expression =
                    self.expression(expression, &mut out.statements, &mut out.routes)?;
                let mut body = self.statement(body)?;
                out.routes.append(&mut body.routes);
                out.statements.push(stmt(
                    BoundStmtKind::Lock {
                        expression,
                        body: Box::new(stmt(BoundStmtKind::Block(body.statements), span)),
                    },
                    span,
                ));
            }
            BoundStmtKind::Fixed {
                name,
                element,
                init,
                body,
            } => {
                if stmt_contains_await(body) {
                    return Err(EmitError::Unsupported(
                        "an await inside a fixed body is not lowered yet (the pin lives in an IL \
                         slot that would die at the suspension)",
                    ));
                }
                let init = self.expression(init, &mut out.statements, &mut out.routes)?;
                self.scopes.push(BTreeMap::new());
                self.bind_name(name, None);
                let mut body = self.statement(body)?;
                self.scopes.pop();
                out.routes.append(&mut body.routes);
                out.statements.push(stmt(
                    BoundStmtKind::Fixed {
                        name: name.clone(),
                        element: element.clone(),
                        init,
                        body: Box::new(stmt(BoundStmtKind::Block(body.statements), span)),
                    },
                    span,
                ));
            }
            BoundStmtKind::Empty
            | BoundStmtKind::Break
            | BoundStmtKind::Continue
            | BoundStmtKind::Throw(None)
            | BoundStmtKind::Goto(_)
            | BoundStmtKind::GotoSwitch(_)
            | BoundStmtKind::Error => {
                out.statements.push(statement.clone());
            }
        }
        Ok(out)
    }

    /// A `foreach` over an array whose body awaits: the array and the index live in fields, and the loop is the `for`
    /// the statement stands for (ECMA-334 7th ed 13.9.5, The foreach statement).
    #[allow(clippy::too_many_arguments)]
    fn foreach_over_fields(
        &mut self,
        name: &Box<str>,
        element_type: &TypeSymbol,
        collection: BoundExpr,
        element_conversion: Option<&BoundExpr>,
        body: &BoundStmt,
        out: &mut Rewritten,
        span: Span,
    ) -> Result<(), EmitError> {
        let TypeSymbol::Array { element, .. } = &collection.ty else {
            return Err(EmitError::Unsupported(
                "foreach over a non-array collection is not lowered yet",
            ));
        };
        let element = (**element).clone();
        let int = TypeSymbol::Special(SpecialType::Int32);
        let array = self.fresh_temp(&collection.ty);
        let index = self.fresh_temp(&int);
        out.statements.push(assign(self.temp_field(&array), collection, span));
        out.statements.push(assign(self.temp_field(&index), int_expr(0), span));
        let current = BoundExpr {
            kind: BoundExprKind::ElementAccess {
                receiver: Box::new(self.temp_field(&array)),
                indices: vec![self.temp_field(&index)],
            },
            ty: element,
        };
        let current = match element_conversion {
            Some(conversion) => BoundExpr {
                kind: BoundExprKind::Sequence {
                    spilled: vec![current],
                    value: Box::new(conversion.clone()),
                },
                ty: element_type.clone(),
            },
            None => current,
        };
        let variable = self.declare(name, element_type);
        let mut statements = vec![assign(self.temp_field(&variable), current, span)];
        let mut body = self.statement(body)?;
        out.routes.append(&mut body.routes);
        statements.append(&mut body.statements);
        let array_type = TypeSymbol::Named([Box::from("System"), Box::from("Array")].into());
        let length = BoundExpr {
            kind: BoundExprKind::PropertyAccess {
                receiver: Box::new(self.temp_field(&array)),
                declaring_type: array_type.clone(),
                setter_declaring_type: array_type,
                getter_instantiation: None,
                setter_instantiation: None,
                name: Box::from("Length"),
            },
            ty: int.clone(),
        };
        let binary = |operator, left, right, ty| BoundExpr {
            kind: BoundExprKind::Binary {
                operator,
                left: Box::new(left),
                right: Box::new(right),
                checked: false,
            },
            ty,
        };
        let boolean = TypeSymbol::Special(SpecialType::Boolean);
        let more = binary(BinaryOperator::LessThan, self.temp_field(&index), length, boolean);
        let next = binary(BinaryOperator::Add, self.temp_field(&index), int_expr(1), int);
        out.statements.push(stmt(
            BoundStmtKind::For {
                initializer: Vec::new(),
                condition: Some(more),
                iterators: vec![assign(self.temp_field(&index), next, span)],
                body: Box::new(stmt(BoundStmtKind::Block(statements), span)),
            },
            span,
        ));
        Ok(())
    }

    /// Rewrites an expression whose value nobody uses, an expression statement's.
    fn effect(
        &mut self,
        expr: &BoundExpr,
        pre: &mut Vec<BoundStmt>,
        routes: &mut Vec<AwaitRoute>,
        span: Span,
    ) -> Result<(), EmitError> {
        match &expr.kind {
            BoundExprKind::Await { .. } => self.expand_await_statement(expr, pre, routes, span),
            BoundExprKind::Conditional {
                condition,
                when_true,
                when_false,
            } if expr_contains_await(when_true) || expr_contains_await(when_false) => {
                let condition = self.expression(condition, pre, routes)?;
                let mut branches = Vec::with_capacity(2);
                for value in [when_true, when_false] {
                    let mut branch = Vec::new();
                    self.effect(value, &mut branch, routes, span)?;
                    branches.push(Box::new(stmt(BoundStmtKind::Block(branch), span)));
                }
                let else_branch = branches.pop();
                let Some(then_branch) = branches.pop() else {
                    return Err(EmitError::Unsupported("a conditional without its branches"));
                };
                pre.push(stmt(
                    BoundStmtKind::If {
                        condition,
                        then_branch,
                        else_branch,
                    },
                    span,
                ));
                Ok(())
            }
            BoundExprKind::Sequence { spilled, value } if expr_contains_await(expr) => {
                let value = self.open_sequence(spilled, value, pre, routes)?;
                self.effect(&value, pre, routes, span)
            }
            BoundExprKind::Literal(_) | BoundExprKind::DefaultValue(_) => Ok(()),
            _ => {
                let rewritten = self.expression(expr, pre, routes)?;
                pre.push(stmt(BoundStmtKind::Expression(rewritten), span));
                Ok(())
            }
        }
    }

    /// Rewrites an expression whose value is used. Its awaits expand into `pre`, its variables read from their fields,
    /// and the expression returned is evaluated after `pre` ran. So whatever the source evaluates before an await is in
    /// `pre` as well.
    fn expression(
        &mut self,
        expr: &BoundExpr,
        pre: &mut Vec<BoundStmt>,
        routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        if !expr_contains_await(expr) {
            return Ok(self.map_variables(expr));
        }
        let ty = expr.ty.clone();
        let span = Span::empty_at(0);
        let kind = match &expr.kind {
            BoundExprKind::Dereference { operand } if let Some(c) = conditional_reference::choice(operand) => return self.lower_choice(expr, c, false, pre, routes),
            BoundExprKind::Dereference { operand } if receivers::ref_invocation(operand) => return self.awaited_ref_call(expr, operand, pre, routes),
            BoundExprKind::PatternTest(test) => BoundExprKind::PatternTest(Box::new(
                test.try_map_children(|part| self.expression(part, pre, routes))?,
            )),
            BoundExprKind::Await { .. } => return self.expand_await_value(expr, pre, routes),
            BoundExprKind::Call {
                callee,
                arguments,
                method,
            } => {
                let keep = arguments.iter().any(expr_contains_await);
                let callee = match &callee.kind {
                    BoundExprKind::MethodGroup {
                        receiver,
                        name,
                        receiver_is_explicit,
                    } => BoundExpr {
                        kind: BoundExprKind::MethodGroup {
                            receiver: Box::new(self.receiver(receiver, keep, pre, routes)?),
                            name: name.clone(),
                            receiver_is_explicit: *receiver_is_explicit,
                        },
                        ty: callee.ty.clone(),
                    },
                    _ => self.map_variables(callee),
                };
                BoundExprKind::Call {
                    callee: Box::new(callee),
                    arguments: self.operands(arguments, false, pre, routes)?,
                    method: method.clone(),
                }
            }
            BoundExprKind::ObjectCreation {
                arguments,
                constructor,
                initializer,
            } => {
                let arguments = self.operands(arguments, false, pre, routes)?;
                let awaits = initializer.as_ref().is_some_and(|initializer| {
                    let mut values = Vec::new();
                    initializer_values(initializer, &mut values);
                    values.into_iter().any(expr_contains_await)
                });
                if let (true, Some(initializer)) = (awaits, initializer) {
                    let object = self.fresh_temp(&ty);
                    let created = if constructor.is_none() && arguments.is_empty() && self.binder.is_value_type(&ty) {
                        BoundExprKind::DefaultValue(ty.clone())
                    } else {
                        BoundExprKind::ObjectCreation {
                            arguments,
                            constructor: constructor.clone(),
                            initializer: None,
                        }
                    };
                    pre.push(assign(self.temp_field(&object), BoundExpr { kind: created, ty }, span));
                    self.initialize(&object, initializer, &|one| one, pre, routes)?;
                    return Ok(self.temp_field(&object));
                }
                BoundExprKind::ObjectCreation {
                    arguments,
                    constructor: constructor.clone(),
                    initializer: initializer.as_ref().map(|initializer| {
                        let mut mapped = initializer.clone();
                        for_each_value(&mut mapped, &mut |value| *value = self.map_variables(value));
                        mapped
                    }),
                }
            }
            BoundExprKind::Binary {
                operator: operator @ (BinaryOperator::LogicalAnd | BinaryOperator::LogicalOr),
                left,
                right,
                checked,
            } => {
                let left = self.expression(left, pre, routes)?;
                if expr_contains_await(right) {
                    let result = self.fresh_temp(&ty);
                    pre.push(assign(self.temp_field(&result), left, span));
                    let decided = self.temp_field(&result);
                    let branch = self.branch(right, &result, routes, span)?;
                    pre.push(stmt(
                        BoundStmtKind::If {
                            condition: if *operator == BinaryOperator::LogicalAnd { decided } else { not(decided) },
                            then_branch: Box::new(stmt(BoundStmtKind::Block(branch), span)),
                            else_branch: None,
                        },
                        span,
                    ));
                    return Ok(self.temp_field(&result));
                }
                BoundExprKind::Binary {
                    operator: *operator,
                    left: Box::new(left),
                    right: Box::new(self.map_variables(right)),
                    checked: *checked,
                }
            }
            BoundExprKind::Binary {
                operator,
                left,
                right,
                checked,
            } => BoundExprKind::Binary {
                operator: *operator,
                left: Box::new(self.operand(left, expr_contains_await(right), pre, routes)?),
                right: Box::new(self.expression(right, pre, routes)?),
                checked: *checked,
            },
            BoundExprKind::Conditional {
                condition,
                when_true,
                when_false,
            } => {
                let condition = self.expression(condition, pre, routes)?;
                if expr_contains_await(when_true) || expr_contains_await(when_false) {
                    let result = self.fresh_temp(&ty);
                    let then_branch = self.branch(when_true, &result, routes, span)?;
                    let else_branch = self.branch(when_false, &result, routes, span)?;
                    pre.push(stmt(
                        BoundStmtKind::If {
                            condition,
                            then_branch: Box::new(stmt(BoundStmtKind::Block(then_branch), span)),
                            else_branch: Some(Box::new(stmt(BoundStmtKind::Block(else_branch), span))),
                        },
                        span,
                    ));
                    return Ok(self.temp_field(&result));
                }
                BoundExprKind::Conditional {
                    condition: Box::new(condition),
                    when_true: Box::new(self.map_variables(when_true)),
                    when_false: Box::new(self.map_variables(when_false)),
                }
            }
            BoundExprKind::NullCoalescing { left, right } => {
                let left = self.expression(left, pre, routes)?;
                if expr_contains_await(right) {
                    if self.binder.is_value_type(&ty) {
                        return Err(EmitError::Unsupported(
                            "an await under ?? with a value type on its left is not lowered yet",
                        ));
                    }
                    let result = self.fresh_temp(&ty);
                    pre.push(assign(self.temp_field(&result), left, span));
                    let branch = self.branch(right, &result, routes, span)?;
                    pre.push(stmt(
                        BoundStmtKind::If {
                            condition: is_null(self.temp_field(&result)),
                            then_branch: Box::new(stmt(BoundStmtKind::Block(branch), span)),
                            else_branch: None,
                        },
                        span,
                    ));
                    return Ok(self.temp_field(&result));
                }
                BoundExprKind::NullCoalescing {
                    left: Box::new(left),
                    right: Box::new(self.map_variables(right)),
                }
            }
            BoundExprKind::Sequence { spilled, value } => {
                let value = self.open_sequence(spilled, value, pre, routes)?;
                return self.expression(&value, pre, routes);
            }
            BoundExprKind::SwitchExpression {
                governing,
                subject,
                arms,
                fallback,
            } => {
                let governing = self.expression(governing, pre, routes)?;
                let arm_awaits = |arm: &BoundSwitchArm| {
                    arm.test.iter().chain(&arm.guard).chain(core::iter::once(&arm.value)).any(expr_contains_await)
                };
                if arms.iter().any(arm_awaits) {
                    return self.switch_expression(governing, subject, arms, fallback.as_deref(), &ty, pre, routes);
                }
                let mapped = self.map_variables(&BoundExpr {
                    kind: BoundExprKind::SwitchExpression {
                        governing: Box::new(int_expr(0)),
                        subject: subject.clone(),
                        arms: arms.clone(),
                        fallback: fallback.clone(),
                    },
                    ty: ty.clone(),
                });
                let BoundExprKind::SwitchExpression {
                    subject,
                    arms,
                    fallback,
                    ..
                } = mapped.kind
                else {
                    return Err(EmitError::Unsupported("a switch expression that did not map to one"));
                };
                BoundExprKind::SwitchExpression {
                    governing: Box::new(governing),
                    subject,
                    arms,
                    fallback,
                }
            }
            BoundExprKind::Assignment {
                operator,
                target,
                value,
                checked,
            } => {
                let keep = expr_contains_await(value);
                let target = self.variable(target, keep, pre, routes)?;
                if keep && *operator != AssignmentOperator::Assign {
                    let copy = self.fresh_temp(&target.ty);
                    pre.push(assign(self.temp_field(&copy), target.clone(), span));
                    let value = self.expression(value, pre, routes)?;
                    pre.push(stmt(
                        BoundStmtKind::Expression(BoundExpr {
                            kind: BoundExprKind::Assignment {
                                operator: *operator,
                                target: Box::new(self.temp_field(&copy)),
                                value: Box::new(value),
                                checked: *checked,
                            },
                            ty: ty.clone(),
                        }),
                        span,
                    ));
                    BoundExprKind::Assignment {
                        operator: AssignmentOperator::Assign,
                        target: Box::new(target),
                        value: Box::new(self.temp_field(&copy)),
                        checked: *checked,
                    }
                } else {
                    BoundExprKind::Assignment {
                        operator: *operator,
                        target: Box::new(target),
                        value: Box::new(self.expression(value, pre, routes)?),
                        checked: *checked,
                    }
                }
            }
            BoundExprKind::Conversion {
                operand,
                conversion,
            } => BoundExprKind::Conversion {
                operand: Box::new(self.expression(operand, pre, routes)?),
                conversion: conversion.clone(),
            },
            BoundExprKind::Cast { operand, checked } => BoundExprKind::Cast {
                operand: Box::new(self.expression(operand, pre, routes)?),
                checked: *checked,
            },
            BoundExprKind::Checked(operand) => BoundExprKind::Checked(Box::new(self.expression(operand, pre, routes)?)),
            BoundExprKind::Unchecked(operand) => {
                BoundExprKind::Unchecked(Box::new(self.expression(operand, pre, routes)?))
            }
            BoundExprKind::Throw(operand) => BoundExprKind::Throw(Box::new(self.expression(operand, pre, routes)?)),
            BoundExprKind::TypeTest {
                operation,
                operand,
                target,
                declares,
            } => {
                let operand = self.expression(operand, pre, routes)?;
                return Ok(self.type_test(*operation, operand, target, declares.as_ref(), &ty));
            }
            BoundExprKind::Unary {
                operator,
                operand,
                checked,
            } => BoundExprKind::Unary {
                operator: *operator,
                operand: Box::new(match operator {
                    UnaryOperator::PreIncrement | UnaryOperator::PreDecrement => {
                        self.variable(operand, false, pre, routes)?
                    }
                    _ => self.expression(operand, pre, routes)?,
                }),
                checked: *checked,
            },
            BoundExprKind::Postfix {
                operator,
                operand,
                step,
                checked,
            } => BoundExprKind::Postfix {
                operator: *operator,
                operand: Box::new(self.variable(operand, false, pre, routes)?),
                step: step.clone(),
                checked: *checked,
            },
            BoundExprKind::FieldAccess { .. }
            | BoundExprKind::PropertyAccess { .. }
            | BoundExprKind::ElementAccess { .. } => return self.variable(expr, false, pre, routes),
            BoundExprKind::ArrayCreation { lengths, elements } => {
                let keep = elements.iter().any(expr_contains_await);
                BoundExprKind::ArrayCreation {
                    lengths: self.operands(lengths, keep, pre, routes)?,
                    elements: self.operands(elements, false, pre, routes)?,
                }
            }
            BoundExprKind::DelegateCreation {
                delegate_type,
                target,
                receiver,
                virtual_slot,
            } => BoundExprKind::DelegateCreation {
                delegate_type: delegate_type.clone(),
                target: target.clone(),
                receiver: match receiver {
                    Some(receiver) => Some(Box::new(self.expression(receiver, pre, routes)?)),
                    None => None,
                },
                virtual_slot: *virtual_slot,
            },
            _ => {
                return Err(EmitError::Unsupported(
                    "an await under this expression form is not lowered yet",
                ));
            }
        };
        Ok(BoundExpr { kind, ty })
    }

    /// Rewrites an expression that names a variable: an assignment's target, a `ref` argument, the receiver of a value
    /// type's member. With `keep` an await follows, so what leads to the variable is evaluated into fields now -- an
    /// array and its indices, the object that holds a field -- and the variable is reached through them afterwards.
    fn variable(
        &mut self,
        expr: &BoundExpr,
        keep: bool,
        pre: &mut Vec<BoundStmt>,
        routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        let kind = match &expr.kind {
            _ if let Some(c) = self.variable_choice(expr, keep) => return self.lower_choice_variable(expr, c, keep, pre, routes),
            BoundExprKind::Local(_) | BoundExprKind::This => return Ok(self.map_variables(expr)),
            BoundExprKind::FieldAccess {
                receiver,
                name,
                field,
            } => BoundExprKind::FieldAccess {
                receiver: Box::new(self.receiver(receiver, keep, pre, routes)?),
                name: name.clone(),
                field: field.clone(),
            },
            BoundExprKind::PropertyAccess {
                receiver,
                declaring_type,
                setter_declaring_type,
                getter_instantiation,
                setter_instantiation,
                name,
            } => BoundExprKind::PropertyAccess {
                receiver: Box::new(self.receiver(receiver, keep, pre, routes)?),
                declaring_type: declaring_type.clone(),
                setter_declaring_type: setter_declaring_type.clone(),
                getter_instantiation: getter_instantiation.clone(),
                setter_instantiation: setter_instantiation.clone(),
                name: name.clone(),
            },
            BoundExprKind::ElementAccess { receiver, indices } => {
                let keep_receiver = keep || indices.iter().any(expr_contains_await);
                BoundExprKind::ElementAccess {
                    receiver: Box::new(self.operand(receiver, keep_receiver, pre, routes)?),
                    indices: self.operands(indices, keep, pre, routes)?,
                }
            }
            BoundExprKind::IndexerAccess {
                receiver,
                indices,
                setter,
            } => {
                let keep_receiver = keep || indices.iter().any(expr_contains_await);
                BoundExprKind::IndexerAccess {
                    receiver: Box::new(self.receiver(receiver, keep_receiver, pre, routes)?),
                    indices: self.operands(indices, keep, pre, routes)?,
                    setter: setter.clone(),
                }
            }
            _ => return self.operand(expr, keep, pre, routes),
        };
        Ok(BoundExpr {
            kind,
            ty: expr.ty.clone(),
        })
    }

    /// Rewrites the receiver of a member. A value type's member works on the variable itself, not on a copy of its
    /// value, so that receiver stays a variable.
    fn receiver(
        &mut self,
        receiver: &BoundExpr,
        keep: bool,
        pre: &mut Vec<BoundStmt>,
        routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        match &receiver.kind {
            BoundExprKind::TypeReference(_) | BoundExprKind::NamespaceReference(_) | BoundExprKind::Base => {
                Ok(self.map_variables(receiver))
            }
            _ if self.binder.is_value_type(&receiver.ty) => self.variable(receiver, keep, pre, routes),
            _ => self.operand(receiver, keep, pre, routes),
        }
    }

    /// Rewrites an operand, and with `keep` evaluates it into a field now, because an await follows it.
    fn operand(
        &mut self,
        expr: &BoundExpr,
        keep: bool,
        pre: &mut Vec<BoundStmt>,
        routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        let value = self.expression(expr, pre, routes)?;
        if keep {
            self.spill(value, pre, Span::empty_at(0))
        } else {
            Ok(value)
        }
    }

    /// Rewrites operands that are evaluated left to right, keeping each one that an await follows: one in a later
    /// operand, or with `keep_all` one after them all. A `ref` or `out` argument keeps what names its variable.
    fn operands(
        &mut self,
        operands: &[BoundExpr],
        keep_all: bool,
        pre: &mut Vec<BoundStmt>,
        routes: &mut Vec<AwaitRoute>,
    ) -> Result<Vec<BoundExpr>, EmitError> {
        let mut rewritten = Vec::with_capacity(operands.len());
        for (index, operand) in operands.iter().enumerate() {
            let keep = keep_all || operands[index + 1..].iter().any(expr_contains_await);
            rewritten.push(match &operand.kind {
                BoundExprKind::Ref {
                    out,
                    operand: variable,
                } => BoundExpr {
                    kind: BoundExprKind::Ref {
                        out: *out,
                        operand: Box::new(self.variable(variable, keep, pre, routes)?),
                    },
                    ty: operand.ty.clone(),
                },
                _ => self.operand(operand, keep, pre, routes)?,
            });
        }
        Ok(rewritten)
    }

    /// The statements that evaluate `value` and store it in the field `result`. A throw expression stores nothing.
    fn branch(
        &mut self,
        value: &BoundExpr,
        result: &Box<str>,
        routes: &mut Vec<AwaitRoute>,
        span: Span,
    ) -> Result<Vec<BoundStmt>, EmitError> {
        let mut branch = Vec::new();
        if let BoundExprKind::Throw(exception) = &value.kind {
            let exception = self.expression(exception, &mut branch, routes)?;
            branch.push(stmt(BoundStmtKind::Throw(Some(exception)), span));
        } else {
            let value = self.expression(value, &mut branch, routes)?;
            branch.push(assign(self.temp_field(result), value, span));
        }
        Ok(branch)
    }

    /// Keeps a sequence's operands in fields, in order, and answers its value with each one read from there. The value
    /// is not rewritten yet.
    fn open_sequence(
        &mut self,
        spilled: &[BoundExpr],
        value: &BoundExpr,
        pre: &mut Vec<BoundStmt>,
        routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        if let Some(result) = self.local_receiver_suffix(spilled, value, pre, routes) { return result; }
        let mut temps = Vec::with_capacity(spilled.len());
        for operand in spilled {
            // A call without a result has no value to keep, so it runs where it stands.
            if operand.ty.is_void() {
                self.effect(operand, pre, routes, Span::empty_at(0))?;
                continue;
            }
            if let BoundExprKind::Ref { operand: place, .. } = &operand.kind {
                // An address cannot be kept across an await. The variable that it points to is a field of the
                // machine or a static field, so its address is taken again where it is used.
                if self.is_fixed_variable(place) {
                    temps.push(operand.kind.clone());
                    continue;
                }
                return Err(EmitError::Unsupported(
                    "an await beside an address the compiler holds is not lowered yet",
                ));
            }
            let kept = self.operand(operand, true, pre, routes)?;
            temps.push(match kept.kind {
                BoundExprKind::FieldAccess { name, .. } => BoundExprKind::Local(name),
                kind => kind,
            });
        }
        Ok(with_temps(value, &temps))
    }

    /// Whether `place` is one variable however often it is named: a local, `this`, a static field, or a field of
    /// such a structure.
    fn is_fixed_variable(&self, place: &BoundExpr) -> bool {
        match &place.kind {
            BoundExprKind::Local(_) | BoundExprKind::This => true,
            BoundExprKind::FieldAccess { receiver, field: Some(field), .. } => {
                field.is_static
                    || matches!(receiver.kind, BoundExprKind::This)
                    || self.binder.is_value_type(&receiver.ty) && self.is_fixed_variable(receiver)
            }
            _ => false,
        }
    }

    /// A switch expression with an await in an arm: each arm is an `if` around its own awaits, and the one that runs
    /// stores the value and leaves.
    #[allow(clippy::too_many_arguments)]
    fn switch_expression(
        &mut self,
        governing: BoundExpr,
        subject: &Box<str>,
        arms: &[BoundSwitchArm],
        fallback: Option<&BoundExpr>,
        ty: &TypeSymbol,
        pre: &mut Vec<BoundStmt>,
        routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        let span = Span::empty_at(0);
        let result = self.fresh_temp(ty);
        let end = self.fresh_label();
        self.scopes.push(BTreeMap::new());
        let governed = self.fresh_temp(&governing.ty);
        self.bind_name(subject, Some(governed.clone()));
        pre.push(assign(self.temp_field(&governed), governing, span));
        for arm in arms {
            self.scopes.push(BTreeMap::new());
            self.declare_expression_variables(arm.test.iter().chain(&arm.guard).chain(core::iter::once(&arm.value)));
            let mut tested = Vec::new();
            let mut guarded = Vec::new();
            let test = match &arm.test {
                Some(test) => Some(self.expression(test, pre, routes)?),
                None => None,
            };
            let guard = match &arm.guard {
                Some(guard) => Some(self.expression(guard, &mut tested, routes)?),
                None => None,
            };
            guarded.append(&mut self.branch(&arm.value, &result, routes, span)?);
            guarded.push(stmt(BoundStmtKind::Goto(end.clone()), span));
            let when = |condition: Option<BoundExpr>, then: Vec<BoundStmt>| match condition {
                Some(condition) => vec![stmt(
                    BoundStmtKind::If {
                        condition,
                        then_branch: Box::new(stmt(BoundStmtKind::Block(then), span)),
                        else_branch: None,
                    },
                    span,
                )],
                None => then,
            };
            tested.append(&mut when(guard, guarded));
            pre.append(&mut when(test, tested));
            self.scopes.pop();
        }
        if let Some(fallback) = fallback {
            pre.append(&mut self.branch(fallback, &result, routes, span)?);
        }
        pre.push(labeled(end, span));
        self.scopes.pop();
        Ok(self.temp_field(&result))
    }

    /// Stores the values of an initializer that holds an await into the object in the field `object`, each by a
    /// statement of its own. `under` puts one member's initializer back below the value-type members that lead to it.
    fn initialize(
        &mut self,
        object: &Box<str>,
        initializer: &BoundInitializer,
        under: &dyn Fn(BoundInitializer) -> BoundInitializer,
        pre: &mut Vec<BoundStmt>,
        routes: &mut Vec<AwaitRoute>,
    ) -> Result<(), EmitError> {
        let span = Span::empty_at(0);
        let mut stores: Vec<BoundInitializer> = Vec::new();
        let count = match initializer {
            BoundInitializer::Object(members) => members.len(),
            BoundInitializer::Collection(elements) => elements.len(),
        };
        for index in 0..count {
            match initializer {
                BoundInitializer::Object(members) => {
                    let mut member = members[index].clone();
                    match &members[index].value {
                        BoundMemberInitializerValue::Expression(value) => {
                            let value = self.expression(value, pre, routes)?;
                            member.value = BoundMemberInitializerValue::Expression(value);
                            stores.push(BoundInitializer::Object(vec![member]));
                        }
                        BoundMemberInitializerValue::Nested(nested) => {
                            if let Some(read) = self.read_member(object, &member) {
                                let inner = self.fresh_temp(&read.ty);
                                pre.push(assign(self.temp_field(&inner), read, span));
                                self.initialize(&inner, nested, &|one| one, pre, routes)?;
                            } else {
                                let below = |one: BoundInitializer| {
                                    let mut member = member.clone();
                                    member.value = BoundMemberInitializerValue::Nested(one);
                                    under(BoundInitializer::Object(vec![member]))
                                };
                                self.initialize(object, nested, &below, pre, routes)?;
                            }
                        }
                    }
                }
                BoundInitializer::Collection(elements) => {
                    let mut element = elements[index].clone();
                    element.arguments = self.operands(&elements[index].arguments, false, pre, routes)?;
                    stores.push(BoundInitializer::Collection(vec![element]));
                }
            }
            for one in stores.drain(..) {
                pre.push(stmt(
                    BoundStmtKind::Expression(BoundExpr {
                        kind: BoundExprKind::Initialize {
                            target: Box::new(self.temp_field(object)),
                            initializer: under(one),
                        },
                        ty: TypeSymbol::Special(SpecialType::Void),
                    }),
                    span,
                ));
            }
        }
        Ok(())
    }

    /// A read of a member that a nested initializer stores into, when the member holds an object. `None` for a field of
    /// a value type, whose own storage the nested initializer writes.
    fn read_member(&self, object: &Box<str>, member: &BoundMemberInitializer) -> Option<BoundExpr> {
        let receiver = Box::new(self.temp_field(object));
        match &member.target {
            BoundInitializerTarget::Field(field) if !self.binder.is_value_type(&field.ty) => Some(BoundExpr {
                kind: BoundExprKind::FieldAccess {
                    receiver,
                    name: field.name.clone(),
                    field: Some(field.clone()),
                },
                ty: field.ty.clone(),
            }),
            BoundInitializerTarget::Property {
                setter_declaring_type,
                ty,
                instantiation,
            } => Some(BoundExpr {
                kind: BoundExprKind::PropertyAccess {
                    receiver,
                    declaring_type: setter_declaring_type.clone(),
                    setter_declaring_type: setter_declaring_type.clone(),
                    getter_instantiation: instantiation.clone(),
                    setter_instantiation: None,
                    name: member.name.clone(),
                },
                ty: ty.clone(),
            }),
            _ => None,
        }
    }

    /// Materializes `value` into a fresh hoisted temp, returning the field read. A literal is
    /// order-immune and passes through unspilled.
    fn spill(
        &mut self,
        value: BoundExpr,
        pre: &mut Vec<BoundStmt>,
        span: Span,
    ) -> Result<BoundExpr, EmitError> {
        if matches!(value.kind, BoundExprKind::Literal(_)) {
            return Ok(value);
        }
        let ty = value.ty.clone();
        if ty.is_void() || ty.is_error() {
            return Err(EmitError::Unsupported(
                "a valueless operand beside an await is not lowered yet",
            ));
        }
        if matches!(ty, TypeSymbol::ByRef(_)) || self.binder.type_is_by_ref_like(&ty) {
            return Err(EmitError::Unsupported(
                "a value of a ref struct type, such as a span, cannot be kept across an await",
            ));
        }
        let name = self.fresh_temp(&ty);
        let target = self.temp_field(&name);
        pre.push(assign(target, value, span));
        Ok(self.temp_field(&name))
    }

    /// The uniform await sequence, producing the GetResult VALUE into a fresh temp field whose
    /// read is returned.
    fn expand_await_value(
        &mut self,
        await_expr: &BoundExpr,
        pre: &mut Vec<BoundStmt>,
        routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        let result_ty = await_expr.ty.clone();
        let get_result_call = self.expand_await_core(await_expr, pre, routes)?;
        if result_ty.is_void() {
            return Err(EmitError::Unsupported(
                "a void await in value position survived binding",
            ));
        }
        let span = Span::empty_at(0);
        let name = self.fresh_temp(&result_ty);
        pre.push(assign(self.temp_field(&name), get_result_call, span));
        let clear = self.clear_awaiter_statement(routes);
        pre.push(clear);
        Ok(self.temp_field(&name))
    }

    /// A statement-position await: the resume path calls GetResult and discards its value.
    fn expand_await_statement(
        &mut self,
        await_expr: &BoundExpr,
        out: &mut Vec<BoundStmt>,
        routes: &mut Vec<AwaitRoute>,
        span: Span,
    ) -> Result<(), EmitError> {
        let get_result_call = self.expand_await_core(await_expr, out, routes)?;
        out.push(stmt(BoundStmtKind::Expression(get_result_call), span));
        let clear = self.clear_awaiter_statement(routes);
        out.push(clear);
        Ok(())
    }

    /// `this.<>u__k = default(TAwaiter);` for the site just expanded (the last route pushed).
    fn clear_awaiter_statement(&mut self, routes: &[AwaitRoute]) -> BoundStmt {
        let index = routes.last().map(|route| route.index).unwrap_or(0);
        let awaiter_ty = self.awaiters[index].clone();
        let span = Span::empty_at(0);
        assign(
            field_access(
                &self.machine,
                self.machine_this(),
                &awaiter_field_name(index),
                &awaiter_ty,
            ),
            BoundExpr {
                kind: BoundExprKind::DefaultValue(awaiter_ty.clone()),
                ty: awaiter_ty,
            },
            span,
        )
    }

    /// The shared suspend/resume sequence: everything up to and including the resume label and
    /// the state reset, returning the (not-yet-emitted) `GetResult()` call for the caller to
    /// place -- assigned to a temp in value position, discarded in statement position.
    fn expand_await_core(
        &mut self,
        await_expr: &BoundExpr,
        pre: &mut Vec<BoundStmt>,
        routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        let BoundExprKind::Await {
            operand,
            get_awaiter,
            is_completed,
            on_completed,
            get_result,
        } = &await_expr.kind
        else {
            return Err(EmitError::Unsupported("expand_await_core on a non-await"));
        };
        let span = Span::empty_at(0);
        let index = self.awaiters.len();
        let awaiter_ty = get_awaiter.return_type.clone();
        self.awaiters.push(awaiter_ty.clone());
        let machine = self.machine.clone();
        let machine_this = self.machine_this();
        let awaiter_field = || {
            field_access(
                &machine,
                machine_this.clone(),
                &awaiter_field_name(index),
                &awaiter_ty,
            )
        };

        let operand = self.expression(operand, pre, routes)?;
        pre.push(assign(
            awaiter_field(),
            call(operand, get_awaiter.clone(), Vec::new()),
            span,
        ));

        let is_completed_read = BoundExpr {
            kind: BoundExprKind::PropertyAccess {
                receiver: Box::new(awaiter_field()),
                declaring_type: is_completed.declaring_type.clone(),
                setter_declaring_type: is_completed.declaring_type.clone(),
                getter_instantiation: is_completed.declaring_instantiation.clone(),
                setter_instantiation: None,
                name: Box::from("IsCompleted"),
            },
            ty: TypeSymbol::Special(SpecialType::Boolean),
        };
        let action_field = || field_access(&self.machine, self.machine_this(), ACTION, &action_symbol());
        let ensure_action = stmt(
            BoundStmtKind::If {
                condition: BoundExpr {
                    kind: BoundExprKind::Binary {
                        operator: BinaryOperator::Equal,
                        left: Box::new(action_field()),
                        right: Box::new(BoundExpr {
                            kind: BoundExprKind::Literal(Literal::Null),
                            ty: TypeSymbol::Special(SpecialType::Null),
                        }),
                        checked: false,
                    },
                    ty: TypeSymbol::Special(SpecialType::Boolean),
                },
                then_branch: Box::new(assign(
                    action_field(),
                    BoundExpr {
                        kind: BoundExprKind::DelegateCreation {
                            delegate_type: action_symbol(),
                            target: instance_method(
                                &self.machine,
                                "MoveNext",
                                Vec::new(),
                                TypeSymbol::Special(SpecialType::Void),
                            ),
                            receiver: Some(Box::new(self.machine_this())),
                            virtual_slot: false,
                        },
                        ty: action_symbol(),
                    },
                    span,
                )),
                else_branch: None,
            },
            span,
        );
        // The standard evaluates `((a) as INotifyCompletion).OnCompleted(r)`, which registers a copy of a struct
        // awaiter, and `(a).GetResult()` on the awaiter itself (ECMA-334 5th ed 12.8.8.4, Run-time evaluation of await
        // expressions). The resumed run clears the awaiter's field while `OnCompleted` may still be running.
        let copy = self.awaiter_local(&awaiter_ty);
        let register = stmt(
            BoundStmtKind::Expression(call(
                copy.clone(),
                on_completed.clone(),
                vec![field_access(&self.machine, self.machine_this(), ACTION, &action_symbol())],
            )),
            span,
        );
        let (ensure_action, register) = self.registration(on_completed, &copy, index, ensure_action, register)?;
        pre.push(stmt(
            BoundStmtKind::If {
                condition: BoundExpr {
                    kind: BoundExprKind::Unary {
                        operator: UnaryOperator::Not,
                        operand: Box::new(is_completed_read),
                        checked: false,
                    },
                    ty: TypeSymbol::Special(SpecialType::Boolean),
                },
                then_branch: Box::new(stmt(
                    BoundStmtKind::Block(vec![
                        assign(self.state_field(), int_expr(index as i64), span),
                        ensure_action,
                        assign(copy, awaiter_field(), span),
                        register,
                        // The method is suspended only when its registration has returned: an exception from
                        // `OnCompleted` leaves through the method's own handlers.
                        assign(state_local(), int_expr(index as i64), span),
                        stmt(BoundStmtKind::Return(None), span),
                    ]),
                    span,
                )),
                else_branch: None,
            },
            span,
        ));

        pre.push(stmt(
            BoundStmtKind::Labeled {
                label: BoundLabel::generated(&*resume_label(index)),
                body: Box::new(stmt(BoundStmtKind::Empty, span)),
            },
            span,
        ));
        pre.push(self.set_running(span));
        routes.push(AwaitRoute {
            index,
            target: resume_label(index),
        });

        Ok(call(awaiter_field(), get_result.clone(), Vec::new()))
    }

    /// Rewrites an expression without an await: each variable is read from its field, and `this` and `base` from the
    /// field that holds the method's object.
    fn map_variables(&self, expr: &BoundExpr) -> BoundExpr {
        self.map_unless(expr, &BTreeSet::new())
    }

    /// [`Rewriter::map_variables`], leaving alone the variables in `slots`, which a switch expression's arm declares
    /// and which live in IL slots because the whole switch expression runs without an await.
    fn map_unless(&self, expr: &BoundExpr, slots: &BTreeSet<Box<str>>) -> BoundExpr {
        map_expr(expr, &mut |node| match &node.kind {
            BoundExprKind::Local(name) if !slots.contains(name) => {
                Some(self.temp_field(self.field_of(name)?))
            }
            BoundExprKind::This if !self.is_static => Some(self.enclosing_instance()),
            BoundExprKind::Base if !self.is_static => Some(BoundExpr {
                kind: BoundExprKind::BaseOf(Box::new(self.enclosing_instance())),
                ty: node.ty.clone(),
            }),
            BoundExprKind::TypeTest {
                operation,
                operand,
                target,
                declares: Some(name),
            } if !slots.contains(name) => {
                let operand = self.map_unless(operand, slots);
                Some(self.type_test(*operation, operand, target, Some(name), &node.ty))
            }
            BoundExprKind::SwitchExpression {
                governing,
                subject,
                arms,
                fallback,
            } => {
                let arms = arms
                    .iter()
                    .map(|arm| {
                        let mut slots = slots.clone();
                        for part in arm.test.iter().chain(&arm.guard).chain(core::iter::once(&arm.value)) {
                            expression_variables(part, &mut |name, ty, is_out| {
                                let hoisted = self.field_of(name).and_then(|field| self.hoisted.get(field));
                                if !is_out || hoisted != Some(ty) {
                                    slots.insert(name.clone());
                                }
                            });
                        }
                        BoundSwitchArm {
                            test: arm.test.as_ref().map(|test| self.map_unless(test, &slots)),
                            guard: arm.guard.as_ref().map(|guard| self.map_unless(guard, &slots)),
                            value: self.map_unless(&arm.value, &slots),
                        }
                    })
                    .collect();
                Some(BoundExpr {
                    kind: BoundExprKind::SwitchExpression {
                        governing: Box::new(self.map_unless(governing, slots)),
                        subject: subject.clone(),
                        arms,
                        fallback: fallback.as_ref().map(|fallback| Box::new(self.map_unless(fallback, slots))),
                    },
                    ty: node.ty.clone(),
                })
            }
            _ => None,
        })
    }

    /// Test the rewritten operand and copy the slot to the state machine
    /// field on a match.
    fn type_test(
        &self,
        operation: TypeTestOperation,
        operand: BoundExpr,
        target: &TypeSymbol,
        declares: Option<&Box<str>>,
        ty: &TypeSymbol,
    ) -> BoundExpr {
        let field = declares.and_then(|name| self.field_of(name));
        let slot: Option<Box<str>> = match field {
            Some(field) => Some(format!("<>p__{field}").into()),
            None => declares.cloned(),
        };
        let test = BoundExpr {
            kind: BoundExprKind::TypeTest {
                operation,
                operand: Box::new(operand),
                target: target.clone(),
                declares: slot.clone(),
            },
            ty: ty.clone(),
        };
        let (Some(field), Some(slot)) = (field, slot) else {
            return test;
        };
        let store = BoundExpr {
            kind: BoundExprKind::Assignment {
                operator: AssignmentOperator::Assign,
                target: Box::new(self.temp_field(field)),
                value: Box::new(BoundExpr {
                    kind: BoundExprKind::Local(slot),
                    ty: target.clone(),
                }),
                checked: false,
            },
            ty: target.clone(),
        };
        crate::lambdalower::store_pattern_on_match(test, store)
    }
}

/// `value == null`
fn is_null(value: BoundExpr) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Binary {
            operator: BinaryOperator::Equal,
            left: Box::new(value),
            right: Box::new(BoundExpr {
                kind: BoundExprKind::Literal(Literal::Null),
                ty: TypeSymbol::Special(SpecialType::Null),
            }),
            checked: false,
        },
        ty: TypeSymbol::Special(SpecialType::Boolean),
    }
}

/// A sequence's `value` with each of its temporaries replaced by the expression in `temps` that keeps it. A nested
/// sequence's operands may name them too; its value names its own.
fn with_temps(value: &BoundExpr, temps: &[BoundExprKind]) -> BoundExpr {
    map_expr(value, &mut |node| {
        // The variable behind an address that was kept is that variable itself.
        if let BoundExprKind::Dereference { operand } = &node.kind
            && let BoundExprKind::Temp(index) = operand.kind
            && let Some(BoundExprKind::Ref { operand: place, .. }) = temps.get(index as usize)
        {
            return Some((**place).clone());
        }
        match &node.kind {
            BoundExprKind::Temp(index) => temps.get(*index as usize).map(|kept| BoundExpr {
                kind: kept.clone(),
                ty: node.ty.clone(),
            }),
            BoundExprKind::Sequence { spilled, value } => Some(BoundExpr {
                kind: BoundExprKind::Sequence {
                    spilled: spilled.iter().map(|operand| with_temps(operand, temps)).collect(),
                    value: value.clone(),
                },
                ty: node.ty.clone(),
            }),
            _ => None,
        }
    })
}

/// [`map_expr`] over the values of an object or collection initializer.
fn map_initializer(
    initializer: &BoundInitializer,
    replace: &mut dyn FnMut(&BoundExpr) -> Option<BoundExpr>,
) -> BoundInitializer {
    let mut mapped = initializer.clone();
    for_each_value(&mut mapped, &mut |value| *value = map_expr(value, replace));
    mapped
}

/// Calls `f` on each value an initializer stores, in order.
fn for_each_value(initializer: &mut BoundInitializer, f: &mut dyn FnMut(&mut BoundExpr)) {
    match initializer {
        BoundInitializer::Object(members) => {
            for member in members {
                match &mut member.value {
                    BoundMemberInitializerValue::Expression(value) => f(value),
                    BoundMemberInitializerValue::Nested(nested) => for_each_value(nested, f),
                }
            }
        }
        BoundInitializer::Collection(elements) => {
            for argument in elements.iter_mut().flat_map(|element| &mut element.arguments) {
                f(argument);
            }
        }
    }
}

/// Structural map over an expression: `replace` answers `Some` at a leaf it substitutes, `None`
/// to keep walking. Children rebuild around the substitutions.
pub(crate) fn map_expr(expr: &BoundExpr, replace: &mut dyn FnMut(&BoundExpr) -> Option<BoundExpr>) -> BoundExpr {
    if let Some(replacement) = replace(expr) {
        return replacement;
    }
    let ty = expr.ty.clone();
    let kind = match &expr.kind {
        BoundExprKind::PatternTest(test) => BoundExprKind::PatternTest(Box::new(
            test.map_children(|part| map_expr(part, replace)),
        )),
        BoundExprKind::Ref { out, operand } => BoundExprKind::Ref {
            out: *out,
            operand: Box::new(map_expr(operand, replace)),
        },
        BoundExprKind::Unary {
            operator,
            operand,
            checked,
        } => BoundExprKind::Unary {
            operator: *operator,
            operand: Box::new(map_expr(operand, replace)),
            checked: *checked,
        },
        BoundExprKind::Postfix {
            operator,
            operand,
            step,
            checked,
        } => BoundExprKind::Postfix {
            operator: *operator,
            operand: Box::new(map_expr(operand, replace)),
            step: step.clone(),
            checked: *checked,
        },
        BoundExprKind::Cast { operand, checked } => BoundExprKind::Cast {
            operand: Box::new(map_expr(operand, replace)),
            checked: *checked,
        },
        BoundExprKind::Conversion {
            operand,
            conversion,
        } => BoundExprKind::Conversion {
            operand: Box::new(map_expr(operand, replace)),
            conversion: conversion.clone(),
        },
        BoundExprKind::TypeTest {
            operation,
            operand,
            target,
            declares,
        } => BoundExprKind::TypeTest {
            operation: *operation,
            operand: Box::new(map_expr(operand, replace)),
            target: target.clone(),
            declares: declares.clone(),
        },
        BoundExprKind::FieldAccess {
            receiver,
            name,
            field,
        } => BoundExprKind::FieldAccess {
            receiver: Box::new(map_expr(receiver, replace)),
            name: name.clone(),
            field: field.clone(),
        },
        BoundExprKind::PropertyAccess {
            receiver,
            declaring_type,
            setter_declaring_type,
            getter_instantiation,
            setter_instantiation,
            name,
        } => BoundExprKind::PropertyAccess {
            receiver: Box::new(map_expr(receiver, replace)),
            declaring_type: declaring_type.clone(),
            setter_declaring_type: setter_declaring_type.clone(),
            getter_instantiation: getter_instantiation.clone(),
            setter_instantiation: setter_instantiation.clone(),
            name: name.clone(),
        },
        BoundExprKind::MethodGroup { receiver, name, receiver_is_explicit } => {
            BoundExprKind::MethodGroup {
                receiver_is_explicit: *receiver_is_explicit,
                receiver: Box::new(map_expr(receiver, replace)),
                name: name.clone(),
            }
        }
        BoundExprKind::Call {
            callee,
            arguments,
            method,
        } => BoundExprKind::Call {
            callee: Box::new(map_expr(callee, replace)),
            arguments: arguments
                .iter()
                .map(|argument| map_expr(argument, replace))
                .collect(),
            method: method.clone(),
        },
        BoundExprKind::ElementAccess { receiver, indices } => BoundExprKind::ElementAccess {
            receiver: Box::new(map_expr(receiver, replace)),
            indices: indices.iter().map(|index| map_expr(index, replace)).collect(),
        },
        BoundExprKind::IndexerAccess {
            receiver,
            indices,
            setter,
        } => BoundExprKind::IndexerAccess {
            receiver: Box::new(map_expr(receiver, replace)),
            indices: indices.iter().map(|index| map_expr(index, replace)).collect(),
            setter: setter.clone(),
        },
        BoundExprKind::ArrayCreation { lengths, elements } => BoundExprKind::ArrayCreation {
            lengths: lengths.iter().map(|length| map_expr(length, replace)).collect(),
            elements: elements
                .iter()
                .map(|element| map_expr(element, replace))
                .collect(),
        },
        BoundExprKind::StackAlloc {
            element,
            count,
            span_constructor,
            initializer,
        } => BoundExprKind::StackAlloc {
            element: element.clone(),
            count: Box::new(map_expr(count, replace)),
            span_constructor: span_constructor.clone(),
            initializer: initializer.iter().map(|value| map_expr(value, replace)).collect(),
        },
        BoundExprKind::ObjectCreation {
            arguments,
            constructor,
            initializer,
        } => BoundExprKind::ObjectCreation {
            arguments: arguments
                .iter()
                .map(|argument| map_expr(argument, replace))
                .collect(),
            constructor: constructor.clone(),
            initializer: initializer
                .as_ref()
                .map(|initializer| map_initializer(initializer, replace)),
        },
        BoundExprKind::Initialize {
            target,
            initializer,
        } => BoundExprKind::Initialize {
            target: Box::new(map_expr(target, replace)),
            initializer: map_initializer(initializer, replace),
        },
        BoundExprKind::BaseOf(instance) => BoundExprKind::BaseOf(Box::new(map_expr(instance, replace))),
        BoundExprKind::DelegateCreation {
            delegate_type,
            target,
            receiver,
            virtual_slot,
        } => BoundExprKind::DelegateCreation {
            delegate_type: delegate_type.clone(),
            target: target.clone(),
            receiver: receiver
                .as_ref()
                .map(|receiver| Box::new(map_expr(receiver, replace))),
            virtual_slot: *virtual_slot,
        },
        BoundExprKind::Binary {
            operator,
            left,
            right,
            checked,
        } => BoundExprKind::Binary {
            operator: *operator,
            left: Box::new(map_expr(left, replace)),
            right: Box::new(map_expr(right, replace)),
            checked: *checked,
        },
        BoundExprKind::Assignment {
            operator,
            target,
            value,
            checked,
        } => BoundExprKind::Assignment {
            operator: *operator,
            target: Box::new(map_expr(target, replace)),
            value: Box::new(map_expr(value, replace)),
            checked: *checked,
        },
        BoundExprKind::Conditional {
            condition,
            when_true,
            when_false,
        } => BoundExprKind::Conditional {
            condition: Box::new(map_expr(condition, replace)),
            when_true: Box::new(map_expr(when_true, replace)),
            when_false: Box::new(map_expr(when_false, replace)),
        },
        BoundExprKind::NullCoalescing { left, right } => BoundExprKind::NullCoalescing {
            left: Box::new(map_expr(left, replace)),
            right: Box::new(map_expr(right, replace)),
        },
        BoundExprKind::Sequence { spilled, value } => BoundExprKind::Sequence {
            spilled: spilled.iter().map(|o| map_expr(o, replace)).collect(),
            value: Box::new(map_expr(value, replace)),
        },
        BoundExprKind::SwitchExpression {
            governing,
            subject,
            arms,
            fallback,
        } => BoundExprKind::SwitchExpression {
            governing: Box::new(map_expr(governing, replace)),
            subject: subject.clone(),
            arms: arms
                .iter()
                .map(|arm| BoundSwitchArm {
                    test: arm.test.as_ref().map(|test| map_expr(test, replace)),
                    guard: arm.guard.as_ref().map(|guard| map_expr(guard, replace)),
                    value: map_expr(&arm.value, replace),
                })
                .collect(),
            fallback: fallback
                .as_ref()
                .map(|fallback| Box::new(map_expr(fallback, replace))),
        },
        BoundExprKind::Checked(operand) => {
            BoundExprKind::Checked(Box::new(map_expr(operand, replace)))
        }
        BoundExprKind::Unchecked(operand) => {
            BoundExprKind::Unchecked(Box::new(map_expr(operand, replace)))
        }
        BoundExprKind::Await {
            operand,
            get_awaiter,
            is_completed,
            on_completed,
            get_result,
        } => BoundExprKind::Await {
            operand: Box::new(map_expr(operand, replace)),
            get_awaiter: get_awaiter.clone(),
            is_completed: is_completed.clone(),
            on_completed: on_completed.clone(),
            get_result: get_result.clone(),
        },
        BoundExprKind::Throw(operand) => BoundExprKind::Throw(Box::new(map_expr(operand, replace))),
        BoundExprKind::MakeRef(operand) => {
            BoundExprKind::MakeRef(Box::new(map_expr(operand, replace)))
        }
        BoundExprKind::RefType(operand) => {
            BoundExprKind::RefType(Box::new(map_expr(operand, replace)))
        }
        BoundExprKind::RefValue { reference, target } => BoundExprKind::RefValue {
            reference: Box::new(map_expr(reference, replace)),
            target: target.clone(),
        },
        BoundExprKind::ArgListLiteral(elements) => BoundExprKind::ArgListLiteral(
            elements.iter().map(|element| map_expr(element, replace)).collect(),
        ),
        BoundExprKind::Dereference { operand } => BoundExprKind::Dereference {
            operand: Box::new(map_expr(operand, replace)),
        },
        BoundExprKind::AddressOf { operand } => BoundExprKind::AddressOf {
            operand: Box::new(map_expr(operand, replace)),
        },
        BoundExprKind::Literal(_)
        | BoundExprKind::Temp(_)
        | BoundExprKind::Lambda { .. }
        | BoundExprKind::CachedDelegate { .. }
        | BoundExprKind::Local(_)
        | BoundExprKind::This
        | BoundExprKind::Base
        | BoundExprKind::TypeReference(_)
        | BoundExprKind::NamespaceReference(_)
        | BoundExprKind::TypeOf(_)
        | BoundExprKind::SizeOf(_)
        | BoundExprKind::DefaultValue(_)
        | BoundExprKind::ArgListValue
        | BoundExprKind::OmittedCall(_)
        | BoundExprKind::Error => expr.kind.clone(),
    };
    BoundExpr { kind, ty }
}
