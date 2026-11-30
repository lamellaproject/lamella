//! Statement binding (ECMA-334 1st ed, clause 15).

use crate::bind::bind_type;
use crate::bound::{Binder, BoundExpr, BoundExprKind, MethodReference};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use lamella_syntax::version::{Feature, LanguageVersion};
use crate::special::SpecialType;
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use lamella_syntax::ast::{
    AssignmentOperator, CatchClause, Expr, ExprKind, ForInitializer, Literal, Pattern, Stmt,
    StmtKind, SwitchLabel, SwitchSection, TypeRef, TypeRefKind, TypeTestOperation, UnaryOperator,
    UsingResource, VariableDeclarator,
};
use lamella_syntax::span::Span;

/// A bound statement (15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundStmt {
    /// What the statement is, after binding.
    pub kind: BoundStmtKind,
    /// The source range the statement came from, retained so code emission can
    /// attach sequence points (CIL offset to source line) for the debugger.
    pub span: Span,
}

impl BoundStmt {
    /// The statements this one holds directly, in source order: a block's statements, both
    /// branches of an `if`, the body of a loop, of a `lock`, `using` or `fixed`, of a label and of
    /// a `checked` or `unchecked` block, a `for`'s initializers and a `using`'s resources, every
    /// switch section's statements, and a `try`'s body, catch bodies and `finally`.
    ///
    /// The one list of which statements hold statements, so a walker over a bound body states only
    /// its own question of each node. The match names every kind, so a new kind that holds a body
    /// cannot compile until it is listed here.
    #[must_use]
    pub fn children(&self) -> Vec<&BoundStmt> {
        use BoundStmtKind as Kind;
        match &self.kind {
            Kind::Block(statements) => statements.iter().collect(),
            Kind::If {
                then_branch,
                else_branch,
                ..
            } => core::iter::once(&**then_branch).chain(else_branch.as_deref()).collect(),
            Kind::While { body, .. }
            | Kind::DoWhile { body, .. }
            | Kind::ForEach { body, .. }
            | Kind::Lock { body, .. }
            | Kind::Fixed { body, .. }
            | Kind::Labeled { body, .. } => core::iter::once(&**body).collect(),
            Kind::For {
                initializer, body, ..
            } => initializer.iter().chain(core::iter::once(&**body)).collect(),
            Kind::Using { resource, body } => {
                resource.iter().chain(core::iter::once(&**body)).collect()
            }
            Kind::Checked(inner) | Kind::Unchecked(inner) => core::iter::once(&**inner).collect(),
            Kind::Switch { sections, .. } => sections
                .iter()
                .flat_map(|section| section.statements.iter())
                .collect(),
            Kind::Try {
                body,
                catches,
                finally,
            } => core::iter::once(&**body)
                .chain(catches.iter().map(|catch| &*catch.body))
                .chain(finally.as_deref())
                .collect(),
            Kind::LocalFunction(_)
            | Kind::Empty
            | Kind::Local { .. }
            | Kind::Expression(_)
            | Kind::Return(_)
            | Kind::Break
            | Kind::Continue
            | Kind::Throw(_)
            | Kind::Goto(_)
            | Kind::GotoCase(_)
            | Kind::GotoCaseString(_)
            | Kind::GotoDefault
            | Kind::Error => Vec::new(),
        }
    }
}

/// A branch target's identity, retaining its spelling for diagnostics. Source labels with the
/// same name in disjoint blocks have different identities (ECMA-334 15.4).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct BoundLabel {
    name: Box<str>,
    scope: Option<usize>,
}

impl BoundLabel {
    /// Creates a compiler-generated target. Its name must be unique within the generated method.
    #[must_use]
    pub fn generated(name: impl Into<Box<str>>) -> Self {
        Self { name: name.into(), scope: None }
    }

    /// The source spelling, or the generated name, without its scope identity.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Label spaces follow source blocks and switch blocks, independently of local-variable scopes
/// and blocks introduced by lowering. A nested function cannot see the spaces below its floor.
#[derive(Debug, Default)]
pub(crate) struct LabelScopes {
    scopes: Vec<BTreeMap<Box<str>, BoundLabel>>,
    next_scope: usize,
    floor: usize,
}

impl LabelScopes {
    pub(crate) fn enter<'a>(&mut self, statements: impl Iterator<Item = &'a Stmt>) {
        let scope = self.next_scope;
        self.next_scope += 1;
        let mut declared = BTreeMap::new();
        for statement in statements {
            let mut current = statement;
            while let StmtKind::Labeled { label, statement } = &current.kind {
                // Overlapping declarations share an identity so the duplicate-label check
                // reports them even when the enclosing declaration follows the nested block.
                let target = self.find(label).cloned().unwrap_or_else(|| BoundLabel {
                    name: label.clone(),
                    scope: Some(scope),
                });
                declared.insert(label.clone(), target);
                current = statement;
            }
        }
        self.scopes.push(declared);
    }

    pub(crate) fn exit(&mut self) {
        self.scopes.pop();
    }

    fn find(&self, name: &str) -> Option<&BoundLabel> {
        self.scopes[self.floor..].iter().rev().find_map(|scope| scope.get(name))
    }

    fn resolve(&self, name: &str) -> BoundLabel {
        self.find(name).cloned().unwrap_or_else(|| BoundLabel { name: name.into(), scope: None })
    }

    pub(crate) fn enter_function(&mut self) -> usize {
        core::mem::replace(&mut self.floor, self.scopes.len())
    }

    pub(crate) fn exit_function(&mut self, outer_floor: usize) {
        debug_assert_eq!(self.scopes.len(), self.floor);
        self.floor = outer_floor;
    }
}

/// The kind of a [`BoundStmt`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundStmtKind {
    /// A local function's declaration (C# 7.0, 13.6.4): it runs nothing where it stands, and the
    /// lowering moves its body to the method it becomes, replacing this statement with nothing.
    LocalFunction(Box<crate::local_function::BoundLocalFunction>),
    /// A block; its own scope has already been applied (15.2).
    Block(Vec<BoundStmt>),
    /// The empty statement (15.3).
    Empty,
    /// A local-variable declaration (15.5.1).
    Local {
        /// The declared type, shared by every declarator.
        ty: TypeSymbol,
        /// The declared variables, with bound initializers.
        declarators: Vec<BoundDeclarator>,
    },
    /// An expression statement (15.6).
    Expression(BoundExpr),
    /// An `if` statement (15.7.1).
    If {
        /// The (boolean) condition.
        condition: BoundExpr,
        /// The then branch.
        then_branch: Box<BoundStmt>,
        /// The else branch, if any.
        else_branch: Option<Box<BoundStmt>>,
    },
    /// A `while` statement (15.8.1).
    While {
        /// The (boolean) condition.
        condition: BoundExpr,
        /// The loop body.
        body: Box<BoundStmt>,
    },
    /// A `return` statement (15.9.4).
    Return(Option<BoundExpr>),
    /// A `do ... while` statement (15.8.2).
    DoWhile {
        /// The loop body.
        body: Box<BoundStmt>,
        /// The (boolean) condition tested after each iteration.
        condition: BoundExpr,
    },
    /// A `for` statement (15.8.3). The initializer is a local declaration or a
    /// list of expression statements, already in the loop's scope.
    For {
        /// The initializer statements.
        initializer: Vec<BoundStmt>,
        /// The (boolean) loop condition, if any.
        condition: Option<BoundExpr>,
        /// The iterator expressions.
        iterators: Vec<BoundExpr>,
        /// The loop body.
        body: Box<BoundStmt>,
    },
    /// A `foreach` statement over a single-dimension array (15.8.4); the iteration variable is in
    /// the body's scope. Every other collection binds as the enumerator pattern instead.
    ForEach {
        /// The iteration variable's name.
        name: Box<str>,
        /// The iteration variable's declared type.
        element_type: TypeSymbol,
        /// The collection iterated over.
        collection: BoundExpr,
        /// The conversion from the array's element type to the iteration variable's type, written
        /// over [`BoundExprKind::Temp`]`(0)` as the element just read; `None` when the two types are
        /// the same. It is the explicit conversion 15.8.4 applies: a cast that can throw
        /// `InvalidCastException`, a numeric conversion, or a user-defined operator.
        element_conversion: Option<Box<BoundExpr>>,
        /// The loop body.
        body: Box<BoundStmt>,
    },
    /// A `break` statement (15.9.1).
    Break,
    /// A `continue` statement (15.9.2).
    Continue,
    /// A `throw` statement (15.9.5), with the thrown expression if any.
    Throw(Option<BoundExpr>),
    /// A `switch` statement (15.7.2): the governing expression and the sections,
    /// each carrying its bound `case`/`default` labels and statements.
    Switch {
        /// The governing expression.
        expression: BoundExpr,
        /// The sections, in order.
        sections: Vec<BoundSwitchSection>,
        /// For a switch holding a PATTERN label (C# 7.0), the unspeakable local the governing
        /// value is spilled into, which every label's test reads by this name; `None` for a switch
        /// of constants, whose labels compare against a temporary the emitter reserves.
        subject: Option<Box<str>>,
    },
    /// A `try` statement (15.10).
    Try {
        /// The protected block.
        body: Box<BoundStmt>,
        /// The catch clauses.
        catches: Vec<BoundCatch>,
        /// The finally block, if any.
        finally: Option<Box<BoundStmt>>,
    },
    /// A `lock` statement (15.12).
    Lock {
        /// The object locked on.
        expression: BoundExpr,
        /// The guarded statement.
        body: Box<BoundStmt>,
    },
    /// A `using` statement (15.13); the resource declaration/expression is bound
    /// in the body's scope.
    Using {
        /// The resource acquisition, as bound statements.
        resource: Vec<BoundStmt>,
        /// The guarded statement.
        body: Box<BoundStmt>,
    },
    /// A `fixed` statement (unsafe, 15.7): `name` is bound to a pointer to the first
    /// element of the pinned `init` (an array/string of `element` type) for the body.
    Fixed {
        /// The pointer variable bound for the body.
        name: Box<str>,
        /// The pointed-to (and array element) type, for `ldelema` and the pointer width.
        element: TypeSymbol,
        /// The pinned source array/string.
        init: BoundExpr,
        /// The guarded statement.
        body: Box<BoundStmt>,
    },
    /// A `checked` block (15.11).
    Checked(Box<BoundStmt>),
    /// An `unchecked` block (15.11).
    Unchecked(Box<BoundStmt>),
    /// A labeled statement (15.4).
    Labeled {
        /// The label's identity within its declaration space.
        label: BoundLabel,
        /// The labeled statement.
        body: Box<BoundStmt>,
    },
    /// A `goto` statement (15.9.3), naming the label to branch to.
    Goto(BoundLabel),
    /// `goto case constant;` -- a jump to a case of the enclosing switch (15.9.3).
    GotoCase(i64),
    /// `goto case "string";` -- a jump to a string case of the enclosing switch.
    GotoCaseString(Box<[u16]>),
    /// `goto default;` -- a jump to the default section of the enclosing switch.
    GotoDefault,
    /// A statement form not yet bound, for recovery.
    Error,
}

/// A bound `switch` section (15.7.2): its labels and statements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundSwitchSection {
    /// The `case`/`default` labels introducing the section.
    pub labels: Vec<BoundSwitchLabel>,
    /// The statements run when a label matches.
    pub statements: Vec<BoundStmt>,
}

/// A bound `switch` label (15.7.2): a case constant (an integral/char value as
/// `i64`) or the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundSwitchLabel {
    /// `case constant:` -- an integral/char/enum constant's value.
    Case(i64),
    /// `case "string":` -- a string constant (UTF-16), matched by value.
    CaseString(Box<[u16]>),
    /// `case null:` -- the null reference, matched against a `string` governing value.
    CaseNull,
    /// A label of a PATTERN switch (C# 7.0): the governing value's `test` -- `None` for a pattern
    /// that matches everything -- and the `when` guard, each a `bool`, run in that order. A
    /// constant label in such a switch is one of these too, a constant pattern.
    Pattern {
        /// The pattern's test of the switch's subject.
        test: Option<BoundExpr>,
        /// The `when` guard.
        guard: Option<BoundExpr>,
        /// The label as a fall-through diagnostic quotes it.
        text: Box<str>,
        /// Whether the label matches EVERY value the switch can have -- unguarded `var x`, `var _`,
        /// or a type pattern a value-type governing value always passes -- so that, like
        /// `default`, it leaves no way past the switch.
        catch_all: bool,
    },
    /// `default:`.
    Default,
}

/// Render a section label as the fall-through diagnostics quote it: `case 5:`,
/// `case "hi":`, `case null:` or `default:`.
///
/// A label written as anything but a decimal literal -- `case K:`, `case 0x10:`,
/// `case E.B:` -- renders as its FOLDED VALUE, because the binder holds bound labels
/// and not source text. The reported code is unaffected; only the quoted text differs
/// from the oracle's, and closing that needs source access threaded to the binder.
fn switch_label_text(label: &BoundSwitchLabel) -> Box<str> {
    match label {
        BoundSwitchLabel::Case(value) => format!("case {value}:").into(),
        BoundSwitchLabel::CaseString(text) => {
            format!("case \"{}\":", String::from_utf16_lossy(text)).into()
        }
        BoundSwitchLabel::CaseNull => Box::from("case null:"),
        BoundSwitchLabel::Pattern { text, .. } => text.clone(),
        BoundSwitchLabel::Default => Box::from("default:"),
    }
}

/// A bound lambda's body (14.5.11).
///
/// **THE TWO ARMS ARE NOT INTERCHANGEABLE AT THE EMITTER EITHER.** An expression body's value IS
/// the return, so the synthesized method is `<expr>; ret`; a block body already contains its
/// `return` statements and is emitted as a body. Folding them into one would mean synthesizing a
/// `return` around an expression that may be `void` -- `() => Console.WriteLine(1)` converted to
/// `Action` has a body whose expression has no value to return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundLambdaBody {
    /// `x => expr`.
    Expression(BoundExpr),
    /// `x => { statements }`.
    Block(BoundStmt),
}

/// A bound `catch` clause (15.10): the caught type, the bound exception variable
/// (in the handler's scope), and the handler body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundCatch {
    /// The caught exception type, or `None` for a general `catch`.
    pub exception_type: Option<TypeSymbol>,
    /// The exception variable's name, if any.
    pub name: Option<Box<str>>,
    /// The exception filter's bound condition -- `catch (E e) when (cond)` -- else `None`. Bound in
    /// the SAME scope as the handler, so the exception variable is visible to it.
    pub filter: Option<BoundExpr>,
    /// The handler body.
    pub body: Box<BoundStmt>,
    /// The `catch (...)` clause header's span, for a debug build's sequence point on it
    /// (a breakpoint on the catch clause).
    pub span: Span,
}

/// One bound variable declarator (15.5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundDeclarator {
    /// The variable's name.
    pub name: Box<str>,
    /// The bound initializer, if present.
    pub initializer: Option<BoundExpr>,
}

/// The element names a TUPLE LITERAL was written with, or EMPTY when the expression is not one.
///
/// The counterpart of [`crate::bind::tuple_element_names`] for the other place a name can be
/// written: `var t = (a: 1, b: 2)` says `var`, so the literal is all there is to read.
///
/// A PARENTHESIZED literal is looked through -- `var t = ((a: 1, b: 2))` names the same two -- and
/// nothing else is, because no other expression carries element names of its own.
fn tuple_literal_names(expr: &Expr) -> Vec<Option<Box<str>>> {
    match &expr.kind {
        ExprKind::Parenthesized(inner) => tuple_literal_names(inner),
        ExprKind::Tuple { elements } => {
            if elements.iter().all(|element| element.name.is_none()) {
                return Vec::new();
            }
            elements
                .iter()
                .map(|element| element.name.as_ref().map(|name| name.text.clone()))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Lowers a monitor on a reference to a single evaluation, Enter, and try/finally Exit.
/// The caller checks that `held` is a reference and gives nested guards distinct spans.
/// Enter precedes the try so a failed acquisition never executes Exit (ECMA-334 15.12).
pub fn lower_monitor(held: BoundExpr, bound_body: BoundStmt, span: Span) -> BoundStmtKind {
    let object_ty = TypeSymbol::Special(SpecialType::Object);
    let void_ty = TypeSymbol::Special(SpecialType::Void);
    let monitor: TypeSymbol = {
        let parts: alloc::vec::Vec<Box<str>> =
            alloc::vec!["System".into(), "Threading".into(), "Monitor".into()];
        TypeSymbol::Named(parts.into_boxed_slice())
    };
    let lock_obj: Box<str> = format!("<lock>{}", span.start).into();
    let monitor_call = |name: &str| BoundStmt {
        kind: BoundStmtKind::Expression(BoundExpr {
            kind: BoundExprKind::Call {
                callee: Box::new(BoundExpr {
                    kind: BoundExprKind::MethodGroup {
                        receiver_is_explicit: false,
                        receiver: Box::new(BoundExpr {
                            kind: BoundExprKind::TypeReference(monitor.clone()),
                            ty: monitor.clone(),
                        }),
                        name: name.into(),
                    },
                    ty: TypeSymbol::Error,
                }),
                arguments: alloc::vec![BoundExpr {
                    kind: BoundExprKind::Local(lock_obj.clone()),
                    ty: object_ty.clone(),
                }],
                method: Some(MethodReference {
                    declaring_type: monitor.clone(),
                    name: name.into(),
                    parameters: alloc::vec![object_ty.clone()],
                    return_type: void_ty.clone(),
                    is_static: true,
                    is_vararg: false,
                    instantiation: None,
                    declaring_instantiation: None,
                }),
            },
            ty: void_ty.clone(),
        }),
        span,
    };
    let lock_decl = BoundStmt {
        kind: BoundStmtKind::Local {
            ty: object_ty.clone(),
            declarators: alloc::vec![BoundDeclarator {
                name: lock_obj.clone(),
                initializer: Some(held),
            }],
        },
        span,
    };
    let guarded = BoundStmt {
        kind: BoundStmtKind::Try {
            body: Box::new(bound_body),
            catches: Vec::new(),
            finally: Some(Box::new(BoundStmt {
                kind: BoundStmtKind::Block(alloc::vec![monitor_call("Exit")]),
                span: Span::HIDDEN,
            })),
        },
        span,
    };
    BoundStmtKind::Block(alloc::vec![lock_decl, monitor_call("Enter"), guarded])
}

impl Binder {
    /// Binds a statement (15).
    pub fn bind_statement(&mut self, stmt: &Stmt) -> BoundStmt {
        let kind = match &stmt.kind {
            StmtKind::Block(statements) => {
                self.label_scopes.enter(statements.iter());
                self.enter_scope_at(stmt.span);
                self.declare_local_functions(statements);
                let contexts = self.take_body_statement_contexts();
                let initializers = self.take_body_initializer_statements();
                let bound = statements
                    .iter()
                    .enumerate()
                    .map(|(index, s)| {
                        let context =
                            contexts.iter().find(|context| context.statements.contains(&index));
                        let bind = |binder: &mut Binder| match context {
                            Some(context) => binder.bind_statement_in_file_context(context, s),
                            None => binder.bind_statement(s),
                        };
                        if index < initializers {
                            self.with_method_locals_hidden(bind)
                        } else {
                            bind(self)
                        }
                    })
                    .collect();
                self.exit_scope();
                self.label_scopes.exit();
                BoundStmtKind::Block(bound)
            }
            StmtKind::Empty => BoundStmtKind::Empty,
            StmtKind::Expression(expr) => {
                if let Some(kind) = self.bind_deconstruction_statement(expr) {
                    return BoundStmt { kind, span: stmt.span };
                }
                if let Some(kind) = self.bind_conditional_access_statement(expr) {
                    return BoundStmt { kind, span: stmt.span };
                }
                let assigned = match &expr.kind {
                    ExprKind::Assignment {
                        operator: AssignmentOperator::Assign,
                        value,
                        ..
                    } => Some(&**value),
                    _ => None,
                };
                let bound =
                    self.with_csharp73_stackallocs(assigned, |binder| binder.bind_expression(expr));
                if !is_statement_expression_as_written(expr, &bound.kind) {
                    self.report(Diagnostic::new(
                        DiagnosticKind::IllegalStatementExpression,
                        expr.span,
                    ));
                }
                if self.conditional_call_omitted(&bound) {
                    BoundStmtKind::Empty
                } else {
                    BoundStmtKind::Expression(bound)
                }
            }
            StmtKind::LocalDeclaration {
                ty,
                declarators,
                is_const,
            } => {
                if let Some(name) = crate::program::restricted_array_element(self, ty) {
                    self.report(Diagnostic::new(
                        DiagnosticKind::RestrictedTypeArrayElement { ty: name },
                        ty.span,
                    ));
                }
                if *is_const {
                    self.bind_const_local(ty, declarators)
                } else {
                    self.bind_local(ty, declarators)
                }
            }
            StmtKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let condition = self.bind_condition(condition);
                let then_branch = Box::new(self.bind_statement(then_branch));
                let else_branch = else_branch
                    .as_ref()
                    .map(|branch| Box::new(self.bind_statement(branch)));
                BoundStmtKind::If {
                    condition,
                    then_branch,
                    else_branch,
                }
            }
            StmtKind::While { condition, body } => {
                let condition = self.bind_condition(condition);
                self.enter_loop();
                let body = Box::new(self.bind_statement(body));
                self.exit_loop();
                BoundStmtKind::While { condition, body }
            }
            StmtKind::Return(value) => {
                let value_syntax = value.as_ref();
                let expected = self.current_return_type();
                let value = value.as_ref().map(|expr| {
                    match expected
                        .as_ref()
                        .and_then(|target| self.bind_target_typed(expr, target))
                    {
                        Some(bound) => bound,
                        None => self.bind_expression(expr),
                    }
                });
                if self.return_leaves_finally() {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ControlLeavesFinally,
                        stmt.span,
                    ));
                }
                self.check_return(value.as_ref(), stmt.span);
                let value = value.map(|v| self.convert_to_return_type(v));
                if let (Some(bound), Some(written)) = (&value, value_syntax) {
                    self.check_stack_escape(bound, written);
                }
                BoundStmtKind::Return(value)
            }
            StmtKind::DoWhile { body, condition } => {
                self.enter_loop();
                let body = Box::new(self.bind_statement(body));
                self.exit_loop();
                let condition = self.bind_condition(condition);
                BoundStmtKind::DoWhile { body, condition }
            }
            StmtKind::For {
                initializer,
                condition,
                iterators,
                body,
            } => self.bind_for(stmt.span, initializer.as_ref(), condition.as_ref(), iterators, body),
            StmtKind::ForEachDeconstruction {
                var_span,
                targets,
                collection,
                body,
            } => self.bind_foreach_deconstruction(*var_span, targets, collection, body, stmt.span),
            StmtKind::ForEach {
                ty,
                name,
                collection,
                body,
            } => {
                let collection = self.bind_expression(collection);
                let element_type = if self.is_implicitly_typed(ty) {
                    self.gate_feature(Feature::ImplicitlyTypedLocalVariable, ty.span);
                    self.for_each_inferred_element_type(&collection, ty.span)
                } else {
                    self.resolve_type_ref(ty)
                };
                // Edition 2, 15.8.4, uses System.Array's object-valued enumerator for every rank.
                // Later single-dimensional arrays use indexed loads of the array element type.
                // Rectangular arrays (19.6) retain System.Array's row-major enumeration order;
                // non-array collections use their selected enumerator pattern (15.8.4).
                let single_dimension_array =
                    matches!(collection.ty, TypeSymbol::Array { rank: 1, .. })
                        && !self.language_version().array_foreach_uses_object_current();
                self.enter_readonly_local(name, "foreach iteration variable");
                let enumerable = if single_dimension_array {
                    None
                } else {
                    self.bind_for_each_enumerable(
                        ty.span,
                        stmt.span,
                        &element_type,
                        name,
                        collection.clone(),
                        body,
                    )
                };
                if let Some(desugared) = enumerable {
                    self.exit_readonly_local();
                    desugared
                } else {
                    if !single_dimension_array
                        && !collection.ty.is_error()
                        && !matches!(collection.ty, TypeSymbol::Array { .. })
                    {
                        self.report(Diagnostic::new(
                            DiagnosticKind::ForEachNotEnumerable {
                                ty: format!("{}", collection.ty).into(),
                            },
                            stmt.span,
                        ));
                    }
                    let before_conversion = self.diagnostic_count();
                    let element_conversion = match &collection.ty {
                        TypeSymbol::Array { element, .. }
                            if **element != element_type
                                && !element.is_error()
                                && !element_type.is_error() =>
                        {
                            let current = BoundExpr {
                                kind: BoundExprKind::Temp(0),
                                ty: (**element).clone(),
                            };
                            Some(Box::new(self.foreach_element_value(current, &element_type, stmt.span)))
                        }
                        _ => None,
                    };
                    // At ISO-2 and C# 3 -- ISO-1 reads every array through the enumerator above --
                    // the expansion converts the enumerator's `Current`, an object, to the array's
                    // element type before the iteration variable's, `(V)(T)e.Current` (ECMA-334 4th
                    // ed 15.8.4, The foreach statement), and no conversion takes object to a
                    // pointer type (4th ed 27.2, Pointer types): so over an array of pointers that
                    // conversion is CS0030, once the element converts to the variable. The indexed
                    // reading here never forms `Current`, so the refusal is made here. From C# 4
                    // such a foreach reads each element itself (C# 4.0 spec 18.4.1, Pointer
                    // arrays).
                    if let TypeSymbol::Array { element, .. } = &collection.ty
                        && single_dimension_array
                        && matches!(**element, TypeSymbol::Pointer(_))
                        && !self.language_version().foreach_reads_pointer_array_elements()
                        && !self.diagnostics()[before_conversion..].iter().any(|diagnostic| {
                            diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
                        })
                    {
                        self.report(Diagnostic::new(
                            DiagnosticKind::CannotCast {
                                from: format!("{}", TypeSymbol::Special(SpecialType::Object)).into(),
                                to: format!("{element}").into(),
                            },
                            stmt.span,
                        ));
                    }
                    self.enter_scope_at(stmt.span);
                    self.declare_local(name, element_type.clone());
                    self.enter_loop();
                    let body = Box::new(self.bind_statement(body));
                    self.exit_loop();
                    self.exit_scope();
                    self.exit_readonly_local();
                    BoundStmtKind::ForEach {
                        name: name.clone(),
                        element_type,
                        collection,
                        element_conversion,
                        body,
                    }
                }
            }
            StmtKind::Break => {
                if !self.in_loop_or_switch() {
                    self.report(Diagnostic::new(DiagnosticKind::NoEnclosingLoop, stmt.span));
                } else if self.jump_leaves_finally() {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ControlLeavesFinally,
                        stmt.span,
                    ));
                }
                BoundStmtKind::Break
            }
            StmtKind::Continue => {
                if !self.in_loop() {
                    self.report(Diagnostic::new(DiagnosticKind::NoEnclosingLoop, stmt.span));
                } else if self.jump_leaves_finally() {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ControlLeavesFinally,
                        stmt.span,
                    ));
                }
                BoundStmtKind::Continue
            }
            StmtKind::Throw(value) => {
                let bound = value.as_ref().map(|expr| self.bind_thrown_value(expr));
                if value.is_none() && !self.in_catch() {
                    self.report(Diagnostic::new(
                        DiagnosticKind::RethrowOutsideCatch,
                        stmt.span,
                    ));
                }
                if let (Some(operand), Some(expr)) = (&bound, value.as_ref()) {
                    self.check_thrown_operand(operand, expr.span);
                }
                BoundStmtKind::Throw(bound)
            }
            StmtKind::Switch {
                expression,
                sections,
            } if sections
                .iter()
                .any(|section| section.labels.iter().any(|label| matches!(label, SwitchLabel::Pattern { .. }))) =>
            {
                self.bind_pattern_switch(stmt.span, expression, sections)
            }
            StmtKind::Switch {
                expression,
                sections,
            } => {
                let switch_span = expression.span;
                let expression = self.bind_expression(expression);
                let expression = self.coerce_switch_governing(expression);
                if matches!(expression.ty, TypeSymbol::Special(SpecialType::Boolean)) {
                    self.gate_feature(Feature::SwitchOnBool, switch_span);
                } else if !expression.ty.is_error()
                    && !self.is_switch_governing_type(&expression.ty)
                {
                    self.report(Diagnostic::new(
                        DiagnosticKind::SwitchGoverningType,
                        switch_span,
                    ));
                }
                self.enter_scope_at(stmt.span);
                self.enter_switch();
                self.label_scopes.enter(sections.iter().flat_map(|section| &section.statements));
                let mut seen_values: Vec<i64> = Vec::new();
                let mut seen_strings: Vec<Box<[u16]>> = Vec::new();
                let mut seen_null = false;
                let mut seen_default = false;
                let mut bound_sections = Vec::with_capacity(sections.len());
                for (index, section) in sections.iter().enumerate() {
                    let mut labels = Vec::with_capacity(section.labels.len());
                    for label in &section.labels {
                        let bound = self.bind_switch_label(label, &expression.ty);
                        let duplicate = match &bound {
                            BoundSwitchLabel::Case(value) if seen_values.contains(value) => {
                                Some(format!("case {value}").into())
                            }
                            BoundSwitchLabel::Case(value) => {
                                seen_values.push(*value);
                                None
                            }
                            BoundSwitchLabel::CaseString(text) if seen_strings.contains(text) => {
                                Some(Box::<str>::from("a duplicate string case"))
                            }
                            BoundSwitchLabel::CaseString(text) => {
                                seen_strings.push(text.clone());
                                None
                            }
                            BoundSwitchLabel::CaseNull if seen_null => {
                                Some(Box::<str>::from("case null"))
                            }
                            BoundSwitchLabel::CaseNull => {
                                seen_null = true;
                                None
                            }
                            BoundSwitchLabel::Pattern { .. } => None,
                            BoundSwitchLabel::Default if seen_default => {
                                Some(Box::<str>::from("default"))
                            }
                            BoundSwitchLabel::Default => {
                                seen_default = true;
                                None
                            }
                        };
                        if let Some(text) = duplicate {
                            let span = match label {
                                SwitchLabel::Case(expr) => expr.span,
                                SwitchLabel::Pattern { span, .. } => *span,
                                SwitchLabel::Default => section_anchor(section, switch_span),
                            };
                            self.report(Diagnostic::new(
                                DiagnosticKind::DuplicateCaseLabel { label: text },
                                span,
                            ));
                        }
                        labels.push(bound);
                    }
                    let statements: Vec<BoundStmt> = section
                        .statements
                        .iter()
                        .map(|statement| self.bind_statement(statement))
                        .collect();
                    if !statements.is_empty() && crate::flow::switch_section_completes(&statements) {
                        let label = labels
                            .last()
                            .map(switch_label_text)
                            .unwrap_or_else(|| Box::from("default:"));
                        let kind = if index + 1 == sections.len() {
                            DiagnosticKind::SwitchFallOutFinal { label }
                        } else {
                            DiagnosticKind::SwitchFallThrough { label }
                        };
                        self.report(Diagnostic::new(kind, section_anchor(section, switch_span)));
                    }
                    bound_sections.push(BoundSwitchSection { labels, statements });
                }
                self.exit_switch();
                self.exit_scope();
                self.label_scopes.exit();
                BoundStmtKind::Switch {
                    expression,
                    sections: bound_sections,
                    subject: None,
                }
            }
            StmtKind::Try {
                body,
                catches,
                finally_block,
            } => BoundStmtKind::Try {
                body: Box::new(self.bind_statement(body)),
                catches: {
                    if let Some(index) = catches
                        .iter()
                        .position(|catch| catch.exception_type.is_none() && catch.filter.is_none())
                    {
                        for later in &catches[index + 1..] {
                            self.report(Diagnostic::new(
                                DiagnosticKind::CatchAfterGeneralCatch,
                                later.span,
                            ));
                        }
                    }
                    catches.iter().map(|catch| self.bind_catch(catch)).collect()
                },
                finally: finally_block.as_ref().map(|block| {
                    self.enter_finally();
                    let bound = Box::new(self.bind_statement(block));
                    self.exit_finally();
                    bound
                }),
            },
            StmtKind::Lock { expression, body } => self.bind_lock(expression, body),
            StmtKind::Using {
                resource,
                body,
                declaration,
            } => self.bind_using(stmt.span, resource, body, *declaration),
            StmtKind::LocalFunction(function) => self.bind_local_function(function, stmt.span),
            StmtKind::Fixed {
                ty,
                name,
                init,
                body,
            } => self.bind_fixed(stmt.span, ty, name, init, body),
            StmtKind::Checked(inner) => {
                let saved_checked = self.checked_context;
                let saved_unchecked = self.unchecked_context;
                self.checked_context = true;
                self.unchecked_context = false;
                let bound = self.bind_statement(inner);
                self.checked_context = saved_checked;
                self.unchecked_context = saved_unchecked;
                BoundStmtKind::Checked(Box::new(bound))
            }
            StmtKind::Unchecked(inner) => {
                let saved_checked = self.checked_context;
                let saved_unchecked = self.unchecked_context;
                self.checked_context = false;
                self.unchecked_context = true;
                let bound = self.bind_statement(inner);
                self.checked_context = saved_checked;
                self.unchecked_context = saved_unchecked;
                BoundStmtKind::Unchecked(Box::new(bound))
            }
            StmtKind::Labeled { label, statement } => BoundStmtKind::Labeled {
                label: self.label_scopes.resolve(label),
                body: Box::new(self.bind_statement(statement)),
            },
            StmtKind::Goto(lamella_syntax::ast::GotoTarget::Label(name)) => {
                BoundStmtKind::Goto(self.label_scopes.resolve(name))
            }
            StmtKind::Goto(lamella_syntax::ast::GotoTarget::Case(expr)) => {
                if !self.in_switch() {
                    self.report(Diagnostic::new(
                        DiagnosticKind::GotoCaseOutsideSwitch,
                        stmt.span,
                    ));
                }
                let bound = self.bind_expression(expr);
                self.record_case_label_uses(&bound);
                match self.required_constant(expr, &bound) {
                    Some(Literal::String(text)) => BoundStmtKind::GotoCaseString(text),
                    Some(literal) => match crate::bound::literal_int_value(&literal) {
                        Some(value) => BoundStmtKind::GotoCase(value),
                        None => BoundStmtKind::Error,
                    },
                    None => {
                        self.report(Diagnostic::new(DiagnosticKind::ConstantExpected, expr.span));
                        BoundStmtKind::Error
                    }
                }
            }
            StmtKind::Goto(lamella_syntax::ast::GotoTarget::Default) => {
                BoundStmtKind::GotoDefault
            }
            StmtKind::Error => BoundStmtKind::Error,
        };
        BoundStmt {
            kind,
            span: stmt.span,
        }
    }

    /// Binds a `switch` label: a `case` constant to its value, or `default`. A
    /// non-constant case is `CS0150`, recovered as `case 0`.
    fn bind_switch_label(&mut self, label: &SwitchLabel, governing: &TypeSymbol) -> BoundSwitchLabel {
        match label {
            SwitchLabel::Default => BoundSwitchLabel::Default,
            SwitchLabel::Pattern { .. } => BoundSwitchLabel::Case(0),
            SwitchLabel::Case(expr) if crate::bound::is_default_literal(expr) => {
                self.report(Diagnostic::new(DiagnosticKind::DefaultLiteralPattern, expr.span));
                BoundSwitchLabel::Case(0)
            }
            SwitchLabel::Case(expr) => {
                let bound = self.bind_expression(expr);
                self.record_case_label_uses(&bound);
                self.check_assignable(&bound, governing, expr.span);
                match self.required_constant(expr, &bound) {
                    Some(Literal::String(text)) => BoundSwitchLabel::CaseString(text),
                    Some(Literal::Null) => BoundSwitchLabel::CaseNull,
                    Some(literal) => match crate::bound::literal_int_value(&literal) {
                        Some(value) => BoundSwitchLabel::Case(value),
                        None => {
                            self.report_non_constant_case(governing, expr.span);
                            BoundSwitchLabel::Case(0)
                        }
                    },
                    None => {
                        self.report_non_constant_case(governing, expr.span);
                        BoundSwitchLabel::Case(0)
                    }
                }
            }
        }
    }

    /// Whether `ty` can be PROVEN not to derive from `System.<name>` -- the same conservative walk
    /// [`Self::is_provably_not_exception`] makes, generalized so the attribute rule can reuse it.
    /// A chain that leaves this compilation answers false ("cannot prove"), so an unresolvable
    /// base never manufactures a diagnostic.
    pub(crate) fn is_provably_not_derived_from_system(&self, ty: &TypeSymbol, name: &str) -> bool {
        let Some(info) = self.model().get_by_symbol(ty) else {
            return false;
        };
        if info.kind != crate::symbols::TypeKind::Class {
            return true;
        }
        for link in self.model().base_class_chain(ty) {
            let Some(current) = link.info else {
                return false;
            };
            if &*current.namespace == "System" && &*current.name == name {
                return false;
            }
            if matches!(current.base, None | Some(TypeSymbol::Special(_))) {
                return true;
            }
        }
        false
    }

    /// Checks the type of the thrown value. ECMA-334 2nd ed 15.9.5 and ECMA-334 4th ed
    /// 15.9.5 require an exception type. The fourth edition also permits a type
    /// parameter whose effective base class is an exception type. C# 3.0 spec, 8.9.5
    /// and C# 4.0 spec, 8.9.5 retain that rule.
    ///
    /// ECMA-334 5th ed 13.10.6, ECMA-334 6th ed 12.10.6 and ECMA-334 7th ed 13.10.6
    /// permit an implicit conversion to `System.Exception`. For an invalid operand,
    /// C# 8 and later use the diagnostic for assignment to that type.
    pub(crate) fn check_thrown_operand(&mut self, operand: &BoundExpr, span: Span) {
        let assignment_diagnostic = self.language_version() >= LanguageVersion::CSharp8;
        if let BoundExprKind::TypeReference(ty) = &operand.kind {
            self.report(Diagnostic::new(
                DiagnosticKind::TypeUsedAsValue {
                    type_name: format!("{ty}").into(),
                },
                span,
            ));
            if !assignment_diagnostic {
                self.report(Diagnostic::new(
                    DiagnosticKind::CaughtTypeMustBeException,
                    span,
                ));
            }
            return;
        }
        let exception = TypeSymbol::Named([Box::from("System"), Box::from("Exception")].into());
        let model_has_exception = self.model().get_by_symbol(&exception).is_some();
        if assignment_diagnostic && model_has_exception {
            if matches!(operand.kind, BoundExprKind::MethodGroup { .. }) || !operand.ty.is_error() {
                self.check_assignable(operand, &exception, span);
            }
            return;
        }
        if matches!(operand.kind, BoundExprKind::MethodGroup { .. }) {
            self.report(Diagnostic::new(
                DiagnosticKind::CaughtTypeMustBeException,
                span,
            ));
            return;
        }
        if operand.ty.is_error() {
            return;
        }
        let not_an_exception = if !model_has_exception {
            self.is_provably_not_exception(&operand.ty)
        } else if self.language_version() < LanguageVersion::CSharp5 {
            !self.builtin_implicit_conversion(&operand.ty, &exception)
        } else {
            !self.assignable(operand, &exception)
        };
        if not_an_exception {
            self.report(Diagnostic::new(
                DiagnosticKind::CaughtTypeMustBeException,
                span,
            ));
        }
    }

    /// Whether `ty` can be PROVEN not to derive from `System.Exception`.
    ///
    /// A `catch` clause naming such a TYPE is `CS0155`, and at the rung Lamella compiles so is a
    /// `throw` of such a VALUE -- one code for both, which is why one predicate serves both. This
    /// walk answers for a `throw` only as [`Self::check_thrown_operand`]'s fallback, for a
    /// compilation whose corlib declares no `System.Exception` to test assignability against.
    ///
    /// Conservative in ONE direction. An unresolved type, or a class whose base chain leaves
    /// this compilation, answers false, so an exception type we cannot see is never falsely
    /// flagged; the cost is missing it. A primitive, `string` or `object` is decided outright
    /// -- `object` is `Exception`'s BASE, not its descendant -- and a struct, enum, interface
    /// or delegate cannot derive from a class at all.
    pub(crate) fn is_provably_not_exception(&self, ty: &TypeSymbol) -> bool {
        match ty {
            TypeSymbol::Error => return false,
            TypeSymbol::Special(SpecialType::Null) => return false,
            TypeSymbol::Special(_) => return true,
            _ => {}
        }
        let Some(info) = self.model().get_by_symbol(ty) else {
            return false;
        };
        if info.kind != crate::symbols::TypeKind::Class {
            return true;
        }
        for link in self.model().base_class_chain(ty) {
            let Some(current) = link.info else {
                return false;
            };
            if &*current.namespace == "System" && &*current.name == "Exception" {
                return false;
            }
            if matches!(current.base, None | Some(TypeSymbol::Special(_))) {
                return true;
            }
        }
        false
    }

    fn bind_catch(&mut self, catch: &CatchClause) -> BoundCatch {
        let scope_span = catch.span;
        let exception_type = catch
            .exception_type
            .as_ref()
            .map(|ty| self.resolve_type_ref(ty));
        if let (Some(resolved), Some(written)) = (&exception_type, &catch.exception_type) {
            if self.is_provably_not_exception(resolved) {
                self.report(Diagnostic::new(
                    DiagnosticKind::CaughtTypeMustBeException,
                    written.span,
                ));
            }
        }
        self.enter_scope_at(scope_span);
        if let Some(name) = &catch.name {
            if self.local_in_enclosing_scope(name) {
                self.report(Diagnostic::new(
                    DiagnosticKind::LocalShadowsEnclosing { name: name.clone() },
                    catch.name_span,
                ));
            }
            let ty = exception_type.clone().unwrap_or(TypeSymbol::Error);
            self.declare_local(name, ty);
        }
        let filter = catch.filter.as_ref().map(|condition| {
            self.enter_catch_filter();
            let bound = self.bind_condition(condition);
            self.exit_catch_filter();
            match &bound.kind {
                BoundExprKind::Literal(Literal::Boolean(true)) => {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ConstantTrueFilter,
                        condition.span,
                    ));
                }
                BoundExprKind::Literal(Literal::Boolean(false)) => {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ConstantFalseFilter,
                        condition.span,
                    ));
                }
                _ => {}
            }
            bound
        });
        self.enter_catch();
        let body = Box::new(self.bind_statement(&catch.body));
        self.exit_catch();
        self.exit_scope();
        BoundCatch {
            exception_type,
            name: catch.name.clone(),
            filter,
            body,
            span: catch.span,
        }
    }

    /// The iteration variable's value from `current`, the collection's element: the EXPLICIT
    /// conversion from the element's type to the variable's type `element_type` (15.8.4). An
    /// implicit conversion is taken where one exists, so an upcast or a boxing conversion compiles
    /// as it does in an assignment; otherwise the conversion is the cast `(V)current` -- a
    /// user-defined operator, an unboxing, a numeric narrowing or a reference cast that throws
    /// `InvalidCastException` -- and CS0030 when none exists.
    ///
    /// The one rule for both lowerings of `foreach`: an array's element read and an enumerator's
    /// `Current`.
    pub(crate) fn foreach_element_value(
        &mut self,
        current: BoundExpr,
        element_type: &TypeSymbol,
        span: Span,
    ) -> BoundExpr {
        if self.assignable(&current, element_type) {
            return self.convert(current, element_type);
        }
        // Edition 4, 13.2.3 and 13.2.5, allow a type parameter to convert to any interface.
        // Boxing through object preserves value copies and reference identity before the cast.
        if self.is_bare_type_parameter(&current.ty)
            && self
                .model()
                .get_by_symbol(element_type)
                .is_some_and(|info| info.kind == crate::symbols::TypeKind::Interface)
        {
            let boxed = self.convert(current, &TypeSymbol::Special(SpecialType::Object));
            return self.bind_cast(boxed, element_type.clone(), span);
        }
        self.bind_cast(current, element_type.clone(), span)
    }

    /// Desugars `foreach (V name in collection)` over a selected enumerable collection into the
    /// enumerator pattern (15.8.4): a block that declares the enumerator, then
    /// `while (e.MoveNext())` whose body converts `e.Current` ahead of the original
    /// body, the loop wrapped in `try { ... } finally { <e> as IDisposable, disposed if non-null }`.
    /// Arrays in C# 2 and later first convert Current to the array element type (edition 4).
    /// `None` when the collection has no `GetEnumerator` (the array/error path is kept).
    /// `statement_span` is the whole statement's, where an element that does not convert is
    /// reported (CS0030), as csc reports it.
    fn bind_for_each_enumerable(
        &mut self,
        span: Span,
        statement_span: Span,
        element_type: &TypeSymbol,
        name: &str,
        collection: BoundExpr,
        body: &Stmt,
    ) -> Option<BoundStmtKind> {
        let array_element = match &collection.ty {
            TypeSymbol::Array { element, .. }
                if !self.language_version().array_foreach_uses_object_current() =>
            {
                Some((**element).clone())
            }
            _ => None,
        };
        let (collection, get_enumerator) = self.foreach_collection(collection, span)?;
        let enumerator_type = get_enumerator.return_type.clone();
        // Lookup includes inherited interface members, including IEnumerator's members on
        // IDictionaryEnumerator. A pattern enumerator need not implement IEnumerator; an
        // incomplete pattern cannot borrow its members without changing the collection too.
        let members =
            self.quietly(|binder| binder.foreach_enumerator_members(&enumerator_type, span));
        let Some((move_next, get_current)) = members else {
            self.report(Diagnostic::new(
                DiagnosticKind::ForEachInvalidEnumerator {
                    enumerator: format!("{enumerator_type}").into(),
                    collection: format!("{}", collection.ty).into(),
                },
                statement_span,
            ));
            // An invalid pattern still binds the body in the iteration variable's loop scope.
            self.enter_scope_at(span);
            self.declare_local(name, element_type.clone());
            self.enter_loop();
            let _ = self.bind_statement(body);
            self.exit_loop();
            self.exit_scope();
            return Some(BoundStmtKind::Block(Vec::new()));
        };
        if self.foreach_needs_generic_interface_calls(&enumerator_type, &move_next, &get_current) {
            let mut diagnostic = Diagnostic::new(
                DiagnosticKind::FeatureNotInThisBuild {
                    feature: "foreach interface calls and disposal on a type-parameter enumerator"
                        .into(),
                    permitted_by: self.language_version(),
                    instead: None,
                },
                statement_span,
            );
            // The pattern is valid; defer this capability refusal until all language checks pass.
            diagnostic.phase = crate::diagnostic::DiagnosticPhase::Emission;
            self.report(diagnostic);
            return Some(BoundStmtKind::Block(Vec::new()));
        }

        let enumerator: Box<str> = format!("<enumerator>{}", span.start).into();
        let enumerator_ref = || BoundExpr {
            kind: BoundExprKind::Local(enumerator.clone()),
            ty: enumerator_type.clone(),
        };

        let enumerator_decl = BoundStmt {
            kind: BoundStmtKind::Local {
                ty: enumerator_type.clone(),
                declarators: alloc::vec![BoundDeclarator {
                    name: enumerator.clone(),
                    initializer: Some(self.foreach_call(collection, get_enumerator, statement_span)),
                }],
            },
            span,
        };
        // Edition 4, 15.8.4, assigns (V)(T)e.Current: a rectangular array's T is its element
        // type even though IEnumerator.Current returns object. Edition 2 casts directly to V.
        let condition = self.foreach_call(enumerator_ref(), move_next, statement_span);
        let current = self.foreach_call(enumerator_ref(), get_current, statement_span);
        let element_value = match array_element {
            // No conversion takes `Current`, an object, to a pointer element type (ECMA-334 4th ed
            // 27.2, Pointer types). That refusal is reported once the element converts to the
            // iteration variable: an element that does not is the one CS0030, as over a
            // single-dimensional array of pointers, and as csc reports it.
            Some(array_element) if matches!(array_element, TypeSymbol::Pointer(_)) => {
                let element = self.quietly(|binder| {
                    binder.foreach_element_value(current.clone(), &array_element, statement_span)
                });
                let before_variable = self.diagnostic_count();
                let value = self.foreach_element_value(element, element_type, statement_span);
                if !self.diagnostics()[before_variable..].iter().any(|diagnostic| {
                    diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
                }) {
                    let _ = self.foreach_element_value(current, &array_element, statement_span);
                }
                value
            }
            Some(array_element) => {
                let current = self.foreach_element_value(current, &array_element, statement_span);
                self.foreach_element_value(current, element_type, statement_span)
            }
            None => self.foreach_element_value(current, element_type, statement_span),
        };

        self.enter_scope_at(span);
        self.declare_local(name, element_type.clone());
        self.enter_loop();
        let bound_body = self.bind_statement(body);
        self.exit_loop();
        self.exit_scope();

        // while (<e>.MoveNext()) { V name = <converted Current>; <body> }
        let element_decl = BoundStmt {
            kind: BoundStmtKind::Local {
                ty: element_type.clone(),
                declarators: alloc::vec![BoundDeclarator {
                    name: name.into(),
                    initializer: Some(element_value),
                }],
            },
            span,
        };
        let while_stmt = BoundStmt {
            kind: BoundStmtKind::While {
                condition,
                body: Box::new(BoundStmt {
                    kind: BoundStmtKind::Block(alloc::vec![element_decl, bound_body]),
                    span,
                }),
            },
            span,
        };

        let idisposable: TypeSymbol = {
            let parts: alloc::vec::Vec<Box<str>> =
                alloc::vec!["System".into(), "IDisposable".into()];
            TypeSymbol::Named(parts.into_boxed_slice())
        };
        let disposal_would_box = self.type_is_by_ref_like(&enumerator_type);
        let loop_stmt = match self
            .resolve_instance_method(&idisposable, "Dispose", span)
            .filter(|_| !disposal_would_box)
        {
            Some(dispose) => {
                let disposable: Box<str> = format!("<disposable>{}", span.start).into();
                let disposable_ref = || BoundExpr {
                    kind: BoundExprKind::Local(disposable.clone()),
                    ty: idisposable.clone(),
                };
                let disposable_decl = BoundStmt {
                    kind: BoundStmtKind::Local {
                        ty: idisposable.clone(),
                        declarators: alloc::vec![BoundDeclarator {
                            name: disposable.clone(),
                            initializer: Some(BoundExpr {
                                kind: BoundExprKind::TypeTest {
                                    operation: lamella_syntax::ast::TypeTestOperation::As,
                                    operand: Box::new(enumerator_ref()),
                                    target: idisposable.clone(),
                                    declares: None,
                                },
                                ty: idisposable.clone(),
                            }),
                        }],
                    },
                    span,
                };
                let guard = BoundStmt {
                    kind: BoundStmtKind::If {
                        condition: BoundExpr {
                            kind: BoundExprKind::Binary {
                                operator: lamella_syntax::ast::BinaryOperator::NotEqual,
                                left: Box::new(disposable_ref()),
                                right: Box::new(BoundExpr {
                                    kind: BoundExprKind::Literal(Literal::Null),
                                    ty: TypeSymbol::Special(SpecialType::Object),
                                }),
                                checked: false,
                            },
                            ty: TypeSymbol::Special(SpecialType::Boolean),
                        },
                        then_branch: Box::new(BoundStmt {
                            kind: BoundStmtKind::Expression(self.foreach_call(
                                disposable_ref(),
                                dispose,
                                statement_span,
                            )),
                            span,
                        }),
                        else_branch: None,
                    },
                    span,
                };
                let finally = BoundStmt {
                    kind: BoundStmtKind::Block(alloc::vec![disposable_decl, guard]),
                    span: Span::HIDDEN,
                };
                BoundStmt {
                    kind: BoundStmtKind::Try {
                        body: Box::new(while_stmt),
                        catches: Vec::new(),
                        finally: Some(Box::new(finally)),
                    },
                    span,
                }
            }
            None => while_stmt,
        };
        Some(BoundStmtKind::Block(alloc::vec![enumerator_decl, loop_stmt]))
    }

    /// Desugars `lock (x) body` (15.12) to the monitor pattern: evaluate `x` once into an
    /// `object` temp, `Monitor.Enter` it, then `try { body } finally { Monitor.Exit }`. 1st-ed
    /// CIL puts Enter before the try (the `ref taken` overload is 2.0+); the locking is identical.
    fn bind_lock(&mut self, expression: &Expr, body: &Stmt) -> BoundStmtKind {
        let span = expression.span;
        let object_ty = TypeSymbol::Special(SpecialType::Object);
        let held = self.bind_expression(expression);
        if !held.ty.is_error() && self.is_value_type(&held.ty) {
            let ty = format!("{}", held.ty).into();
            self.report(Diagnostic::new(
                DiagnosticKind::LockRequiresReferenceType { ty },
                span,
            ));
        }
        let held = self.convert(held, &object_ty);
        self.enter_lock();
        let bound_body = self.bind_statement(body);
        self.exit_lock();
        lower_monitor(held, bound_body, span)
    }

    /// A resource must convert implicitly to `IDisposable` (ECMA-334 fourth edition 15.13;
    /// seventh edition 13.14). Nullable boxing uses the payload's interfaces (11.3.1).
    /// C# 8 also permits a ref struct with an accessible instance `void Dispose()` pattern.
    /// A missing base or interface prevents a definitive conversion error.
    fn check_disposable(&mut self, ty: &TypeSymbol, span: Span) {
        if ty.is_error() {
            return;
        }
        let disposable =
            TypeSymbol::Named(alloc::vec!["System".into(), "IDisposable".into()].into());
        let resource = crate::conversion::nullable_underlying(ty).unwrap_or(ty);
        if self.satisfies_named_constraint(resource, &disposable) {
            return;
        }
        if self.language_version() >= LanguageVersion::CSharp8
            && self.type_is_by_ref_like(resource)
            && self.resolve_dispose_pattern(resource).is_some()
        {
            return;
        }
        if !self.has_complete_type_hierarchy(resource) {
            return;
        }
        self.report(Diagnostic::new(
            DiagnosticKind::UsingRequiresDisposable {
                ty: format!("{ty}").into(),
            },
            span,
        ));
    }

    /// Saves each resource once and nests `try`/`finally` blocks so disposal runs in reverse
    /// acquisition order. Reference and nullable resources are disposed only when present.
    fn bind_using(
        &mut self,
        span: Span,
        resource: &UsingResource,
        body: &Stmt,
        declaration: bool,
    ) -> BoundStmtKind {
        self.enter_scope_at(span);
        if declaration {
            if let Some(scope) = self.innermost_scope_id() {
                self.merge_scope_into_parent(scope);
            }
        }
        let mut resource_decls: alloc::vec::Vec<BoundStmt> = Vec::new();
        let mut resources: alloc::vec::Vec<(Box<str>, TypeSymbol)> = Vec::new();
        match resource {
            UsingResource::Declaration { ty, declarators } => {
                let first = self.bind_local(ty, &declarators[..1]);
                let resource_ty = match &first {
                    BoundStmtKind::Local { ty, .. } => ty.clone(),
                    _ => TypeSymbol::Error,
                };
                // Every declarator shares the type, so admission is checked once.
                self.check_disposable(&resource_ty, ty.span);
                let mut first = Some(first);
                for declarator in declarators {
                    let one = match first.take() {
                        Some(bound) => bound,
                        None => self.bind_local(ty, core::slice::from_ref(declarator)),
                    };
                    resource_decls.push(BoundStmt {
                        kind: one,
                        span: ty.span,
                    });
                    resources.push((declarator.name.clone(), resource_ty.clone()));
                    self.enter_readonly_local(&declarator.name, "using variable");
                }
            }
            UsingResource::Expression(expression) => {
                let span = expression.span;
                let bound = self.bind_expression(expression);
                self.check_disposable(&bound.ty, span);
                let resource_ty = if matches!(bound.ty, TypeSymbol::Special(SpecialType::Null)) {
                    TypeSymbol::Special(SpecialType::Object)
                } else {
                    bound.ty.clone()
                };
                let temp: Box<str> = format!("<using>{}", span.start).into();
                resource_decls.push(BoundStmt {
                    kind: BoundStmtKind::Local {
                        ty: resource_ty.clone(),
                        declarators: alloc::vec![BoundDeclarator {
                            name: temp.clone(),
                            initializer: Some(bound),
                        }],
                    },
                    span,
                });
                resources.push((temp, resource_ty));
            }
        }
        if declaration && matches!(body.kind, StmtKind::Block(_)) {
            self.merge_next_scope_into_current();
        }
        let bound_body = self.bind_statement(body);
        for _ in 0..resources.len() {
            self.exit_readonly_local();
        }
        self.exit_scope();

        let span = body.span;
        let idisposable: TypeSymbol = {
            let parts: alloc::vec::Vec<Box<str>> =
                alloc::vec!["System".into(), "IDisposable".into()];
            TypeSymbol::Named(parts.into_boxed_slice())
        };
        let Some(dispose) = self.resolve_instance_method(&idisposable, "Dispose", span) else {
            resource_decls.push(bound_body);
            return BoundStmtKind::Block(resource_decls);
        };
        let mut per_resource: alloc::vec::Vec<alloc::vec::Vec<BoundStmt>> =
            resources.iter().map(|_| Vec::new()).collect();
        for (index, (name, resource_ty)) in resources.iter().enumerate() {
            let finally_stmts = &mut per_resource[index];
            if crate::conversion::nullable_underlying(resource_ty).is_some() {
                let resource = BoundExpr {
                    kind: BoundExprKind::Local(name.clone()),
                    ty: resource_ty.clone(),
                };
                let has_value = self.resolve_property_getter(resource_ty, "HasValue", span);
                let value = self.nullable_value(resource.clone(), span);
                let (Some(has_value), Some(value)) = (has_value, value) else {
                    self.report(Diagnostic::new(
                        DiagnosticKind::FeatureNotInThisBuild {
                            feature: "nullable resource disposal without the Nullable accessors"
                                .into(),
                            permitted_by: self.language_version(),
                            instead: None,
                        },
                        span,
                    ));
                    continue;
                };
                let call = |receiver: BoundExpr, method: MethodReference| BoundExpr {
                    ty: method.return_type.clone(),
                    kind: BoundExprKind::Call {
                        callee: Box::new(BoundExpr {
                            kind: BoundExprKind::MethodGroup {
                                receiver_is_explicit: false,
                                receiver: Box::new(receiver),
                                name: method.name.clone(),
                            },
                            ty: TypeSymbol::Error,
                        }),
                        arguments: Vec::new(),
                        method: Some(method),
                    },
                };
                // The payload is a copy. Interface dispatch also handles explicit implementations
                // and constrained type parameters without boxing the value.
                finally_stmts.push(BoundStmt {
                    kind: BoundStmtKind::If {
                        condition: call(resource, has_value),
                        then_branch: Box::new(BoundStmt {
                            kind: BoundStmtKind::Expression(call(value, dispose.clone())),
                            span,
                        }),
                        else_branch: None,
                    },
                    span,
                });
                continue;
            }
            if self.is_value_type(resource_ty) {
                // Interface dispatch includes explicit implementations. Ref structs use
                // their pattern member because they cannot be boxed to an interface.
                let resource = BoundExpr {
                    kind: BoundExprKind::Local(name.clone()),
                    ty: resource_ty.clone(),
                };
                let call = if self.type_is_by_ref_like(resource_ty) {
                    self.bind_dispose_pattern(resource)
                } else {
                    Some(BoundExpr {
                        kind: BoundExprKind::Call {
                            callee: Box::new(BoundExpr {
                                kind: BoundExprKind::MethodGroup {
                                    receiver_is_explicit: false,
                                    receiver: Box::new(resource),
                                    name: dispose.name.clone(),
                                },
                                ty: TypeSymbol::Error,
                            }),
                            arguments: Vec::new(),
                            method: Some(dispose.clone()),
                        },
                        ty: dispose.return_type.clone(),
                    })
                };
                if let Some(call) = call {
                    finally_stmts.push(BoundStmt {
                        kind: BoundStmtKind::Expression(call),
                        span,
                    });
                }
                continue;
            }
            let disposable: Box<str> = format!("<dispose>{}_{}", span.start, index).into();
            let disposable_ref = || BoundExpr {
                kind: BoundExprKind::Local(disposable.clone()),
                ty: idisposable.clone(),
            };
            finally_stmts.push(BoundStmt {
                kind: BoundStmtKind::Local {
                    ty: idisposable.clone(),
                    declarators: alloc::vec![BoundDeclarator {
                        name: disposable.clone(),
                        initializer: Some(BoundExpr {
                            kind: BoundExprKind::TypeTest {
                                operation: lamella_syntax::ast::TypeTestOperation::As,
                                operand: Box::new(BoundExpr {
                                    kind: BoundExprKind::Local(name.clone()),
                                    ty: resource_ty.clone(),
                                }),
                                target: idisposable.clone(),
                                declares: None,
                            },
                            ty: idisposable.clone(),
                        }),
                    }],
                },
                span,
            });
            finally_stmts.push(BoundStmt {
                kind: BoundStmtKind::If {
                    condition: BoundExpr {
                        kind: BoundExprKind::Binary {
                            operator: lamella_syntax::ast::BinaryOperator::NotEqual,
                            left: Box::new(disposable_ref()),
                            right: Box::new(BoundExpr {
                                kind: BoundExprKind::Literal(Literal::Null),
                                ty: TypeSymbol::Special(SpecialType::Object),
                            }),
                            checked: false,
                        },
                        ty: TypeSymbol::Special(SpecialType::Boolean),
                    },
                    then_branch: Box::new(BoundStmt {
                        kind: BoundStmtKind::Expression(BoundExpr {
                            kind: BoundExprKind::Call {
                                callee: Box::new(BoundExpr {
                                    kind: BoundExprKind::MethodGroup {
                                        receiver_is_explicit: false,
                                        receiver: Box::new(disposable_ref()),
                                        name: dispose.name.clone(),
                                    },
                                    ty: TypeSymbol::Error,
                                }),
                                arguments: Vec::new(),
                                method: Some(dispose.clone()),
                            },
                            ty: dispose.return_type.clone(),
                        }),
                        span,
                    }),
                    else_branch: None,
                },
                span,
            });
        }
        // NESTED, ONE `using` PER RESOURCE, WHICH IS WHAT THE SPEC SAYS.
        // `using (A a = x, B b = y) S` means `using (A a = x) { using (B b = y) S }` (15.13),
        // and the difference only shows when an acquisition THROWS: a flat lowering acquires every
        // resource BEFORE the try, so a second acquisition that throws escapes with the first
        // resource never disposed -- a leak in the one construct people write in order not to
        // leak, and silent, because the exception it throws is the one they expected.
        //
        // Built inside out: the body is wrapped by the last resource's try/finally, that by the
        // one before it, and each declaration sits immediately outside its own guard. Disposal
        // order falls out of the nesting, innermost first.
        let mut inner = bound_body;
        for (decl, finally_stmts) in resource_decls
            .into_iter()
            .zip(per_resource.into_iter())
            .rev()
        {
            let guarded = BoundStmt {
                kind: BoundStmtKind::Try {
                    body: Box::new(inner),
                    catches: Vec::new(),
                    finally: Some(Box::new(BoundStmt {
                        kind: BoundStmtKind::Block(finally_stmts),
                        span: Span::HIDDEN,
                    })),
                },
                span,
            };
            inner = BoundStmt {
                kind: BoundStmtKind::Block(alloc::vec![decl, guarded]),
                span,
            };
        }
        inner.kind
    }

    /// Binds a `fixed (T* name = init) body`: `init` (an array/string) is pinned, and `name`
    /// is a `T*` bound (definitely assigned) in the body's scope.
    fn bind_fixed(
        &mut self,
        span: Span,
        ty: &lamella_syntax::ast::TypeRef,
        name: &str,
        init: &Expr,
        body: &Stmt,
    ) -> BoundStmtKind {
        // The fixed statement is admitted only in an unsafe context (ECMA-334 2nd ed 25.6, The
        // fixed statement), reported at its keyword, as its pointer type is at the type.
        self.require_unsafe_context(span);
        let pointer_ty = self.resolve_type_ref(ty);
        let element = match &pointer_ty {
            TypeSymbol::Pointer(inner) => (**inner).clone(),
            _ => TypeSymbol::Error,
        };
        let bound_init = self.bind_expression(init);
        self.check_fixed_address(init, &bound_init);
        self.enter_scope_at(span);
        self.declare_local(name, pointer_ty);
        self.enter_fixed_variable(name);
        let body = Box::new(self.bind_statement(body));
        self.exit_readonly_local();
        self.exit_scope();
        BoundStmtKind::Fixed {
            name: name.into(),
            element,
            init: bound_init,
            body,
        }
    }

    fn bind_for(
        &mut self,
        span: Span,
        initializer: Option<&ForInitializer>,
        condition: Option<&Expr>,
        iterators: &[Expr],
        body: &Stmt,
    ) -> BoundStmtKind {
        self.enter_scope_at(span);
        let initializer = match initializer {
            None => Vec::new(),
            Some(ForInitializer::Declaration { ty, declarators }) => {
                let kind = self.bind_local(ty, declarators);
                alloc::vec![BoundStmt {
                    kind,
                    span: ty.span,
                }]
            }
            Some(ForInitializer::Expressions(expressions)) => expressions
                .iter()
                .map(|expression| BoundStmt {
                    kind: BoundStmtKind::Expression(self.bind_expression(expression)),
                    span: expression.span,
                })
                .collect(),
        };
        let condition = condition.map(|condition| self.bind_condition(condition));
        let iterators = iterators
            .iter()
            .map(|iterator| self.bind_expression(iterator))
            .collect();
        self.enter_loop();
        let body = Box::new(self.bind_statement(body));
        self.exit_loop();
        self.exit_scope();
        BoundStmtKind::For {
            initializer,
            condition,
            iterators,
            body,
        }
    }

    fn bind_local(&mut self, ty: &TypeRef, declarators: &[VariableDeclarator]) -> BoundStmtKind {
        let initializers = declarators
            .iter()
            .filter_map(|declarator| declarator.initializer.as_ref());
        self.with_csharp73_stackallocs(initializers, |binder| {
            binder.bind_local_declarators(ty, declarators)
        })
    }

    fn bind_local_declarators(
        &mut self,
        ty: &TypeRef,
        declarators: &[VariableDeclarator],
    ) -> BoundStmtKind {
        if let TypeRefKind::ByRef {
            referent,
            is_readonly,
        } = &ty.kind
        {
            return self.bind_ref_local(referent, *is_readonly, declarators);
        }
        if self.is_implicitly_typed(ty) {
            return self.bind_implicitly_typed_local(ty, declarators);
        }
        let declared = self.resolve_type_ref(ty);
        if declared.is_void() {
            self.report(Diagnostic::new(DiagnosticKind::VoidLocal, ty.span));
        }
        if crate::conversion::is_by_ref_like(self.model(), &declared) {
            self.gate_async_ref_local(ty.span);
        }
        let mut bound = Vec::with_capacity(declarators.len());
        for declarator in declarators {
            self.check_local_name_available(declarator);
            // The initializer is in the local's scope. Definite assignment still checks
            // reads, while an assignment in the initializer may write the local itself.
            self.declare_local(&declarator.name, declared.clone());
            let initializer = declarator.initializer.as_ref().map(|expr| {
                let outer = self.set_local_initializer_target(true);
                let target_typed = self.bind_target_typed(expr, &declared);
                self.set_local_initializer_target(outer);
                if let Some(bound) = target_typed {
                    if bound.ty.is_error() || !self.assignable(&bound, &declared) {
                        self.exempt_local_from_unused(&declarator.name);
                    }
                    return bound;
                }
                if matches!(&expr.kind, ExprKind::ArrayInitializer(_)) {
                    let (lengths, elements) = match self.bind_rectangular_array(expr, &declared, &[]) {
                        Some(rectangular) => rectangular,
                        None => (Vec::new(), self.bind_array_initializer(expr, &declared)),
                    };
                    return BoundExpr {
                        kind: BoundExprKind::ArrayCreation { lengths, elements },
                        ty: declared.clone(),
                    };
                }
                if matches!(expr.kind, ExprKind::RefArgument { .. }) {
                    self.report(Diagnostic::new(
                        DiagnosticKind::CannotInitializeByValueWithRef,
                        expr.span,
                    ));
                }
                let value = self.bind_initializer_expression(expr);
                if value.ty.is_error() || !self.assignable(&value, &declared) {
                    self.exempt_local_from_unused(&declarator.name);
                }
                self.check_assignable(&value, &declared, declarator.span);
                self.convert(value, &declared)
            });
            self.note_stack_bound_local(&declarator.name, initializer.as_ref());
            self.record_local_tuple_names(&declarator.name, crate::bind::tuple_element_names(ty));
            bound.push(BoundDeclarator {
                name: declarator.name.clone(),
                initializer,
            });
        }
        BoundStmtKind::Local {
            ty: declared,
            declarators: bound,
        }
    }

    /// Binds a BY-REFERENCE local declaration, `ref T r = ref e;` (C# 7.0) and `ref readonly T r`
    /// (C# 7.2).
    ///
    /// **THE LOCAL IS DECLARED IN SCOPE WITH THE REFERENT TYPE AND THE STATEMENT CARRIES THE
    /// BYREF**, and the split is the whole design. A read of `r` yields `int`, so every use site --
    /// arithmetic, a call argument, an assignment, overload resolution -- type-checks with no
    /// knowledge of this feature at all, which is the same arrangement a `ref` PARAMETER has had
    /// since before it existed. The `ByRef` on the bound statement is what the emitter's frame
    /// reads, and it is what makes the local's SIGNATURE `T&` and its reads and writes indirect.
    ///
    /// **EVERY DECLARATOR OF A `ref` DECLARATION IS ITSELF BY REFERENCE**, measured rather than
    /// assumed: `ref int r = ref a[0], s = a[1];` is CS8172 at `s`. The `ref` is not a
    /// per-declarator spelling that the others may decline.
    ///
    /// Three refusals, each measured at 7.0 and each with its own code:
    ///
    /// | shape | code |
    /// |---|---|
    /// | `ref int r;` -- no initializer | `CS8174` |
    /// | `ref int r = a[0];` -- a VALUE initializer | `CS8172` |
    /// | an initializer naming no storage | `CS1510`/`CS0192`/`CS0206`, via `check_ref_operand` |
    fn bind_ref_local(
        &mut self,
        referent: &TypeRef,
        is_readonly: bool,
        declarators: &[VariableDeclarator],
    ) -> BoundStmtKind {
        let implicit = self.is_implicitly_typed(referent);
        if implicit {
            self.gate_feature(Feature::ImplicitlyTypedLocalVariable, referent.span);
        }
        if let Some(first) = declarators.first() {
            self.gate_async_ref_local(first.span);
        }
        let declared = if implicit {
            let saved = self.diagnostic_count();
            let inferred = declarators
                .first()
                .and_then(|declarator| declarator.initializer.as_ref())
                .map(|expr| self.bind_expression(expr).ty)
                .unwrap_or(TypeSymbol::Error);
            self.truncate_diagnostics(saved);
            inferred
        } else {
            self.resolve_type_ref(referent)
        };
        let mut bound = Vec::with_capacity(declarators.len());
        for declarator in declarators {
            self.check_local_name_available(declarator);
            let (initializer, returnable) = match &declarator.initializer {
                Some(expr) if matches!(expr.kind, ExprKind::RefArgument { .. }) => {
                    let value = self.bind_expression(expr);
                    let returnable = match &value.kind {
                        BoundExprKind::Ref { operand, .. } => {
                            self.check_assignable(operand, &declared, declarator.span);
                            self.storage_outlives_frame(operand)
                        }
                        _ => false,
                    };
                    (Some(value), returnable)
                }
                Some(expr) => {
                    self.report(Diagnostic::new(
                        DiagnosticKind::CannotInitializeByRefWithValue,
                        expr.span,
                    ));
                    let value = self.bind_expression(expr);
                    (Some(value), false)
                }
                None => {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ByRefLocalMustHaveInitializer {
                            name: declarator.name.clone(),
                        },
                        declarator.span,
                    ));
                    (None, false)
                }
            };
            self.declare_local(&declarator.name, declared.clone());
            self.declare_ref_local(&declarator.name, returnable, is_readonly);
            bound.push(BoundDeclarator {
                name: declarator.name.clone(),
                initializer,
            });
        }
        BoundStmtKind::Local {
            ty: TypeSymbol::ByRef(alloc::boxed::Box::new(declared)),
            declarators: bound,
        }
    }

    /// Reports `CS0128` (a local of this name is already declared in this scope) or `CS0136` (it
    /// shadows one in an enclosing scope) for `declarator`, if either applies (15.5.1).
    ///
    /// Shared by all three declaration binders -- explicit local, implicitly typed local, local
    /// constant. It was written out at two of them, and a copied block is invisible to whoever adds
    /// the third: extracting it is what makes "every local declaration checks its name" true by
    /// construction rather than by inspection.
    fn check_local_name_available(&mut self, declarator: &VariableDeclarator) {
        if self.local_in_current_scope(&declarator.name) {
            self.report(Diagnostic::new(
                DiagnosticKind::DuplicateLocal {
                    name: declarator.name.clone(),
                },
                declarator.span,
            ));
        } else if self.local_in_enclosing_scope(&declarator.name) {
            self.report(Diagnostic::new(
                DiagnosticKind::LocalShadowsEnclosing {
                    name: declarator.name.clone(),
                },
                declarator.span,
            ));
        }
    }

    /// Whether `ty` is the contextual keyword `var` standing for an inferred type, rather than a
    /// type name (C# 3.0 spec, 8.5.1).
    ///
    ///
    ///
    /// The resolution is QUIET because this is a question and not the place an absence gets
    /// reported: the `var` that does not resolve is about to become an inferred type, and the one
    /// that does resolve is reported, if at all, by the ordinary path that follows.
    ///
    pub(crate) fn is_implicitly_typed(&mut self, ty: &TypeRef) -> bool {
        if ty.verbatim_name {
            return false;
        }
        let TypeRefKind::Name(parts) = &ty.kind else {
            return false;
        };
        let [only] = &parts[..] else {
            return false;
        };
        if &**only != "var" {
            return false;
        }
        self.resolve_named_type_quietly(&bind_type(ty), ty.span)
            .is_error()
    }

    /// The type of an implicitly typed iteration variable -- `foreach (var v in collection)`
    /// (C# 3.0 spec, 8.8.4: *"its type is taken to be the element type of the foreach statement"*).
    ///
    /// **8.8.4's determination, in its order**, and it is the SAME determination
    /// [`Binder::bind_for_each_enumerable`](Self::bind_for_each_enumerable) makes below -- an array
    /// yields its element type, and anything else yields the type of `Current` on whatever
    /// `GetEnumerator` returns. Asking here and binding there must agree, because the desugaring
    /// inserts a cast from `Current` to this type; a disagreement would be a cast that narrows.
    ///
    /// **NOT the C# 4.0 rule.** Later editions add a `dynamic` case to this clause -- if the
    /// collection is `dynamic` the inferred type is `dynamic` rather than `object` -- and rename
    /// the result the *iteration type*. Neither belongs at this rung: `dynamic` does not exist in
    /// C# 3.0, and this feature is C# 3.0's.
    ///
    /// The lookup is QUIET because `bind_for_each_enumerable` performs it again for real a few
    /// lines later. Without that, a collection whose `GetEnumerator` does not resolve would draw
    /// every overload-resolution diagnostic of the attempt twice.
    fn for_each_inferred_element_type(
        &mut self,
        collection: &BoundExpr,
        span: Span,
    ) -> TypeSymbol {
        if let TypeSymbol::Array { element, .. } = &collection.ty {
            return (**element).clone();
        }
        if collection.ty.is_error() {
            return TypeSymbol::Error;
        }
        self.quietly(|binder| {
            let Some((_, get_enumerator)) = binder.foreach_collection(collection.clone(), span)
            else {
                return TypeSymbol::Error;
            };
            let enumerator_type = get_enumerator.return_type;
            if binder.is_bare_type_parameter(&enumerator_type)
                || binder
                    .model()
                    .get_by_symbol(&enumerator_type)
                    .is_some_and(|info| info.kind == crate::symbols::TypeKind::Interface)
            {
                return binder
                    .foreach_enumerator_members(&enumerator_type, span)
                    .map_or(TypeSymbol::Error, |(_, current)| current.return_type);
            }
            binder
                .resolve_property_getter(&enumerator_type, "Current", span)
                .map_or_else(
                    || {
                        TypeSymbol::Special(SpecialType::Object)
                    },
                    |current| current.return_type,
                )
        })
    }

    /// Binds an implicitly typed local declaration -- `var x = expr;` (C# 3.0 spec, 8.5.1).
    ///
    /// The local's type is the initializer's, and nothing downstream changes: 8.5.1's *"precisely
    /// equivalent to the following explicitly typed declarations"* is literal, so this produces the
    /// same [`BoundStmtKind::Local`] an explicit type produces and no emitter can tell which
    /// spelling it came from. That is also why the feature needs no emit path of its own.
    ///
    ///
    /// **A SECOND PATH THROUGH A DECISION IS WHERE THE FIRST PATH'S REFUSALS GO MISSING**, so the
    /// explicit path's are enumerated here rather than left to be noticed: the name-availability
    /// check is SHARED ([`Binder::check_local_name_available`](Self::check_local_name_available));
    /// `CS1547` (a `void` local) cannot arise, because `void` is not a type an expression has and
    /// the void initializer is refused as `CS0815` first; and the assignability check and its
    /// conversion are absent because the target type IS the initializer's, which makes the
    /// conversion the identity.
    fn bind_implicitly_typed_local(
        &mut self,
        ty: &TypeRef,
        declarators: &[VariableDeclarator],
    ) -> BoundStmtKind {
        self.gate_feature(Feature::ImplicitlyTypedLocalVariable, ty.span);
        if declarators.len() > 1 {
            self.report(Diagnostic::new(
                DiagnosticKind::ImplicitlyTypedLocalMultipleDeclarators,
                ty.span,
            ));
        }
        let mut declared = TypeSymbol::Error;
        let mut bound = Vec::with_capacity(declarators.len());
        for (index, declarator) in declarators.iter().enumerate() {
            self.check_local_name_available(declarator);
            let initializer = self.bind_inferred_initializer(declarator);
            if index == 0 {
                declared = initializer
                    .as_ref()
                    .map_or(TypeSymbol::Error, |value| value.ty.clone());
                if crate::conversion::is_by_ref_like(self.model(), &declared) {
                    self.gate_async_ref_local(ty.span);
                }
            }
            self.declare_local(&declarator.name, declared.clone());
            self.note_stack_bound_local(&declarator.name, initializer.as_ref());
            let mut names = declarator
                .initializer
                .as_ref()
                .map(tuple_literal_names)
                .unwrap_or_default();
            if names.is_empty()
                && let Some(value) = &initializer
            {
                names = self.tuple_names_of(value);
            }
            self.record_local_tuple_names(&declarator.name, names);
            bound.push(BoundDeclarator {
                name: declarator.name.clone(),
                initializer,
            });
        }
        BoundStmtKind::Local {
            ty: declared,
            declarators: bound,
        }
    }

    /// Binds the initializer of an implicitly typed local, or reports why its type cannot be
    /// inferred (C# 3.0 spec, 8.5.1).
    ///
    ///
    fn bind_inferred_initializer(&mut self, declarator: &VariableDeclarator) -> Option<BoundExpr> {
        let unusable = || {
            Some(BoundExpr {
                kind: BoundExprKind::Error,
                ty: TypeSymbol::Error,
            })
        };
        let Some(expr) = declarator.initializer.as_ref() else {
            self.report(Diagnostic::new(
                DiagnosticKind::ImplicitlyTypedLocalNotInitialized,
                declarator.span,
            ));
            return None;
        };
        if matches!(&expr.kind, ExprKind::ArrayInitializer(_)) {
            self.report(Diagnostic::new(
                DiagnosticKind::ImplicitlyTypedLocalArrayInitializer,
                declarator.span,
            ));
            return unusable();
        }
        let value = self.bind_initializer_expression(expr);
        if value.ty.is_error() {
            return Some(value);
        }
        let value_name = match &value.ty {
            TypeSymbol::Special(SpecialType::Null) => Some("<null>"),
            ty if ty.is_void() => Some("void"),
            _ => None,
        };
        if let Some(name) = value_name {
            self.report(Diagnostic::new(
                DiagnosticKind::ImplicitlyTypedLocalBadValue { value: name.into() },
                declarator.span,
            ));
            return unusable();
        }
        Some(value)
    }

    /// Binds a local constant declaration `const T x = value;`: each initializer is a constant
    /// expression (ECMA-334 2nd ed 15.5.2, 14.15; 4th ed 15.5.2, 14.16;
    /// C# 3.0 spec, 8.5.2, 7.18; C# 4.0 spec, 8.5.2, 7.19; ECMA-334 5th ed 13.6.3, 12.20;
    /// 6th ed 12.6.3, 11.20; 7th ed 13.6.3, 12.23). Its value is folded at compile time
    /// and bound to the name, which then reads as that constant. A local constant has no storage,
    /// so the declaration emits an empty statement. A non-constant initializer is `CS0133`.
    fn bind_const_local(
        &mut self,
        ty: &TypeRef,
        declarators: &[VariableDeclarator],
    ) -> BoundStmtKind {
        let declared = if self.is_implicitly_typed(ty) {
            self.report(Diagnostic::new(
                DiagnosticKind::ImplicitlyTypedLocalConstant,
                ty.span,
            ));
            TypeSymbol::Error
        } else {
            self.resolve_type_ref(ty)
        };
        for declarator in declarators {
            self.check_local_name_available(declarator);
            let diagnostics_before = self.diagnostics().len();
            let value = declarator.initializer.as_ref().map(|expr| {
                let bound = self.bind_expression(expr);
                self.check_assignable(&bound, &declared, declarator.span);
                self.convert(bound, &declared)
            });
            let folded = match (declarator.initializer.as_ref(), value.as_ref()) {
                (Some(syntax), Some(bound)) => self.required_constant(syntax, bound),
                _ => None,
            };
            let non_null_reference = value
                .as_ref()
                .is_some_and(|value| self.non_null_reference_constant(value, &declared));
            let folded = folded.filter(|_| !non_null_reference);
            let recovered = folded.is_none() && declarator.initializer.is_some();
            match folded {
                Some(folded) => self.declare_const_local(&declarator.name, folded, declared.clone()),
                None if recovered => self.declare_const_local(
                    &declarator.name,
                    crate::declaration::default_value_literal(ty),
                    declared.clone(),
                ),
                None => {
                    self.report(Diagnostic::new(DiagnosticKind::ConstantExpected, declarator.span));
                    self.declare_local(&declarator.name, declared.clone());
                }
            }
            if recovered
                && !self.diagnostics()[diagnostics_before..].iter().any(|diagnostic| {
                    diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
                })
            {
                let span = declarator
                    .initializer
                    .as_ref()
                    .map_or(declarator.span, |expr| expr.span);
                let kind = if non_null_reference {
                    DiagnosticKind::NonNullReferenceConstant {
                        name: declarator.name.clone(),
                        ty: alloc::format!("{declared}").into(),
                    }
                } else {
                    DiagnosticKind::NonConstantFieldInitializer {
                        field: declarator.name.clone(),
                    }
                };
                self.report(Diagnostic::new(kind, span));
            }
        }
        BoundStmtKind::Empty
    }

    /// CS9135: a `case` label that did not fold to a constant of the governing type. The message
    /// NAMES that type (`A constant value of type 'int' is expected`), which is what separates it
    /// from the bare CS0150 a `goto case` draws.
    fn report_non_constant_case(&mut self, governing: &TypeSymbol, span: Span) {
        self.report(Diagnostic::new(
            DiagnosticKind::ConstantOfTypeExpected {
                ty: alloc::format!("{governing}").into(),
            },
            span,
        ));
    }

    /// Binds a Boolean condition (fourth edition 14.17): the value itself when it converts to `bool`, an
    /// `op_Implicit` call when a user conversion reaches one, an `op_True` call when the type
    /// declares one, and a diagnostic otherwise.
    ///
    /// `pub(crate)` because a switch expression's `when` guard is the same question, and a second
    /// implementation of it would be a second place for the `op_True` rule to be forgotten.
    pub(crate) fn bind_condition(&mut self, condition: &Expr) -> BoundExpr {
        let bound = self.bind_expression(condition);
        let boolean = TypeSymbol::Special(SpecialType::Boolean);
        if bound.ty.is_error() || crate::conversion::converts(self.model(), &bound.ty, &boolean) {
            return bound;
        }
        if self
            .user_conversion(&bound.ty, &boolean, "op_Implicit")
            .is_some()
        {
            return self.convert(bound, &boolean);
        }
        if let Some(call) = self.bind_operator_true(&bound) {
            return call;
        }
        self.report_no_implicit_conversion(&bound.ty, &boolean, condition.span);
        bound
    }

    /// A switch whose labels include a PATTERN (C# 7.0) -- `case Bme280 _:`, `case int n when n >
    /// 0:`, `case 1 when ready:`. Every label is a TEST of the governing value, tried in source
    /// order, with `default` taken only when none matches, wherever it is written. The governing
    /// value may have any type, which is the point of the form: it is spilled into an unspeakable
    /// local that each label's test reads, as a switch expression's is, and each section is its
    /// own scope, where its labels' pattern variables live.
    ///
    fn bind_pattern_switch(
        &mut self,
        span: Span,
        expression: &Expr,
        sections: &[SwitchSection],
    ) -> BoundStmtKind {
        let switch_span = expression.span;
        let governing = self.bind_expression(expression);
        if !self.language_version().supports(Feature::PatternCaseLabel)
            && !governing.ty.is_error()
            && !self.is_switch_governing_type(&governing.ty)
        {
            self.report(Diagnostic::new(DiagnosticKind::SwitchGoverningType, switch_span));
        }
        let subject: Box<str> = format!("<switch>{}", span.start).into();
        self.enter_scope_at(span);
        self.declare_local(&subject, governing.ty.clone());
        let subject_expr = Expr::new(
            ExprKind::Name {
                name: subject.clone(),
                verbatim: false,
            },
            switch_span,
        );
        self.enter_switch();
        self.label_scopes.enter(sections.iter().flat_map(|section| &section.statements));
        let mut covered = PatternCoverage::default();
        let mut seen_default = false;
        let mut declared: Vec<(Box<str>, TypeSymbol)> = Vec::new();
        let mut bound_sections = Vec::with_capacity(sections.len());
        for (index, section) in sections.iter().enumerate() {
            self.enter_scope();
            let mut labels = Vec::with_capacity(section.labels.len());
            for label in &section.labels {
                let bound = match label {
                    SwitchLabel::Default => {
                        if seen_default {
                            self.report(Diagnostic::new(
                                DiagnosticKind::DuplicateCaseLabel {
                                    label: Box::from("default"),
                                },
                                section_anchor(section, switch_span),
                            ));
                        }
                        seen_default = true;
                        BoundSwitchLabel::Default
                    }
                    SwitchLabel::Case(value) if crate::bound::is_default_literal(value) => {
                        self.report(Diagnostic::new(DiagnosticKind::DefaultLiteralPattern, value.span));
                        BoundSwitchLabel::Pattern {
                            test: None,
                            guard: None,
                            text: Box::from("case default:"),
                            catch_all: false,
                        }
                    }
                    SwitchLabel::Case(value) => {
                        let pattern = Pattern::Constant(Box::new(value.clone()));
                        self.bind_pattern_label(&subject_expr, &governing.ty, &pattern, None, value.span, &mut covered, &mut declared)
                    }
                    SwitchLabel::Pattern {
                        pattern,
                        guard,
                        span,
                    } => self.bind_pattern_label(
                        &subject_expr,
                        &governing.ty,
                        pattern,
                        guard.as_ref(),
                        *span,
                        &mut covered,
                        &mut declared,
                    ),
                };
                labels.push(bound);
            }
            let statements: Vec<BoundStmt> = section
                .statements
                .iter()
                .map(|statement| self.bind_statement(statement))
                .collect();
            if !statements.is_empty() && crate::flow::switch_section_completes(&statements) {
                let label = labels
                    .last()
                    .map(switch_label_text)
                    .unwrap_or_else(|| Box::from("default:"));
                let kind = if index + 1 == sections.len() {
                    DiagnosticKind::SwitchFallOutFinal { label }
                } else {
                    DiagnosticKind::SwitchFallThrough { label }
                };
                self.report(Diagnostic::new(kind, section_anchor(section, switch_span)));
            }
            self.exit_scope();
            bound_sections.push(BoundSwitchSection { labels, statements });
        }
        self.exit_switch();
        self.exit_scope();
        self.label_scopes.exit();
        BoundStmtKind::Switch {
            expression: governing,
            sections: bound_sections,
            subject: Some(subject),
        }
    }

    /// One label of a pattern switch: its test of the subject, bound as `subject is pattern` so it
    /// is the `is` operator's own test, and its guard in the scope the test declared into.
    #[allow(clippy::too_many_arguments)]
    fn bind_pattern_label(
        &mut self,
        subject: &Expr,
        governing: &TypeSymbol,
        pattern: &Pattern,
        guard: Option<&Expr>,
        span: Span,
        covered: &mut PatternCoverage,
        declared: &mut Vec<(Box<str>, TypeSymbol)>,
    ) -> BoundSwitchLabel {
        let unguarded = guard.is_none();
        let (test, text, coverage) = match pattern {
            Pattern::Discard(_) => (None, Box::from("case var _:"), Coverage::Everything),
            Pattern::Declaration { ty, name, span: at } if self.is_implicitly_typed(ty) => {
                self.declare_expression_variable(name, governing.clone(), *at);
                self.report(Diagnostic::new(
                    DiagnosticKind::FeatureNotInThisBuild {
                        feature: "a var pattern that declares a variable".into(),
                        permitted_by: self.language_version(),
                        instead: Some(
                            "Match everything with 'case var _:' and read the switch's value.".into(),
                        ),
                    },
                    *at,
                ));
                let declares = BoundExpr {
                    kind: BoundExprKind::TypeTest {
                        operation: TypeTestOperation::Is,
                        operand: Box::new(self.bind_expression(subject)),
                        target: TypeSymbol::Error,
                        declares: Some(name.clone()),
                    },
                    ty: TypeSymbol::Special(SpecialType::Boolean),
                };
                (Some(declares), format!("case var {name}:").into(), Coverage::Everything)
            }
            _ => {
                let test = self.bind_expression(&Expr::new(
                    ExprKind::TypeTest {
                        operation: TypeTestOperation::Is,
                        operand: Box::new(subject.clone()),
                        target: pattern.clone(),
                    },
                    span,
                ));
                let coverage = match (&test.kind, pattern) {
                    (BoundExprKind::TypeTest { target, .. }, _) if !target.is_error() => {
                        Coverage::Type(target.clone())
                    }
                    (BoundExprKind::Binary { right, .. }, Pattern::Constant(_))
                        if !right.ty.is_error() =>
                    {
                        Coverage::Constant(right.ty.clone(), self.constant_value(right))
                    }
                    _ => Coverage::Nothing,
                };
                let text: Box<str> = match (pattern, &coverage) {
                    (Pattern::Type(_), Coverage::Type(ty)) => format!("case {ty} _:").into(),
                    (Pattern::Declaration { name, span: at, .. }, Coverage::Type(ty)) => {
                        let ty = ty.clone();
                        self.check_pattern_variable(name, &ty, *at, declared);
                        format!("case {ty} {name}:").into()
                    }
                    (_, Coverage::Constant(_, Some(Literal::Integer { value, .. }))) => {
                        format!("case {value}:").into()
                    }
                    (_, Coverage::Constant(_, Some(Literal::String(units)))) => {
                        format!("case \"{}\":", String::from_utf16_lossy(units)).into()
                    }
                    _ => Box::from("case:"),
                };
                (Some(test), text, coverage)
            }
        };
        let coverage = match coverage {
            Coverage::Type(tested)
                if self.is_value_type(governing) && self.pattern_type_covers(&tested, governing) =>
            {
                Coverage::Everything
            }
            other => other,
        };
        if covered.covers(self, &coverage) {
            self.report(Diagnostic::new(DiagnosticKind::SwitchCaseSubsumed, span));
        }
        let catch_all = unguarded && matches!(coverage, Coverage::Everything);
        if unguarded {
            covered.add(coverage);
        }
        let guard = guard.map(|guard| self.bind_condition(guard));
        BoundSwitchLabel::Pattern {
            test,
            guard,
            text,
            catch_all,
        }
    }

    /// Records a pattern variable's type for the reuse refusal [`Self::bind_pattern_switch`]
    /// describes, and reports one declared again at a different type.
    fn check_pattern_variable(
        &mut self,
        name: &str,
        ty: &TypeSymbol,
        span: Span,
        declared: &mut Vec<(Box<str>, TypeSymbol)>,
    ) {
        match declared.iter().find(|(seen, _)| &**seen == name) {
            Some((_, seen)) if seen != ty => {
                self.report(Diagnostic::new(
                    DiagnosticKind::FeatureNotInThisBuild {
                        feature: "a pattern variable named again at another type in one switch".into(),
                        permitted_by: self.language_version(),
                        instead: Some("Give the variable a different name in each section.".into()),
                    },
                    span,
                ));
            }
            Some(_) => {}
            None => declared.push((name.into(), ty.clone())),
        }
    }

    /// Whether a value of type `tested` always matches a type pattern of type `covering`: the same
    /// type, or one it reaches by a reference or a boxing conversion -- the conversions a run-time
    /// type test performs. A numeric conversion does not count: an `int` is never a `long`.
    pub(crate) fn pattern_type_covers(&self, covering: &TypeSymbol, tested: &TypeSymbol) -> bool {
        if covering == tested {
            return true;
        }
        if self.is_value_type(covering) {
            return false;
        }
        crate::conversion::converts(self.model(), tested, covering)
    }
}

/// What a pattern switch's label MATCHES, for csc's CS8120: every value, the non-null values of a
/// type, one constant, or -- for a null test, or a test that did not bind -- nothing it can tell.
enum Coverage {
    Everything,
    Type(TypeSymbol),
    Constant(TypeSymbol, Option<Literal>),
    Nothing,
}

/// What the UNGUARDED labels of a pattern switch have matched so far: a label they already cover
/// can never run, which csc reports as CS8120.
#[derive(Default)]
struct PatternCoverage {
    everything: bool,
    types: Vec<TypeSymbol>,
    constants: Vec<Literal>,
}

impl PatternCoverage {
    fn covers(&self, binder: &Binder, coverage: &Coverage) -> bool {
        if self.everything {
            return true;
        }
        match coverage {
            Coverage::Everything | Coverage::Nothing => false,
            Coverage::Type(tested) => self
                .types
                .iter()
                .any(|covering| binder.pattern_type_covers(covering, tested)),
            Coverage::Constant(ty, constant) => {
                !matches!(constant, Some(Literal::Null))
                    && (self
                        .types
                        .iter()
                        .any(|covering| binder.pattern_type_covers(covering, ty))
                        || constant.as_ref().is_some_and(|value| self.constants.contains(value)))
            }
        }
    }

    fn add(&mut self, coverage: Coverage) {
        match coverage {
            Coverage::Everything => self.everything = true,
            Coverage::Type(ty) => self.types.push(ty),
            Coverage::Constant(_, Some(value)) => self.constants.push(value),
            Coverage::Constant(_, None) | Coverage::Nothing => {}
        }
    }
}

/// A span to anchor a section-level diagnostic on: its first `case` constant, else
/// its first statement, else the switch's governing expression.
fn section_anchor(section: &SwitchSection, fallback: Span) -> Span {
    section
        .labels
        .iter()
        .find_map(|label| match label {
            SwitchLabel::Case(expr) => Some(expr.span),
            SwitchLabel::Pattern { span, .. } => Some(*span),
            SwitchLabel::Default => None,
        })
        .or_else(|| section.statements.first().map(|statement| statement.span))
        .unwrap_or(fallback)
}

/// Whether a bound expression is one C# allows to stand alone as a statement
/// (15.6): assignment, invocation, object creation, pre/post
/// increment/decrement -- or an `await` expression, which ECMA-334 5th ed 13.7 adds to the
/// list (`await t;` discards the result, exactly as a call statement does). An array creation is
/// not among them, sized or implicitly typed: `new int[3];` is CS0201. `checked`/
/// `unchecked` wrappers and a binding error are admitted conservatively, so an
/// odd-but-legal form is a gap, not a false CS0201.
///
/// **A `Sequence` IS A WRAPPER AND NOT A FORM OF ITS OWN, so the question passes through it to the
/// value.** It appears wherever a lowering had to name an operand more than once, and the source
/// never writes one: a named call that reordered its arguments, a lifted operator, a `?.` chain.
/// Answering `false` for it refused `c[b: 1, a: 43] = 0;` -- an assignment the source wrote
/// correctly -- with a message about what may stand as a statement.
pub(crate) fn is_statement_expression(kind: &BoundExprKind) -> bool {
    if let BoundExprKind::Sequence { value, .. } = kind {
        return is_statement_expression(&value.kind);
    }
    matches!(
        kind,
        BoundExprKind::Assignment { .. }
            | BoundExprKind::Call { .. }
            | BoundExprKind::ObjectCreation { .. }
            | BoundExprKind::Postfix { .. }
            | BoundExprKind::Unary {
                operator: UnaryOperator::PreIncrement | UnaryOperator::PreDecrement,
                ..
            }
            | BoundExprKind::Await { .. }
            | BoundExprKind::Checked(_)
            | BoundExprKind::Unchecked(_)
            | BoundExprKind::Error
    )
}

/// Whether `syntax`, bound as `bound`, may stand where only a statement expression may: as an
/// expression statement, or as the body of a lambda converted to a `void`-returning delegate
/// (14.5.11). An assignment or a postfix step is one however it binds: `_ = b[2]` binds to the
/// value alone, and a postfix step on an indexer ends in the old value it saved.
pub(crate) fn is_statement_expression_as_written(syntax: &Expr, bound: &BoundExprKind) -> bool {
    matches!(syntax.kind, ExprKind::Assignment { .. } | ExprKind::PostfixUnary { .. })
        || is_statement_expression(bound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::TypeTable;
    use lamella_syntax::parser::parse_statement;

    #[test]
    fn scoped_labels_in_sibling_blocks_and_switches_have_distinct_targets() {
        let source = "{ { goto done; done: ; } { goto done; done: ; }
            switch (1) { case 1: goto done; done: break; }
            switch (2) { case 2: goto done; done: break; } }";
        let parsed = parse_statement(source);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let mut binder = Binder::new();
        let body = binder.bind_statement(&parsed.statement);
        assert!(binder.into_diagnostics().is_empty());
        let diagnostics = crate::flow::check_labels(&body);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let mut pending = alloc::vec![&body];
        let mut declarations = alloc::collections::BTreeSet::new();
        let mut targets = alloc::collections::BTreeSet::new();
        while let Some(statement) = pending.pop() {
            match &statement.kind {
                BoundStmtKind::Labeled { label, .. } => { declarations.insert(label.clone()); }
                BoundStmtKind::Goto(label) => { targets.insert(label.clone()); }
                _ => {}
            }
            pending.extend(statement.children());
        }
        assert_eq!(declarations.len(), 4);
        assert_eq!(declarations, targets);
    }

    #[test]
    fn scoped_labels_do_not_make_a_sibling_label_reachable_or_referenced() {
        let source = "{ { goto same; same: ; } { return; same: ; } }";
        let mut binder = Binder::new();
        let body = binder.bind_statement(&parse_statement(source).statement);
        let diagnostics = crate::flow::check_labels(&body);
        assert_eq!(diagnostics.iter().map(Diagnostic::code).collect::<Vec<_>>(), [164]);
        let unreachable = crate::flow::check_unreachable(&body);
        assert_eq!(unreachable.len(), 1, "{unreachable:?}");
        assert_eq!(unreachable[0].span.start as usize, source.rfind("same:").unwrap());
    }

    #[test]
    fn scoped_labels_reject_jumps_into_blocks_and_overlapping_declarations() {
        for source in [
            "{ goto missing; { missing: ; } }",
            "{ { goto missing; } { missing: ; } }",
            "{ switch (1) { case 1: missing: break; } goto missing; }",
        ] {
            let body = Binder::new().bind_statement(&parse_statement(source).statement);
            let diagnostics = crate::flow::check_labels(&body);
            assert!(diagnostics.iter().any(|item| matches!(
                &item.kind, DiagnosticKind::UndefinedLabel { label } if &**label == "missing"
            )), "{source}: {diagnostics:?}");
        }
        for source in [
            "{ same: ; { same: ; } }",
            "{ { same: ; } same: ; }",
            "{ same: same: ; }",
            "{ switch (1) { case 1: same: break; case 2: same: break; } }",
        ] {
            let body = Binder::new().bind_statement(&parse_statement(source).statement);
            let diagnostics = crate::flow::check_labels(&body);
            assert!(diagnostics.iter().any(|item| matches!(
                &item.kind, DiagnosticKind::DuplicateLabel { label } if &**label == "same"
            )), "{source}: {diagnostics:?}");
        }
    }

    #[test]
    fn scoped_labels_keep_ancestor_chains_and_switch_sections_visible_in_every_dialect() {
        for version in LanguageVersion::ALL_SELECTABLE {
            let source = "{ { { goto leave; } leave: ; } { { goto leave; } leave: ; }
                switch (1) { case 1: goto shared; case 2: shared: break; }
                { goto first; first: second: goto second; } }";
            let parsed = parse_statement(source);
            assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
            let mut binder = Binder::new();
            binder.set_language_version(version);
            for _ in 0..2 {
                binder.bind_method(None, "M", TypeSymbol::Special(SpecialType::Void),
                    &[], &[], true, false, &parsed.statement);
            }
            let diagnostics = binder.into_diagnostics();
            assert!(diagnostics.is_empty(), "{version:?}: {diagnostics:?}");
        }
    }

    #[test]
    fn scoped_labels_keep_nested_function_flow_separate() {
        let source = "delegate int F(); class C {
            static int M() { goto done; done: ;
                int Local() { goto done; done: return 1; }
                F f = () => { goto done; done: return 2; };
                return Local() + f(); }
        }";
        let parsed = lamella_syntax::parser::parse_compilation_unit(source);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let diagnostics = crate::bind_compilation_unit_with_dialect(
            &parsed.unit, &[], false, LanguageVersion::CSharp7_3);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[test]
    fn scoped_labels_cannot_be_targeted_from_a_nested_function() {
        for declaration in [
            "int Local() { goto outside; } return Local();",
            "F f = () => { goto outside; }; return f();",
        ] {
            let source = format!("delegate int F(); class C {{ static int M() {{
                goto outside; outside: ; {declaration} }} }}");
            let parsed = lamella_syntax::parser::parse_compilation_unit(&source);
            assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
            let diagnostics = crate::bind_compilation_unit_with_dialect(
                &parsed.unit, &[], false, LanguageVersion::CSharp7_3);
            assert!(diagnostics.iter().any(|item| matches!(
                &item.kind, DiagnosticKind::UndefinedLabel { label } if &**label == "outside"
            )), "{source}: {diagnostics:?}");
        }
    }

    #[test]
    fn scoped_labels_in_a_submission_see_only_their_own_or_ancestor_blocks() {
        let parsed = parse_statement("{ goto outer; outer: ;
            { goto same; same: goto outer; } { goto same; same: ; } }");
        let StmtKind::Block(statements) = parsed.statement.kind else { panic!("block") };
        let mut binder = Binder::new();
        let submission = binder.bind_submission(TypeSymbol::Named(["Session".into()].into()),
            "receiver", &statements, None, BTreeMap::new(), BTreeMap::new());
        let diagnostics = crate::flow::check_labels(&submission.body);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[test]
    fn using_an_incomplete_reference_hierarchy_does_not_claim_a_conversion_error() {
        use crate::symbols::{Model, TypeInfo, TypeKind};

        for version in [
            LanguageVersion::CSharp2,
            LanguageVersion::CSharp7_3,
            LanguageVersion::DEFAULT,
        ] {
            for resource in ["using (value) {}", "using (Resource held = value) {}"] {
                let mut model = Model::new();
                let mut info = TypeInfo::new("", "Resource", TypeKind::Class);
                info.is_external = true;
                info.base = Some(TypeSymbol::Named(["UnavailableBase".into()].into()));
                model.insert(info);
                let mut binder = Binder::with_model(model);
                binder.set_language_version(version);
                binder.enter_scope();
                binder.declare_local("value", TypeSymbol::Named(["Resource".into()].into()));
                binder.bind_statement(&parse_statement(resource).statement);
                let diagnostics = binder.into_diagnostics();
                assert!(
                    !diagnostics
                        .iter()
                        .any(|diagnostic| diagnostic.code() == 1674),
                    "{version:?} {resource}: {diagnostics:?}"
                );
            }
        }
    }

    fn codes(source: &str) -> Vec<u16> {
        codes_at(source, lamella_syntax::version::LanguageVersion::DEFAULT)
    }

    /// [`codes`] with the rung NAMED, for the rows whose subject is a particular dialect.
    ///
    fn codes_at(source: &str, version: lamella_syntax::version::LanguageVersion) -> Vec<u16> {
        let mut binder = Binder::new();
        binder.set_language_version(version);
        binder.enter_scope();
        binder.bind_statement(&parse_statement(source).statement);
        binder
            .into_diagnostics()
            .iter()
            .map(Diagnostic::code)
            .collect()
    }

    #[test]
    fn a_switch_section_whose_endpoint_is_reachable_falls_through() {

        assert_eq!(codes("switch (1) { case 0: if (1 > 0) break; }"), [8070]);
        assert_eq!(codes("switch (1) { case 0: break; }"), []);
        assert_eq!(codes("switch (1) { case 0: { break; } }"), []);
        assert_eq!(codes("switch (1) { case 0: if (1 > 0) break; else break; }"), []);
        assert_eq!(codes("switch (1) { case 0: case 1: break; }"), []);
        assert_eq!(codes("switch (1) { case 0: while (true) { } }"), []);
        assert_eq!(codes("switch (1) { case 0: while (true) { break; } }"), [8070]);
        assert_eq!(codes("switch (1) { case 0: goto case 1; case 1: break; }"), []);
    }

    /// A `try` transfers out of its section when its body and every handler do (8.10). A predicate
    /// with no arm for it reports CS8070 on every shape below, all of which csc compiles.
    ///
    /// **THE `lock` AND `using` ROWS ARE THE POINT, NOT AN EXTRA.** The arm list already NAMED
    /// both constructs, so a reader had every reason to believe they were covered; binding
    /// desugars each of them into a block ending in a `try`, so the node that arrives is a `Try`
    /// and the arm bearing their names is reached by nothing. Naming a construct is not covering
    /// it, and only a row can tell the two apart.
    #[test]
    fn a_try_transfers_out_of_its_section_when_its_body_does() {
        assert_eq!(codes("switch (1) { case 0: try { break; } finally { } }"), []);
        assert_eq!(
            codes("switch (1) { case 0: try { break; } catch { break; } }"),
            []
        );
        assert_eq!(codes("switch (1) { case 0: lock (this) { break; } }"), []);
        assert_eq!(
            codes("switch (1) { case 0: try { break; } catch { } }"),
            [8070]
        );
        assert_eq!(codes("switch (1) { case 0: try { } finally { } }"), [8070]);
        assert_eq!(
            codes("switch (1) { case 0: try { } finally { while (true) { break; } } }"),
            [8070]
        );
    }

    /// `@var` is the identifier `var` (9.4.2), so it is an ordinary type name in every position --
    /// including the one where the keyword would otherwise take over. With no type of that name
    /// declared it is CS0246, csc's answer, and NOT the CS0825 the resolver reserves for the
    /// contextual keyword: that message is a claim about a keyword this spelling deliberately is
    /// not. Until the parser recorded the prefix, the same source INFERRED a type and compiled.
    #[test]
    fn a_verbatim_var_is_an_ordinary_type_name() {
        let iso1 = lamella_syntax::version::LanguageVersion::CSharp1;
        assert_eq!(codes_at("@var v = 42;", iso1), [246]);
        assert_eq!(codes_at("var v = 42;", iso1), [8022]);
    }

    #[test]
    fn well_typed_locals_and_conditions_are_clean() {
        assert_eq!(codes("int x = 1;"), []);
        assert_eq!(codes("long n = 1;"), []);
        assert_eq!(codes("while (true) ;"), []);
        assert_eq!(codes("{ int x = 1; int y = x + 2; }"), []);
    }

    #[test]
    fn switch_on_bool_is_gated_as_a_post_1_0_feature() {
        let iso1 = lamella_syntax::version::LanguageVersion::CSharp1;
        assert_eq!(
            codes_at("{ bool b = true; switch (b) { case true: break; } }", iso1),
            [8022]
        );
        assert_eq!(codes_at("{ int n = 1; switch (n) { case 1: break; } }", iso1), []);
    }

    #[test]
    fn a_widening_initializer_gets_a_conversion_node() {
        use crate::bound::{BoundExprKind, ConversionKind};

        let mut binder = Binder::new();
        binder.enter_scope();
        let stmt = binder.bind_statement(&parse_statement("long x = 1;").statement);
        let BoundStmtKind::Local { declarators, .. } = &stmt.kind else {
            panic!("expected a local declaration");
        };
        let init = declarators[0].initializer.as_ref().expect("initializer");
        assert_eq!(init.ty, TypeSymbol::Special(SpecialType::Int64));
        assert!(matches!(
            init.kind,
            BoundExprKind::Conversion {
                conversion: ConversionKind::ImplicitNumeric,
                ..
            }
        ));

        let mut binder = Binder::new();
        binder.enter_scope();
        let stmt = binder.bind_statement(&parse_statement("int y = 1;").statement);
        let BoundStmtKind::Local { declarators, .. } = &stmt.kind else {
            panic!("expected a local declaration");
        };
        let init = declarators[0].initializer.as_ref().expect("initializer");
        assert!(matches!(init.kind, BoundExprKind::Literal(_)));
    }

    #[test]
    fn bad_initializer_conversion_is_cs0029() {
        assert_eq!(codes("int x = true;"), [29]);
        assert_eq!(codes("bool b = 1;"), [29]);
    }

    #[test]
    fn a_non_bool_condition_is_cs0029() {
        assert_eq!(codes("if (1) ;"), [29]);
        assert_eq!(codes("while (\"x\") ;"), [29]);
    }

    #[test]
    fn a_local_goes_out_of_scope_after_its_block() {
        assert_eq!(codes("{ { int x = 1; } int y = x + 0; }"), [103]);
    }

    #[test]
    fn switch_try_using_lock_bind_their_parts() {
        assert_eq!(
            codes("switch (1) { case 1: int a = 2; break; default: break; }"),
            []
        );
        assert_eq!(codes("try { } catch { }"), []);
        assert_eq!(codes("{ int x = true; }"), [29]);
        assert_eq!(codes("{ int n = 1; lock (n) { int m = n; } }"), [185]);
        assert_eq!(codes("using (int r = 5) { int s = r; }"), [1674]);
        assert_eq!(codes("checked { int v = 1; }"), []);
        assert_eq!(codes("done: ;"), []);
    }

    #[test]
    fn bound_statements_retain_their_source_span() {
        let parsed = parse_statement("int x = 1;");
        let mut binder = Binder::new();
        binder.enter_scope();
        let bound = binder.bind_statement(&parsed.statement);
        assert_eq!(bound.span, parsed.statement.span);
    }

    #[test]
    fn loops_and_jumps_check_conditions_and_scope() {
        assert_eq!(codes("for (int i = 0; i < 10; i = i + 1) ;"), []);
        assert_eq!(codes("for (int i = 0; i; i = i + 1) ;"), [29]);
        assert_eq!(codes("do ; while (1);"), [29]);
        assert_eq!(codes("while (true) break;"), []);
        assert_eq!(codes("throw;"), [156]);
        assert_eq!(
            codes("for (int i = 0; i < 3; i = i + 1) { int j = i; }"),
            []
        );
    }

    #[test]
    fn local_declaration_types_resolve_against_the_world() {
        let mut world = TypeTable::new();
        world.insert("", "Widget");
        let mut binder = Binder::with_world(world);
        binder.enter_scope();
        binder.bind_statement(&parse_statement("Widget w;").statement);
        assert!(binder.diagnostics().is_empty());
        binder.bind_statement(&parse_statement("Gadget g;").statement);
        assert_eq!(
            binder
                .diagnostics()
                .iter()
                .map(Diagnostic::code)
                .collect::<Vec<_>>(),
            [246]
        );
    }

    #[test]
    fn own_initializer_assignments_bind_the_declared_local() {
        for version in [LanguageVersion::CSharp1, LanguageVersion::DEFAULT] {
            for source in [
                "{ int value = (value = 17); value = value + 1; }",
                "{ int first = (first = 3), second = (second = first + 4); first = second; }",
                "{ int value = (value = 3) + value; value = value + 1; }",
                "for (int value = (value = 2); value < 4; value++) { }",
            ] {
                let mut binder = Binder::new();
                binder.set_language_version(version);
                binder.enter_scope();
                let bound = binder.bind_statement(&parse_statement(source).statement);
                assert!(binder.diagnostics().is_empty(), "{source}: {:?}", binder.diagnostics());
                let flow = crate::flow::check_definite_assignment(&bound, &[], &[], binder.model(), &[]);
                assert!(flow.is_empty(), "{source}: {flow:?}");
            }
        }
    }

    #[test]
    fn own_initializer_reads_require_definite_assignment() {
        for version in [LanguageVersion::CSharp1, LanguageVersion::DEFAULT] {
            for source in ["{ int value = value; }", "{ int value = (value = value + 1); }"] {
                let mut binder = Binder::new();
                binder.set_language_version(version);
                binder.enter_scope();
                let bound = binder.bind_statement(&parse_statement(source).statement);
                assert!(binder.diagnostics().is_empty(), "{source}: {:?}", binder.diagnostics());
                let flow = crate::flow::check_definite_assignment(&bound, &[], &[], binder.model(), &[]);
                assert_eq!(flow.iter().map(Diagnostic::code).collect::<Vec<_>>(), [165], "{source}");
            }
        }
    }
}
