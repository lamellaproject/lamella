//! DECONSTRUCTION (C# 7.0): `(a, b) = t`, `(int a, int b) = t`, `var (a, b) = t`, and the
//! `foreach (var (a, b) in ...)` that declares its iteration variables the same way.

use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use lamella_syntax::ast::{
    Argument, AssignmentOperator, DeconstructionTarget, Expr, ExprKind, Identifier, Literal, RefPosition, Stmt,
    StmtKind, TupleElementExpr, TypeRef, TypeRefKind, VariableDeclarator,
};
use lamella_syntax::span::Span;
use lamella_syntax::version::{Feature, LanguageVersion};

use crate::bound::{error_expr, tuple_arity, without_parentheses, Binder, BoundExpr, BoundExprKind};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::flow::collect_uses;
use crate::special::SpecialType;
use crate::statement::{BoundDeclarator, BoundStmt, BoundStmtKind};
use crate::symbols::TypeKind;
use crate::types::TypeSymbol;

mod result;
mod self_assignment;
mod source_names;

/// A positional pattern gets each output type from the selected method
/// (C# 8.0 proposal, Recursive Pattern Matching, Positional Pattern).
/// Use a spelling that no source type or alias can capture.
pub(crate) const INFERRED_PATTERN_OUTPUT: &str = "<pattern-output>";

/// A synthesized local's name. `<` and `>` are not identifier characters, so one of these can
/// never collide with a name the source could write -- the same shape the null-conditional
/// access's `<cond>` holder uses, and named after the same thing it holds.
fn holder_name(span: Span, suffix: &str) -> Box<str> {
    alloc::format!("<deconstruct>{}{suffix}", span.start).into()
}

/// A syntax reference to a local by name, for what reads a synthesized one.
fn name_expr(name: &str, span: Span) -> Expr {
    Expr::new(
        ExprKind::Name {
            name: name.into(),
            verbatim: false,
        },
        span,
    )
}

/// One of the statements that a deconstruction lowers to, for the part of it written at `at`.
///
/// The statement has that position and no length. Definite assignment reports an error there, and the debugger sees
/// one step for the whole deconstruction, because a statement without a length has no sequence point of its own.
fn piece(kind: BoundStmtKind, at: Span) -> BoundStmt {
    BoundStmt { kind, span: Span::empty_at(at.start) }
}

/// What a deconstruction assigns to, once everything that its targets evaluate has been bound.
pub(crate) enum Destination {
    /// A discard. Its element is evaluated and not kept; `int _` converts it first.
    Discard {
        /// The written type, or `None` where the discard takes the type of its element.
        ty: Option<TypeSymbol>,
        span: Span,
    },
    /// The binder reserves this name while binding the source and declares the local at its store.
    Declared {
        /// The written type, or `None` for `var`.
        ty: Option<TypeRef>,
        name: Box<str>,
        name_span: Span,
        span: Span,
    },
    /// A variable, a property or an indexer.
    Existing {
        target: BoundExpr,
        span: Span,
        /// Whether the deconstruction declares it. It is then in scope while the value is bound, and unassigned.
        is_new: bool,
    },
    /// A target that cannot be assigned, which has its own error. What it names counts as used all the same.
    Refused {
        target: BoundExpr,
        /// The type it has in spite of that, to which its element must convert, or the error type when it has none.
        ty: TypeSymbol,
        span: Span,
    },
    /// A list of targets inside the list.
    Nested { targets: Vec<Destination>, span: Span },
}

/// An element of a tuple expression, bound for the target that takes it, with the expression it was written as.
enum Element<'a> {
    /// A value, converted to the type of its target when the target has one.
    Value(BoundExpr, &'a Expr),
    /// A value that a nested list of targets takes apart.
    TakenApart(BoundExpr, &'a Expr),
    /// A tuple expression that a nested list of targets takes element by element.
    Tuple(Vec<Element<'a>>),
}

/// What binding the elements of a tuple expression finds out besides their values.
#[derive(Default)]
struct ElementBinding {
    /// Whether an element has no type that its target could take. No type is inferred for any target then.
    fails: bool,
    /// The errors of the conversions to the targets' types. Nothing converts where the types are not all known.
    conversions: Vec<Diagnostic>,
    /// A tuple has a type of its own only when every element has one
    /// (ECMA-334 7th ed 12.8.6, Tuple expressions). Keep errors about
    /// the original type arguments separate from conversion errors.
    untyped: bool,
    static_arguments: Vec<Diagnostic>,
    names: source_names::SourceNames,
}

/// What an element's value can meet between its evaluation and its assignment.
#[derive(Default)]
struct ElementFacts {
    /// Every local that an element reads or writes.
    names: BTreeSet<Box<str>>,
    /// How many of the elements that are still to come run code, which can change a local.
    code_ahead: usize,
    /// Whether a value is taken apart after every element has been evaluated, which runs code too.
    takes_apart: bool,
}

/// The stages in which a value, or a part of one, is computed before the first assignment.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// With the elements of the tuple expression, in the order they are written.
    Elements,
    /// After the elements, with the values that are taken apart.
    TakenApart,
    /// After those, with the conversions of their parts.
    Converted,
}

/// The statements that a deconstruction lowers to.
///
/// A deconstructing assignment evaluates its targets, then its value with every conversion, and assigns last, each from
/// left to right (ECMA-334 7th ed 12.21.2, Simple assignment). So `(a[i], i) = (i, a[i])` uses the old `i` throughout,
/// and an exception in the value leaves every target as it was.
struct Steps<'a> {
    /// Where the deconstruction is written. The position names its synthesized locals.
    span: Span,
    /// Where its value is written, which is where an error of a `Deconstruct` is reported.
    value_span: Span,
    /// How many of those it has made.
    made: usize,
    /// What the targets evaluate, and then the elements of a tuple expression, each with its conversion.
    elements: Vec<BoundStmt>,
    /// The values that are taken apart, and the calls of `Deconstruct`.
    taken_apart: Vec<BoundStmt>,
    /// The conversions of the parts.
    converted: Vec<BoundStmt>,
    /// The assignments.
    stores: Vec<BoundStmt>,
    /// The locals that the assignments change by name.
    assigned: BTreeSet<Box<str>>,
    /// Whether an assignment can change a local that it does not name: a setter runs code, and a pointer or a
    /// reference can point at a local.
    changes_unnamed_locals: bool,
    /// When the caller needs a result, each leaf contributes its converted value.
    leaves: Option<&'a mut Vec<BoundExpr>>,
}

impl Steps<'_> {
    fn new(span: Span, value_span: Span) -> Self {
        Steps {
            span,
            value_span,
            made: 0,
            elements: Vec::new(),
            taken_apart: Vec::new(),
            converted: Vec::new(),
            stores: Vec::new(),
            assigned: BTreeSet::new(),
            changes_unnamed_locals: false,
            leaves: None,
        }
    }

    /// The name of another local of this deconstruction, which no source can write.
    fn next_name(&mut self) -> Box<str> {
        let name = holder_name(self.span, &alloc::format!("$t{}", self.made));
        self.made += 1;
        name
    }

    fn at(&mut self, stage: Stage) -> &mut Vec<BoundStmt> {
        match stage {
            Stage::Elements => &mut self.elements,
            Stage::TakenApart => &mut self.taken_apart,
            Stage::Converted => &mut self.converted,
        }
    }

    /// Moves what the later stages hold past the given lengths to the end of the first one.
    fn bring_forward(&mut self, taken_apart: usize, converted: usize) {
        let taken = self.taken_apart.split_off(taken_apart);
        let conversions = self.converted.split_off(converted);
        self.elements.extend(taken);
        self.elements.extend(conversions);
    }

    fn into_statements(self) -> impl Iterator<Item = BoundStmt> {
        self.elements.into_iter().chain(self.taken_apart).chain(self.converted).chain(self.stores)
    }
}

/// The elements of `value` when it is a tuple expression of `count` elements. It deconstructs to itself, so each element
/// is assigned to its own target and no tuple is made (ECMA-334 7th ed 12.7, Deconstruction).
fn tuple_elements(value: &Expr, count: usize) -> Option<&[TupleElementExpr]> {
    match &without_parentheses(value).kind {
        ExprKind::Tuple { elements } if elements.len() == count => Some(elements),
        _ => None,
    }
}

/// Whether `written` is an expression that can only take its type from its target.
fn has_no_type(written: &Expr) -> bool {
    matches!(
        &without_parentheses(written).kind,
        ExprKind::Lambda { .. }
            | ExprKind::AnonymousMethod { .. }
            | ExprKind::Literal(Literal::Null)
            | ExprKind::DefaultValue(None)
            | ExprKind::ObjectCreation { target: None, .. }
    )
}

/// The statement that stores `value` into `target`, which is written at `at`.
fn store(target: BoundExpr, value: BoundExpr, at: Span) -> BoundStmt {
    piece(
        BoundStmtKind::Expression(BoundExpr {
            ty: target.ty.clone(),
            kind: BoundExprKind::Assignment {
                operator: AssignmentOperator::Assign,
                target: Box::new(target),
                value: Box::new(value),
                checked: false,
            },
        }),
        at,
    )
}

/// Puts `held`, the locals that hold the operands of a sequence, where `expr` names the operands. An operand that is the
/// address of a variable is held by a `ref` local, which reads the variable itself.
fn name_held_operands(expr: &mut BoundExpr, held: &[BoundExpr]) {
    let replacement = match &mut expr.kind {
        BoundExprKind::Temp(index) => held.get(*index as usize),
        BoundExprKind::Dereference { operand } => match operand.kind {
            BoundExprKind::Temp(index) => held.get(index as usize),
            _ => return name_held_operands(operand, held),
        },
        BoundExprKind::Conversion { operand, .. } | BoundExprKind::Cast { operand, .. } => {
            return name_held_operands(operand, held);
        }
        BoundExprKind::FieldAccess { receiver, .. } => return name_held_operands(receiver, held),
        BoundExprKind::IndexerAccess { receiver, indices, .. } => {
            name_held_operands(receiver, held);
            return indices.iter_mut().for_each(|index| name_held_operands(index, held));
        }
        _ => None,
    };
    if let Some(local) = replacement {
        *expr = local.clone();
    }
}

impl Binder {
    /// Bind a deconstruction statement without constructing a tuple for the unused result.
    /// Return `None` for any other expression.
    pub(crate) fn bind_deconstruction_statement(&mut self, expr: &Expr) -> Option<BoundStmtKind> {
        let ExprKind::Deconstruction { targets, value, .. } = &expr.kind else {
            return None;
        };
        let mut statements = Vec::new();
        self.lower_deconstruction(targets, value, expr.span, &mut statements, None);
        if is_foreach_iteration(value) {
            self.mark_iteration_variables(targets);
        }
        Some(BoundStmtKind::Block(statements))
    }

    /// Whether `expr`, the whole of a statement that is written at `statement`, is a deconstruction that a member has for
    /// its expression body. The parser gives the statement that it makes of such a body the expression's own span, where
    /// a written statement ends after its semicolon.
    pub(crate) fn is_deconstruction_body(statement: Span, expr: &Expr) -> bool {
        matches!(&expr.kind, ExprKind::Deconstruction { value, .. } if !is_foreach_iteration(value))
            && statement == expr.span
    }

    /// Check the targets before discarding the result in a `for` iterator, a lambda
    /// that returns nothing or a member's expression body.
    pub(crate) fn bind_unused_deconstruction(&mut self, expr: &Expr) -> Option<BoundStmtKind> {
        let ExprKind::Deconstruction { var_span, targets, .. } = &expr.kind else {
            return None;
        };
        if let Some(at) = self.forbidden_declaration(targets, *var_span) {
            self.report(Diagnostic::new(DiagnosticKind::DeclarationNotPermitted, at));
            return Some(BoundStmtKind::Expression(error_expr()));
        }
        self.bind_deconstruction_statement(expr)
    }

    /// The variables that a deconstructing `foreach` declares are its iteration variables, so they are
    /// read-only as the one of any `foreach` is (ECMA-334 7th ed 13.9.5, The foreach statement).
    fn mark_iteration_variables(&mut self, targets: &[DeconstructionTarget]) {
        for target in targets {
            match target {
                DeconstructionTarget::Declaration { name, .. } => {
                    self.mark_read_only(name, "foreach iteration variable");
                }
                DeconstructionTarget::Nested { targets, .. } => self.mark_iteration_variables(targets),
                DeconstructionTarget::Expression(_) | DeconstructionTarget::Discard { .. } => {}
            }
        }
    }

    /// Binds a deconstruction whose result is used, as in `M((a, b) = t)`.
    pub(crate) fn bind_deconstruction_value(
        &mut self,
        var_span: Option<Span>,
        targets: &[DeconstructionTarget],
        value: &Expr,
        span: Span,
    ) -> BoundExpr {
        self.bind_assignment_result(var_span, targets, value, span)
    }

    /// Keeps each assignment visible to flow analysis, including assignments that recover
    /// the destination variables after an invalid deconstruction.
    fn deconstruction_sequence(statements: Vec<BoundStmt>, result: BoundExpr) -> BoundExpr {
        let mut spilled = Vec::with_capacity(statements.len());
        for statement in statements {
            match statement.kind {
                BoundStmtKind::Expression(expr) => spilled.push(expr),
                BoundStmtKind::Local { ty, declarators } => {
                    for declarator in declarators {
                        let Some(initializer) = declarator.initializer else {
                            continue;
                        };
                        spilled.push(BoundExpr {
                            ty: ty.clone(),
                            kind: BoundExprKind::Assignment {
                                operator: AssignmentOperator::Assign,
                                target: Box::new(BoundExpr {
                                    ty: ty.clone(),
                                    kind: BoundExprKind::Local(declarator.name),
                                }),
                                value: Box::new(initializer),
                                checked: false,
                            },
                        });
                    }
                }
                BoundStmtKind::Block(_) | _ => {}
            }
        }
        BoundExpr {
            ty: result.ty.clone(),
            kind: BoundExprKind::Sequence {
                spilled,
                value: Box::new(result),
            },
        }
    }

    /// Lowers the whole construct into `statements` and returns the type of each assignment, or `None` when the value
    /// could not be taken apart.
    ///
    /// **THE RUNG GATE IS NOT HERE.** It is the parser's, raised after the `=` has committed the
    /// reading -- see [`Parser::try_parse_deconstruction`]. It was here first, and it never fired:
    /// a syntax error BLOCKS BINDING, and below C# 7.0 the tuple literal on the right raises one
    /// before this function is reached, so every rung row reported the literal's gate and not the
    /// target list's.
    fn lower_deconstruction(
        &mut self,
        targets: &[DeconstructionTarget],
        value: &Expr,
        span: Span,
        statements: &mut Vec<BoundStmt>,
        leaves: Option<&mut Vec<BoundExpr>>,
    ) -> Option<Vec<TypeSymbol>> {
        // Only statements and initializers need this version check. The expression
        // and foreach binders check their own targets before lowering. Name lookup
        // tells us whether a bare underscore names a variable.
        let from_loop = is_foreach_iteration(value);
        if leaves.is_none() && !from_loop && self.mixes_declarations_and_assignments(targets) {
            self.gate_feature(Feature::MixedDeconstruction, Span::empty_at(span.start));
        }
        // Declare typed locals early when flow analysis needs to see their
        // assignments in the source. A foreach supplies a synthetic source.
        let declare_first = self.language_version() >= LanguageVersion::CSharp8 && !from_loop;
        let value = without_parentheses(value);
        let mut steps = Steps::new(span, value.span);
        steps.leaves = leaves;
        let destinations = self.evaluate_targets(targets, declare_first, &mut steps);
        self.push_declarations(&destinations, value.span);
        let types = if let Some(written) = tuple_elements(value, destinations.len()) {
            self.report_tuple_element_names(written);
            let mut binding = self.source_binding(written);
            let elements = self.bind_elements(&destinations, written, &mut binding);
            self.warn_self_assignments(targets, &destinations, &elements, &steps);
            let types = if binding.fails {
                self.recover_targets(destinations, 0, &mut steps);
                None
            } else {
                binding.conversions.into_iter().for_each(|error| self.report(error));
                let mut facts = ElementFacts::default();
                self.survey(&elements, &mut facts);
                Some(self.assign_elements(destinations, elements, &mut facts, &mut steps))
            };
            self.check_source_names(value, written, types, binding.names)
        } else if let Some(bound) = self.bind_value_to_take_apart(value) {
            self.assign_parts(destinations, bound, holder_name(span, ""), value.span, Stage::Elements, &mut steps)
        } else {
            self.recover_targets(destinations, 0, &mut steps);
            None
        };
        self.pop_declarations();
        statements.extend(steps.into_statements());
        types
    }

    /// Binds each target and evaluates, from left to right, what it names before its last member or element: in `q.A`
    /// the object, in `a[i]` the array and the index. A variable with a written type is declared here when
    /// `declare_first` says that the value may name it.
    fn evaluate_targets(
        &mut self,
        targets: &[DeconstructionTarget],
        declare_first: bool,
        steps: &mut Steps,
    ) -> Vec<Destination> {
        targets.iter().map(|target| self.evaluate_target(target, declare_first, steps)).collect()
    }

    fn evaluate_target(
        &mut self,
        target: &DeconstructionTarget,
        declare_first: bool,
        steps: &mut Steps,
    ) -> Destination {
        match target {
            DeconstructionTarget::Discard { ty, span } => Destination::Discard {
                ty: ty.as_ref().map(|ty| {
                    let declared = self.resolve_type_ref(ty);
                    self.check_static_local(ty, &declared);
                    declared
                }),
                span: *span,
            },
            DeconstructionTarget::Declaration { ty, name, name_span, span } => {
                let inferred = inferred_type_ref(*span);
                let ty = match ty {
                    Some(ty) => Some(ty.clone()),
                    None => (!self.is_implicitly_typed(&inferred)).then_some(inferred),
                };
                match ty {
                    Some(ty) if declare_first => Destination::Existing {
                        target: self.declare_typed(&ty, name, *name_span, steps),
                        span: *span,
                        is_new: true,
                    },
                    ty => Destination::Declared { ty, name: name.clone(), name_span: *name_span, span: *span },
                }
            }
            DeconstructionTarget::Expression(expr) if self.names_a_discard(expr) => {
                Destination::Discard { ty: None, span: expr.span }
            }
            DeconstructionTarget::Expression(expr) => match self.bind_assignment_place(expr) {
                Ok((operands, place)) => Destination::Existing {
                    target: self.hold_target(place, operands, expr.span, steps),
                    span: expr.span,
                    is_new: false,
                },
                Err(target) => Destination::Refused { target, ty: self.speculative_type(expr), span: expr.span },
            },
            DeconstructionTarget::Nested { targets, span } => Destination::Nested {
                targets: self.evaluate_targets(targets, declare_first, steps),
                span: *span,
            },
        }
    }

    /// Declares `name` with the type `ty` and no value, and returns the variable.
    fn declare_typed(&mut self, ty: &TypeRef, name: &str, name_span: Span, steps: &mut Steps) -> BoundExpr {
        let declaration = Stmt::new(
            StmtKind::LocalDeclaration {
                ty: ty.clone(),
                declarators: alloc::vec![VariableDeclarator {
                    name: name.into(),
                    name_span,
                    initializer: None,
                    span: name_span,
                }],
                is_const: false,
            },
            name_span,
        );
        let kind = self.bind_statement(&declaration).kind;
        steps.elements.push(piece(kind, name_span));
        steps.assigned.insert(name.into());
        self.exempt_local_from_unused(name);
        BoundExpr { ty: self.lookup_local_type(name), kind: BoundExprKind::Local(name.into()) }
    }

    /// Declares `name`, a `var` variable, with the type of `value`. `target` is the whole target, with its `var` if it has
    /// one of its own. `written` is the expression that `value` was bound from, when the source has one, and can name the
    /// elements of a tuple.
    fn declare_inferred(&mut self, name: &str, name_span: Span, target: Span, written: Option<&Expr>, value: &BoundExpr) {
        self.check_variable_name_available(name, name_span);
        self.declare_local(name, value.ty.clone());
        self.gate_async_ref_struct(&value.ty, target);
        self.record_unavailable_tuple_names(name, written, Some(value));
        self.exempt_local_from_unused(name);
    }

    /// Holds what `target` evaluates before the assignment, so that the assignment reaches the place that the source
    /// named here, whatever the value and the assignments before it change. `operands` are those of the sequence that an
    /// indexer's arguments make when they are not written in the order of its parameters.
    ///
    /// An array element is held by its address, and a member of a struct by the struct's. An element whose store checks the
    /// value against the type of the array (ECMA-334 7th ed 17.6, Array covariance) is held as the array and the index,
    /// because its address can be taken only when the array has exactly the element type that the source names.
    fn hold_target(
        &mut self,
        mut target: BoundExpr,
        operands: Vec<BoundExpr>,
        at: Span,
        steps: &mut Steps,
    ) -> BoundExpr {
        if !operands.is_empty() {
            // The first of them can be the struct that has the indexer, and the others are its arguments.
            let has_receiver = matches!(&target.kind, BoundExprKind::IndexerAccess { receiver, .. }
                if Self::saved_indexer_receiver(receiver, &operands).is_some());
            let held: Vec<BoundExpr> = operands
                .into_iter()
                .enumerate()
                .map(|(index, operand)| match operand.kind {
                    BoundExprKind::Ref { operand, .. } if has_receiver && index == 0 => {
                        self.hold_receiver(*operand, at, steps)
                    }
                    BoundExprKind::Ref { operand, .. } => self.hold_address(*operand, at, steps),
                    _ => self.hold(operand, at, Stage::Elements, steps),
                })
                .collect();
            name_held_operands(&mut target, &held);
        }
        if let Some(name) = self.variable_of(&target) {
            self.exempt_local_from_unused(&name);
            steps.changes_unnamed_locals |= self.names_by_reference(&name);
            steps.assigned.insert(name);
        }
        let BoundExpr { kind, ty } = target;
        let kind = match kind {
            BoundExprKind::FieldAccess { receiver, name, field } => {
                if let Some(field) = &field {
                    self.record_field_write_error(&field.declaring_type, &field.name);
                }
                let is_static = field.as_ref().is_some_and(|field| field.is_static);
                let receiver = if is_static { receiver } else { Box::new(self.hold_receiver(*receiver, at, steps)) };
                BoundExprKind::FieldAccess { receiver, name, field }
            }
            BoundExprKind::PropertyAccess {
                receiver,
                declaring_type,
                setter_declaring_type,
                getter_instantiation,
                setter_instantiation,
                name,
            } => {
                steps.changes_unnamed_locals = true;
                BoundExprKind::PropertyAccess {
                    receiver: Box::new(self.hold_receiver(*receiver, at, steps)),
                    declaring_type,
                    setter_declaring_type,
                    getter_instantiation,
                    setter_instantiation,
                    name,
                }
            }
            BoundExprKind::IndexerAccess { receiver, indices, setter } => {
                steps.changes_unnamed_locals = true;
                BoundExprKind::IndexerAccess {
                    receiver: Box::new(self.hold_receiver(*receiver, at, steps)),
                    indices: self.hold_indices(indices, at, steps),
                    setter,
                }
            }
            BoundExprKind::ElementAccess { receiver, indices }
                if matches!(&receiver.ty, TypeSymbol::Array { element, .. } if !self.stores_unchecked(element)) =>
            {
                BoundExprKind::ElementAccess {
                    receiver: Box::new(self.hold(*receiver, at, Stage::Elements, steps)),
                    indices: self.hold_indices(indices, at, steps),
                }
            }
            kind @ (BoundExprKind::ElementAccess { .. } | BoundExprKind::Dereference { .. }) => {
                return self.hold_address(BoundExpr { kind, ty }, at, steps);
            }
            // A variable, or `this` in a struct: a place that nothing can move.
            kind => kind,
        };
        BoundExpr { kind, ty }
    }

    /// Holds the object that has the member to assign: an instance of a class by its reference, and a struct by its
    /// address, because the assignment changes the variable and not a copy of it. A struct that is a value or a
    /// read-only variable has only `readonly` accessors to assign through (C# 8.0 proposal, Readonly Instance Members,
    /// Design), and they work on a copy that is taken here, before the value can change the variable.
    fn hold_receiver(&mut self, receiver: BoundExpr, at: Span, steps: &mut Steps) -> BoundExpr {
        if matches!(
            receiver.kind,
            BoundExprKind::This
                | BoundExprKind::Base
                | BoundExprKind::BaseOf(_)
                | BoundExprKind::TypeReference(_)
                | BoundExprKind::NamespaceReference(_)
        ) {
            return receiver;
        }
        if !self.can_be_value_type(&receiver.ty) {
            return self.hold(receiver, at, Stage::Elements, steps);
        }
        // The address of a read-only variable can be saved in the receiver already, for a `readonly` setter.
        let receiver = match &receiver.kind {
            BoundExprKind::Dereference { .. } => Self::readonly_getter_receiver(&receiver).clone(),
            _ => receiver,
        };
        let writable = self.names_writable_storage(&receiver) && !self.readonly_call_storage(&receiver);
        if writable && self.is_fixed_place(&receiver) || matches!(receiver.kind, BoundExprKind::RefValue { .. }) {
            return receiver;
        }
        let returned = self.in_async_function()
            && matches!(self.value_field_root(&receiver), Some((BoundExpr { kind: BoundExprKind::Dereference { .. }, .. }, _)));
        if !writable && !returned {
            return self.hold(receiver, at, Stage::Elements, steps);
        }
        self.hold_address(receiver, at, steps)
    }

    fn hold_indices(&mut self, indices: Vec<BoundExpr>, at: Span, steps: &mut Steps) -> Vec<BoundExpr> {
        indices.into_iter().map(|index| self.hold(index, at, Stage::Elements, steps)).collect()
    }

    /// Computes `value` now, into a local, and returns the local. A constant is the same at any time and stays as it is.
    fn hold(&mut self, value: BoundExpr, at: Span, stage: Stage, steps: &mut Steps) -> BoundExpr {
        if self.is_constant(&value) {
            return value;
        }
        let name = steps.next_name();
        let ty = value.ty.clone();
        self.spill(name.clone(), ty.clone(), value, at, steps.at(stage));
        BoundExpr { ty, kind: BoundExprKind::Local(name) }
    }

    /// Computes the address of the variable `place` now, into a `ref` local, and returns that local, which reads and
    /// writes the variable.
    fn hold_address(&mut self, place: BoundExpr, at: Span, steps: &mut Steps) -> BoundExpr {
        steps.changes_unnamed_locals |= can_point_at_a_local(&place);
        // An async function keeps its locals in fields, and no field holds a reference. A type parameter can stand for a
        // class, whose array elements are held as the array and the index too.
        if self.in_async_function() || self.is_bare_type_parameter(&place.ty) {
            return self.hold_parts(place, at, steps);
        }
        let name = steps.next_name();
        let ty = place.ty.clone();
        let address = BoundExpr {
            ty: ty.clone(),
            kind: BoundExprKind::Ref { out: false, operand: Box::new(place) },
        };
        steps.elements.push(piece(
            BoundStmtKind::Local {
                ty: TypeSymbol::ByRef(Box::new(ty.clone())),
                declarators: alloc::vec![BoundDeclarator {
                    name: name.clone(),
                    name_span: at,
                    initializer: Some(address),
                }],
            },
            at,
        ));
        self.declare_local(&name, ty.clone());
        self.declare_ref_local(&name, false, false);
        self.exempt_local_from_unused(&name);
        BoundExpr { ty, kind: BoundExprKind::Local(name) }
    }

    /// Holds the variable `place` by what it is reached through: the array and the index, the object, or the pointer.
    /// The variable is read once, so that a null reference or an index out of range throws before the value is
    /// computed, as it does when the address is taken.
    fn hold_parts(&mut self, place: BoundExpr, at: Span, steps: &mut Steps) -> BoundExpr {
        let held = self.hold_path(place, at, steps);
        if !held.ty.is_error() {
            steps.elements.push(piece(BoundStmtKind::Expression(held.clone()), at));
        }
        held
    }

    fn hold_path(&mut self, place: BoundExpr, at: Span, steps: &mut Steps) -> BoundExpr {
        if self.is_fixed_place(&place) {
            return place;
        }
        let BoundExpr { kind, ty } = place;
        let kind = match kind {
            BoundExprKind::ElementAccess { receiver, indices } => BoundExprKind::ElementAccess {
                receiver: Box::new(self.hold(*receiver, at, Stage::Elements, steps)),
                indices: self.hold_indices(indices, at, steps),
            },
            BoundExprKind::FieldAccess { receiver, name, field } => {
                let receiver = if self.can_be_value_type(&receiver.ty) {
                    self.hold_path(*receiver, at, steps)
                } else {
                    self.hold_receiver(*receiver, at, steps)
                };
                BoundExprKind::FieldAccess { receiver: Box::new(receiver), name, field }
            }
            BoundExprKind::Dereference { operand } if matches!(operand.ty, TypeSymbol::Pointer(_)) => {
                BoundExprKind::Dereference {
                    operand: Box::new(self.hold(*operand, at, Stage::Elements, steps)),
                }
            }
            _ => {
                self.report(Diagnostic::new(
                    DiagnosticKind::FeatureNotInThisBuild {
                        feature: "a deconstruction into a variable returned by reference in an async method".into(),
                        permitted_by: self.language_version(),
                        instead: None,
                    },
                    at,
                ));
                return error_expr();
            }
        };
        BoundExpr { kind, ty }
    }

    /// Declares a synthesized local that holds `value`, and puts it in scope for what reads it.
    fn spill(
        &mut self,
        name: Box<str>,
        ty: TypeSymbol,
        value: BoundExpr,
        at: Span,
        statements: &mut Vec<BoundStmt>,
    ) {
        statements.push(piece(
            BoundStmtKind::Local {
                ty: ty.clone(),
                declarators: alloc::vec![BoundDeclarator {
                    name: name.clone(),
                    name_span: at,
                    initializer: Some(value),
                }],
            },
            at,
        ));
        self.declare_local(&name, ty);
        self.exempt_local_from_unused(&name);
    }

    /// Whether a variable of type `ty` can hold a value type: a struct or an enum, or a type parameter that is not known
    /// to be a reference type.
    pub(crate) fn can_be_value_type(&self, ty: &TypeSymbol) -> bool {
        self.is_value_type(ty) || (self.is_bare_type_parameter(ty) && !self.known_to_be_reference_type(ty))
    }

    /// Whether a store into an array of `element` needs no check of the value's type, because no other type of array
    /// converts to it (ECMA-334 7th ed 17.6, Array covariance).
    fn stores_unchecked(&self, element: &TypeSymbol) -> bool {
        self.is_value_type(element)
            || matches!(element, TypeSymbol::Special(SpecialType::String) | TypeSymbol::Pointer(_))
            || self.type_info_of(element).is_some_and(|info| {
                info.kind == TypeKind::Delegate || (info.kind == TypeKind::Class && info.is_sealed)
            })
    }

    /// The local that an assignment to `target` changes by name: `target` itself, or the struct that has the member.
    fn variable_of(&self, target: &BoundExpr) -> Option<Box<str>> {
        match &target.kind {
            BoundExprKind::Local(name) => Some(name.clone()),
            BoundExprKind::FieldAccess { receiver, .. }
            | BoundExprKind::PropertyAccess { receiver, .. }
            | BoundExprKind::IndexerAccess { receiver, .. }
                if self.can_be_value_type(&receiver.ty) =>
            {
                self.variable_of(receiver)
            }
            _ => None,
        }
    }

    /// Whether `place` is a variable that no evaluation can move: a local, a static field, `this`, or a field of a
    /// struct that is one of them.
    fn is_fixed_place(&self, place: &BoundExpr) -> bool {
        match &place.kind {
            BoundExprKind::Local(_) | BoundExprKind::This => true,
            BoundExprKind::FieldAccess { field: Some(field), .. } if field.is_static => true,
            BoundExprKind::FieldAccess { receiver, .. } => {
                matches!(receiver.kind, BoundExprKind::This | BoundExprKind::Base)
                    || (self.is_value_type(&receiver.ty) && self.is_fixed_place(receiver))
            }
            _ => false,
        }
    }

    /// Whether the local or parameter `name` is a reference to a variable that can have another name.
    fn names_by_reference(&self, name: &str) -> bool {
        self.ref_local(name).is_some() || self.is_by_reference_parameter(name)
    }

    fn is_constant(&self, value: &BoundExpr) -> bool {
        matches!(value.kind, BoundExprKind::Literal(_) | BoundExprKind::DefaultValue(_))
            || self.constant_value(value).is_some()
    }

    /// Whether `value` only reads locals, the fields of struct locals, and constants, through conversions that run no
    /// code and cannot throw. Such a value can be read later, as long as nothing changes those locals.
    fn only_reads_locals(&self, value: &BoundExpr) -> bool {
        match &value.kind {
            BoundExprKind::Local(_) => true,
            BoundExprKind::FieldAccess { receiver, field: Some(field), .. } => {
                !field.is_static && self.is_value_type(&receiver.ty) && self.only_reads_locals(receiver)
            }
            BoundExprKind::Conversion { operand, .. } => self.only_reads_locals(operand),
            _ => self.is_constant(value),
        }
    }

    /// Collects the [`ElementFacts`] of `elements`.
    fn survey(&self, elements: &[Element<'_>], facts: &mut ElementFacts) {
        for element in elements {
            match element {
                Element::Value(value, _) => {
                    collect_uses(value, &mut facts.names);
                    facts.code_ahead += usize::from(!self.only_reads_locals(value));
                }
                Element::TakenApart(value, _) => {
                    collect_uses(value, &mut facts.names);
                    facts.code_ahead += 1;
                    facts.takes_apart = true;
                }
                Element::Tuple(inner) => self.survey(inner, facts),
            }
        }
    }

    /// Whether `value` is still the same when its assignment runs.
    fn can_wait(&self, value: &BoundExpr, facts: &ElementFacts, steps: &Steps) -> bool {
        if self.is_constant(value) {
            return true;
        }
        if facts.code_ahead > 0 || facts.takes_apart || !self.only_reads_locals(value) {
            return false;
        }
        let mut names = BTreeSet::new();
        collect_uses(value, &mut names);
        !steps.changes_unnamed_locals
            && names.iter().all(|name| !steps.assigned.contains(name) && !self.names_by_reference(name))
    }

    /// Bind all the elements before inferring any of the new locals' types.
    fn bind_elements<'a>(
        &mut self,
        destinations: &[Destination],
        written: &'a [TupleElementExpr],
        binding: &mut ElementBinding,
    ) -> Vec<Element<'a>> {
        let elements = destinations
            .iter()
            .zip(written)
            .enumerate()
            .map(|(index, (destination, element))| {
                self.bind_element(destination, &element.value, index, written.len(), binding)
            })
            .collect();
        if !binding.untyped {
            for error in binding.static_arguments.drain(..) {
                self.report(error);
            }
        }
        elements
    }

    /// Reports each element name that a tuple may not have (ECMA-334 7th ed 8.3.11, Tuple types). The names belong to the
    /// type of the tuple expression, which through C# 7.3 it has only when every element has one (12.8.6, Tuple
    /// expressions).
    fn report_tuple_element_names(&mut self, written: &[TupleElementExpr]) {
        let version = self.language_version();
        if version < LanguageVersion::CSharp8 && written.iter().any(|element| has_no_type(&element.value)) {
            return;
        }
        let names = written.iter().map(|element| element.name.as_ref());
        for (error, at) in lamella_syntax::tuple::tuple_name_errors(names, version) {
            self.report(Diagnostic::new(DiagnosticKind::InvalidTupleElementName(error), at));
        }
    }

    /// Binds the element `written`, the one at `index` of `count`, for `destination`.
    fn bind_element<'a>(
        &mut self,
        destination: &Destination,
        written: &'a Expr,
        index: usize,
        count: usize,
        binding: &mut ElementBinding,
    ) -> Element<'a> {
        let typed = match destination {
            Destination::Existing { target, .. } => target.ty.clone(),
            Destination::Refused { ty, .. } | Destination::Discard { ty: Some(ty), .. } => ty.clone(),
            Destination::Declared { ty: Some(ty), .. } => self.quietly(|binder| binder.resolve_type_ref(ty)),
            Destination::Nested { targets, .. } => {
                if let Some(elements) = tuple_elements(written, targets.len()) {
                    self.report_tuple_element_names(elements);
                    let mut nested = ElementBinding::default();
                    let values = self.bind_elements(targets, elements, &mut nested);
                    binding.fails |= nested.fails;
                    binding.conversions.extend(nested.conversions);
                    binding.untyped |= nested.untyped;
                    return Element::Tuple(values);
                }
                let typeless = DiagnosticKind::DeconstructedValueHasNoType;
                let before = self.diagnostic_count();
                let value = match self.bind_value_to_take_apart(written) {
                    Some(value) if self.fits_in_a_tuple(&value, written.span, index, count) => value,
                    Some(_) => error_expr(),
                    None => {
                        binding.fails |= self.diagnostics()[before..].iter().any(|error| error.kind == typeless);
                        error_expr()
                    }
                };
                return Element::TakenApart(value, written);
            }
            Destination::Declared { ty: None, .. } | Destination::Discard { ty: None, .. } => TypeSymbol::Error,
        };
        if !typed.is_error() {
            return Element::Value(self.bind_element_toward(written, &typed, index, count, binding), written);
        }
        let value = self.bind_element_naturally(written, index, count);
        let infers = matches!(destination, Destination::Declared { ty: None, .. } | Destination::Discard { ty: None, .. });
        binding.fails |= infers && value.is_none();
        Element::Value(value.unwrap_or_else(error_expr), written)
    }

    /// Binds an element that takes its own type, or returns `None` when it has none.
    fn bind_element_naturally(&mut self, written: &Expr, index: usize, count: usize) -> Option<BoundExpr> {
        if has_no_type(written) {
            return None;
        }
        let value = self.bind_expression(written);
        if matches!(value.kind, BoundExprKind::MethodGroup { .. }) || value.ty == TypeSymbol::Special(SpecialType::Null) {
            return None;
        }
        if let BoundExprKind::TypeReference(ty) = &value.kind {
            let type_name = ty.to_string().into();
            self.report(Diagnostic::new(DiagnosticKind::TypeUsedAsValue { type_name }, written.span));
            return Some(error_expr());
        }
        if let Some(error) = self.static_tuple_element_error(&value.ty, written.span) {
            self.report(error);
        }
        Some(if self.fits_in_a_tuple(&value, written.span, index, count) { value } else { error_expr() })
    }

    /// Binds an element that converts to `ty`, the type of its target.
    fn bind_element_toward(
        &mut self,
        written: &Expr,
        ty: &TypeSymbol,
        index: usize,
        count: usize,
        binding: &mut ElementBinding,
    ) -> BoundExpr {
        let arity = tuple_arity(ty);
        let of_another_shape = matches!(
            &without_parentheses(written).kind,
            ExprKind::Tuple { elements } if arity != Some(elements.len())
        );
        if !of_another_shape
            && let Some(value) = self.bind_source_toward(written, ty, binding)
        {
            binding.untyped |= !Self::target_typed_element_has_type(&value, written);
            if let Some(error) = self.static_tuple_element_error(ty, written.span) {
                self.report(error);
            }
            return value;
        }
        let value = self.bind_convertible(written);
        binding.untyped |= !self.tuple_source_has_type(&value);
        let original = self.static_tuple_element_error(&value.ty, written.span);
        if let Some(target) = self.static_tuple_element_error(ty, written.span) {
            self.report(original.unwrap_or(target));
        } else if let Some(error) = original {
            binding.static_arguments.push(error);
        }
        binding.names.note_conversion(&value.ty, ty);
        if !self.fits_in_a_tuple(&value, written.span, index, count) {
            return error_expr();
        }
        let before = self.diagnostic_count();
        if crate::bound::is_tuple_expression(&value.ty) {
            let value = self.finish_tuple_expression(value, written, ty);
            if self.errors_since(before) {
                self.record_case_label_uses(&value);
                binding.conversions.extend(self.take_diagnostics_since(before));
                return error_expr();
            }
            return value;
        }
        let has_type = !value.ty.is_error()
            && value.ty != TypeSymbol::Special(SpecialType::Null)
            && !matches!(value.kind, BoundExprKind::TypeReference(_));
        if has_type && !self.assignable(&value, ty) {
            self.report(Diagnostic::new(
                DiagnosticKind::NoImplicitConversion {
                    from: value.ty.to_string().into(),
                    to: ty.to_string().into(),
                },
                written.span,
            ));
        } else {
            self.check_assignable(&value, ty, written.span);
        }
        if self.errors_since(before) {
            self.record_case_label_uses(&value);
            binding.conversions.extend(self.take_diagnostics_since(before));
            return error_expr();
        }
        self.apply_conversion(value, ty, written.span)
    }

    /// Binds a value that is not a tuple expression of the right number of elements, to take it apart. `None` when there
    /// is nothing to take apart, with its error reported.
    fn bind_value_to_take_apart(&mut self, written: &Expr) -> Option<BoundExpr> {
        if has_no_type(written) {
            // A `default` literal and a `new()` have an error of their own without a target.
            if !matches!(
                &without_parentheses(written).kind,
                ExprKind::Lambda { .. } | ExprKind::AnonymousMethod { .. } | ExprKind::Literal(_)
            ) {
                let _ = self.bind_expression(written);
            }
            self.report(Diagnostic::new(DiagnosticKind::DeconstructedValueHasNoType, written.span));
            return None;
        }
        let value = self.bind_expression(written);
        if matches!(value.kind, BoundExprKind::MethodGroup { .. }) || value.ty == TypeSymbol::Special(SpecialType::Null) {
            self.report(Diagnostic::new(DiagnosticKind::DeconstructedValueHasNoType, written.span));
            return None;
        }
        if let BoundExprKind::TypeReference(ty) = &value.kind {
            let type_name = ty.to_string().into();
            self.report(Diagnostic::new(DiagnosticKind::TypeUsedAsValue { type_name }, written.span));
            return Some(BoundExpr { ty: value.ty, ..error_expr() });
        }
        (!value.ty.is_error()).then_some(value)
    }

    /// Whether `value` can be an element of a tuple: the one at `index` of `count`, written at `at`. An element has a
    /// value, and its type can be a type argument (ECMA-334 7th ed 8.3.11, Tuple types).
    pub(crate) fn fits_in_a_tuple(&mut self, value: &BoundExpr, at: Span, index: usize, count: usize) -> bool {
        let kind = if value.ty.is_void() {
            DiagnosticKind::VoidTupleElement
        } else if matches!(value.ty, TypeSymbol::Pointer(_)) {
            DiagnosticKind::PointerTypeArgument(value.ty.to_string().into())
        } else if self.type_is_by_ref_like(&value.ty) {
            let mut declaration = String::from("(");
            for position in 1..=count {
                let separator = if position == 1 { "" } else { ", " };
                declaration.push_str(&alloc::format!("{separator}T{position}"));
            }
            declaration.push(')');
            DiagnosticKind::ByRefLikeTypeArgument {
                argument: self.short_type_display(&value.ty),
                parameter: alloc::format!("T{}", index + 1).into(),
                declaration: declaration.into(),
            }
        } else {
            return true;
        };
        self.report(Diagnostic::new(kind, at));
        false
    }

    /// Computes each element of a tuple expression, in order, and queues its assignment. Returns the type of each.
    fn assign_elements(
        &mut self,
        destinations: Vec<Destination>,
        elements: Vec<Element<'_>>,
        facts: &mut ElementFacts,
        steps: &mut Steps,
    ) -> Vec<TypeSymbol> {
        destinations
            .into_iter()
            .zip(elements)
            .map(|(destination, element)| match (destination, element) {
                (Destination::Nested { targets, .. }, Element::Tuple(inner)) => {
                    crate::bind::value_tuple(&self.assign_elements(targets, inner, facts, steps))
                }
                (Destination::Nested { targets, span }, Element::TakenApart(value, written)) => {
                    facts.code_ahead -= 1;
                    self.assign_taken_apart(targets, span, value, written.span, steps)
                }
                (destination, Element::Value(value, written)) => {
                    if !self.only_reads_locals(&value) {
                        facts.code_ahead -= 1;
                    }
                    self.assign_element(destination, value, written, facts, steps)
                }
                (_, Element::Tuple(_) | Element::TakenApart(..)) => TypeSymbol::Error,
            })
            .collect()
    }

    /// Computes one element, `value`, and queues its assignment to `destination`.
    fn assign_element(
        &mut self,
        destination: Destination,
        value: BoundExpr,
        written: &Expr,
        facts: &ElementFacts,
        steps: &mut Steps,
    ) -> TypeSymbol {
        if steps.leaves.is_some() { return self.save_leaf(destination, value, Some(written), steps); }
        let at = self.deconstruction_site(written.span, &value);
        match destination {
            Destination::Refused { target, ty, .. } => {
                steps.stores.push(store(target, value, at));
                ty
            }
            Destination::Discard { .. } | Destination::Nested { .. } => {
                let ty = value.ty.clone();
                if !ty.is_error() && !self.is_constant(&value) {
                    steps.elements.push(piece(BoundStmtKind::Expression(value), at));
                }
                ty
            }
            Destination::Declared { ty: None, name, name_span, span } => {
                let ty = value.ty.clone();
                self.declare_inferred(&name, name_span, span, Some(written), &value);
                let initializer = if self.can_take_its_value_at_once(&name, facts) {
                    Some(value)
                } else {
                    let value = self.hold(value, at, Stage::Elements, steps);
                    let variable = BoundExpr { ty: ty.clone(), kind: BoundExprKind::Local(name.clone()) };
                    steps.stores.push(store(variable, value, name_span));
                    None
                };
                steps.elements.push(piece(
                    BoundStmtKind::Local {
                        ty: ty.clone(),
                        declarators: alloc::vec![BoundDeclarator { name, name_span, initializer }],
                    },
                    at,
                ));
                ty
            }
            Destination::Declared { ty: Some(ty), name, name_span, .. } => {
                let variable = self.declare_typed(&ty, &name, name_span, steps);
                self.assign_variable(variable, true, value, at, facts, steps)
            }
            Destination::Existing { target, is_new, .. } => {
                self.assign_variable(target, is_new, value, at, facts, steps)
            }
        }
    }

    /// Computes `value`, which is written at `at`, and queues its assignment to `target`. Returns the target's type.
    fn assign_variable(
        &mut self,
        target: BoundExpr,
        is_new: bool,
        value: BoundExpr,
        at: Span,
        facts: &ElementFacts,
        steps: &mut Steps,
    ) -> TypeSymbol {
        let ty = target.ty.clone();
        if is_new
            && let BoundExprKind::Local(name) = &target.kind
            && self.can_take_its_value_at_once(name, facts)
        {
            steps.elements.push(store(target, value, at));
            return ty;
        }
        let value = if self.can_wait(&value, facts, steps) {
            value
        } else {
            self.hold(value, at, Stage::Elements, steps)
        };
        steps.stores.push(store(target, value, at));
        ty
    }

    /// Whether the variable `name`, which the deconstruction declares, can take its value before the elements after it
    /// are evaluated: none of them names it, and no local function can.
    fn can_take_its_value_at_once(&self, name: &str, facts: &ElementFacts) -> bool {
        !facts.names.contains(name) && !self.local_functions_are_in_scope()
    }

    /// Takes `value` apart, an element that is written at `at`, for a nested list of targets, which is written at `span`.
    fn assign_taken_apart(
        &mut self,
        targets: Vec<Destination>,
        span: Span,
        value: BoundExpr,
        at: Span,
        steps: &mut Steps,
    ) -> TypeSymbol {
        if value.ty.is_error() {
            self.recover_targets(targets, 0, steps);
            return TypeSymbol::Error;
        }
        let (taken_apart, converted) = (steps.taken_apart.len(), steps.converted.len());
        let is_tuple = tuple_arity(&value.ty).is_some();
        let types = self.assign_parts(targets, value, holder_name(span, ""), at, Stage::Elements, steps);
        // In C# 7 through 7.3, tuple conversion evaluates and converts each element from left to right
        // (ECMA-334 7th ed 12.21.2, Simple assignment, and 10.2.13, Implicit tuple conversions).
        // In `((a, b), c) = (First(), Second())`, this puts the call that returns the pair, `First()`,
        // before the scalar call, `Second()`. From C# 8 we call `Second()` first and evaluate `First()`
        // when we extract the pair. A call to `Deconstruct` stays in the extraction stage at every version.
        if is_tuple && self.language_version() < LanguageVersion::CSharp8 {
            steps.bring_forward(taken_apart, converted);
        }
        types.map_or(TypeSymbol::Error, |types| crate::bind::value_tuple(&types))
    }

    /// Holds `value`, which is written at `at` and is not a tuple expression, in the local `holder`, takes it apart, and
    /// queues the assignment of each part. Returns the type of each, or `None` when the value cannot be taken apart.
    fn assign_parts(
        &mut self,
        destinations: Vec<Destination>,
        value: BoundExpr,
        holder: Box<str>,
        at: Span,
        stage: Stage,
        steps: &mut Steps,
    ) -> Option<Vec<TypeSymbol>> {
        let source_ty = value.ty.clone();
        let holder = match value.kind {
            // The iteration variable of a `foreach` is a local already, and nothing changes it.
            BoundExprKind::Local(name) if names_foreach_iteration(&name) => name,
            kind => {
                let stage = if tuple_arity(&source_ty).is_some() { Stage::TakenApart } else { stage };
                let value = BoundExpr { kind, ty: value.ty };
                let at = self.deconstruction_site(at, &value);
                self.spill(holder.clone(), source_ty.clone(), value, at, steps.at(stage));
                holder
            }
        };
        let (span, value_span) = (steps.span, steps.value_span);
        let Some(parts) =
            self.elements_of(&holder, &source_ty, destinations.len(), value_span, span, &mut steps.taken_apart)
        else {
            let typed_through = tuple_arity(&source_ty).unwrap_or(0);
            self.recover_targets(destinations, typed_through, steps);
            return None;
        };
        Some(
            destinations
                .into_iter()
                .zip(parts)
                .map(|(destination, part)| self.assign_part(destination, &part, steps))
                .collect(),
        )
    }

    /// Converts `part`, which reads one part of a value that a local holds, for `destination`, and queues its assignment.
    /// A conversion that runs code runs before the first assignment. The rest can wait for it, because nothing changes
    /// the local.
    fn assign_part(&mut self, destination: Destination, part: &Expr, steps: &mut Steps) -> TypeSymbol {
        let value = self.bind_expression(part);
        if steps.saves_part(&destination) { return self.save_leaf(destination, value, None, steps); }
        let (target, span, is_new) = match destination {
            Destination::Discard { ty: None, .. } => return value.ty,
            Destination::Discard { ty: Some(ty), span } => {
                let converted = self.convert_part(value, &ty, span);
                if !converted.ty.is_error() && !self.only_reads_locals(&converted) {
                    steps.converted.push(piece(BoundStmtKind::Expression(converted), span));
                }
                return ty;
            }
            Destination::Refused { target, ty, span } => {
                let value = self.convert_part(value, &ty, span);
                steps.stores.push(store(target, value, span));
                return ty;
            }
            Destination::Declared { ty: None, name, name_span, span: whole } => {
                let ty = value.ty.clone();
                self.declare_inferred(&name, name_span, whole, None, &value);
                steps.converted.push(piece(
                    BoundStmtKind::Local {
                        ty: ty.clone(),
                        declarators: alloc::vec![BoundDeclarator { name, name_span, initializer: Some(value) }],
                    },
                    name_span,
                ));
                return ty;
            }
            Destination::Declared { ty: Some(ty), name, name_span, span } => {
                (self.declare_typed(&ty, &name, name_span, steps), span, true)
            }
            Destination::Existing { target, span, is_new } => (target, span, is_new),
            Destination::Nested { targets, span } => {
                if value.ty.is_error() {
                    self.recover_targets(targets, 0, steps);
                    return TypeSymbol::Error;
                }
                let at = steps.value_span;
                return self
                    .assign_parts(targets, value, holder_name(span, ""), at, Stage::TakenApart, steps)
                    .map_or(TypeSymbol::Error, |types| crate::bind::value_tuple(&types));
            }
        };
        let ty = target.ty.clone();
        let value = self.convert_part(value, &ty, span);
        if is_new && !self.local_functions_are_in_scope() {
            steps.converted.push(store(target, value, span));
            return ty;
        }
        let waits = value.ty.is_error() || self.only_reads_locals(&value);
        let value = if waits { value } else { self.hold(value, span, Stage::Converted, steps) };
        steps.stores.push(store(target, value, span));
        ty
    }

    /// Converts a part of a value to `ty`, the type of its target, which is written at `at`.
    fn convert_part(&mut self, value: BoundExpr, ty: &TypeSymbol, at: Span) -> BoundExpr {
        let before = self.diagnostic_count();
        self.check_assignable(&value, ty, at);
        if ty.is_error() || self.errors_since(before) {
            return error_expr();
        }
        self.apply_conversion(value, ty, at)
    }

    /// Declares every variable a failed deconstruction would have declared, and says why each
    /// implicitly typed one has no type.
    ///
    ///
    /// **`CS8130` IS NARROWER THAN "THE DECONSTRUCTION FAILED", AND THE MEASUREMENT IS THE ONLY
    /// WAY TO KNOW WHICH WAY.** `var (a, b) = (1, 2, 3)` is `CS8132` ALONE -- both variables still
    /// take a type from the element at their position -- while `var (a, b, c) = (1, 2)` adds one
    /// `CS8130` for `c` and none for `a` or `b`. So it is reported for an implicitly typed target
    /// at a position the value could not supply, which is `typed_through` onward, and never for
    /// one that wrote its type: `(int a, int b) = (1, 2, 3)` gets `CS8132` alone too.
    ///
    /// `typed_through` is how many leading targets the value did type. `0` when it could not be
    /// taken apart at all, which is the missing-`Deconstruct` case and reports one per variable.
    fn recover_targets(&mut self, destinations: Vec<Destination>, typed_through: usize, steps: &mut Steps) {
        for (index, destination) in destinations.into_iter().enumerate() {
            match destination {
                Destination::Declared { ty: Some(ty), name, name_span, .. } => {
                    let variable = self.declare_typed(&ty, &name, name_span, steps);
                    steps.stores.push(store(variable, error_expr(), name_span));
                }
                Destination::Declared { ty: None, name, name_span, .. } => {
                    if index >= typed_through {
                        self.report_uninferred_variable(&name, name_span);
                    }
                    self.check_variable_name_available(&name, name_span);
                    self.spill(name, TypeSymbol::Error, error_expr(), name_span, &mut steps.elements);
                }
                Destination::Nested { targets, .. } => self.recover_targets(targets, 0, steps),
                Destination::Discard { ty: None, span } => {
                    if index >= typed_through {
                        self.report_uninferred_discard(span);
                    }
                }
                Destination::Existing { target, span, .. } | Destination::Refused { target, span, .. } => {
                    steps.stores.push(store(target, error_expr(), span));
                }
                Destination::Discard { ty: Some(_), .. } => {}
            }
        }
    }

    fn report_uninferred_variable(&mut self, name: &str, name_span: Span) {
        self.report(Diagnostic::new(
            DiagnosticKind::UninferredDeconstructionVariable { name: name.into() },
            name_span,
        ));
    }

    fn report_uninferred_discard(&mut self, span: Span) {
        self.report_uninferred_variable("_", span);
        self.report(Diagnostic::new(DiagnosticKind::DiscardWithoutType, span));
    }

    /// Syntax reading each of the `count` elements of the spilled `holder`.
    ///
    /// **THE TUPLE PATH IS TRIED FIRST AND WINS**, measured: a type that is a tuple and also has a
    /// `Deconstruct` deconstructs as a tuple.
    fn elements_of(
        &mut self,
        holder: &str,
        source_ty: &TypeSymbol,
        count: usize,
        value_span: Span,
        span: Span,
        statements: &mut Vec<BoundStmt>,
    ) -> Option<Vec<Expr>> {
        if let Some(arity) = tuple_arity(source_ty) {
            if arity != count {
                self.report(Diagnostic::new(
                    DiagnosticKind::DeconstructWrongCardinality {
                        found: arity,
                        wanted: count,
                    },
                    span,
                ));
                return None;
            }
            return Some(
                (0..count)
                    .map(|index| {
                        Expr::new(
                            ExprKind::MemberAccess {
                                receiver: Box::new(name_expr(holder, span)),
                                name: Identifier { text: alloc::format!("Item{}", index + 1).into(), span },
                            },
                            span,
                        )
                    })
                    .collect(),
            );
        }
        self.deconstruct_call_elements(holder, source_ty, count, value_span, span, statements)
    }

    /// Binds the synthesized call with untyped output variables. After overload resolution,
    /// each temporary takes the type of its selected parameter (ECMA-334 7th ed 12.7,
    /// Deconstruction).
    fn deconstruct_call_elements(
        &mut self,
        holder: &str,
        source_ty: &TypeSymbol,
        count: usize,
        value_span: Span,
        span: Span,
        statements: &mut Vec<BoundStmt>,
    ) -> Option<Vec<Expr>> {
        let (call, names) = self.bind_deconstruct_call(holder, source_ty, count, value_span, "var")?;
        if self.deconstructs_by_reference(&call) {
            // Through C# 7.3 the call is made on the value as it is written, so the method can change a
            // variable there (ECMA-334 7th ed 12.7, Deconstruction). The call here takes the copy in the
            // holder, so the method is refused by name. From C# 8 a deconstruction takes the value alone,
            // and a value is no argument for a `ref` parameter.
            if self.language_version() < LanguageVersion::CSharp8 {
                self.gate_feature(Feature::RefExtensionDeconstruct, value_span);
            } else {
                self.report(Diagnostic::new(DiagnosticKind::RefOperandNotAssignable, span));
                return None;
            }
        }
        let mut elements = Vec::with_capacity(count);
        for name in names {
            elements.push(name_expr(&name, value_span));
            statements.push(piece(
                BoundStmtKind::Local {
                    ty: self.lookup_local_type(&name),
                    declarators: alloc::vec![BoundDeclarator { name, name_span: value_span, initializer: None }],
                },
                value_span,
            ));
        }
        if !self.conditional_call_omitted(&call) {
            statements.push(piece(BoundStmtKind::Expression(call), value_span));
        }
        Some(elements)
    }

    /// Return the call and its output locals together. A positional pattern
    /// runs the call only after the input passes its type and null tests
    /// (C# 8.0 proposal, Recursive Pattern Matching, Positional Pattern).
    pub(crate) fn bind_deconstruct_call(
        &mut self,
        holder: &str,
        source_ty: &TypeSymbol,
        count: usize,
        value_span: Span,
        output_type: &str,
    ) -> Option<(BoundExpr, Vec<Box<str>>)> {
        let names: Vec<Box<str>> = (0..count)
            .map(|i| alloc::format!("{holder}${i}").into())
            .collect();
        let arguments: Vec<_> = names.iter().map(|name| {
            let variable = Expr::new(
                ExprKind::DeclarationExpression {
                    ty: TypeRef::new(TypeRefKind::Name(alloc::vec![output_type.into()]), value_span),
                    name: name.clone(),
                    name_span: value_span,
                },
                value_span,
            );
            Argument::positional(Expr::new(
                ExprKind::RefArgument {
                    position: RefPosition::Argument,
                    out: true,
                    operand: Box::new(variable),
                },
                value_span,
            ))
        }).collect();
        let member = Expr::new(
            ExprKind::MemberAccess {
                receiver: Box::new(name_expr(holder, value_span)),
                name: Identifier { text: "Deconstruct".into(), span: value_span },
            },
            value_span,
        );
        let call = self.bind_invocation(&member, &[], &arguments, value_span, Some(source_ty));
        (!call.ty.is_error()).then_some((call, names))
    }
}

impl Binder {
    /// Binds `foreach (var (a, b) in e) body` by lowering it to the ordinary `foreach` it means.
    ///
    /// **THE ITERATION VARIABLE IS SYNTHESIZED AND THE TARGETS COME OFF IT INSIDE THE BODY.** So
    /// the loop below the binder is the one that already exists -- one variable, one type, the
    /// enumerator pattern unchanged -- and the deconstruction is the same statement lowering the
    /// standalone form uses. Nothing about `foreach` had to learn what a deconstruction is, and
    /// nothing about deconstruction had to learn what a loop is.
    ///
    /// **THE TARGETS ARE DECLARED PER ITERATION, INSIDE THE BODY'S SCOPE**, which is what the
    /// source says and what a lambda capturing one of them must see: each pass round the loop
    /// declares its own.
    ///
    /// **AND THEY ARE ALL DECLARATIONS.** A target that names an existing variable, a field, a property or a local
    /// named `_`, at any depth, is CS8186 at the variables; a loop that assigns existing variables is written as a
    /// plain `foreach` with a deconstructing assignment in its body. The loop is lowered all the same, so its body
    /// binds as written and reports its own errors.
    pub(crate) fn bind_foreach_deconstruction(
        &mut self,
        var_span: Option<Span>,
        targets: &[DeconstructionTarget],
        targets_span: Span,
        collection: &Expr,
        body: &Stmt,
        span: Span,
    ) -> BoundStmtKind {
        if self.assigns(targets) {
            self.report(Diagnostic::new(DiagnosticKind::ForEachIterationVariableNotDeclared, targets_span));
        }
        let iteration = holder_name(span, "$item");
        let lowered = Stmt::new(
            StmtKind::ForEach {
                ty: inferred_type_ref(Span::empty_at(span.start)),
                name: iteration.clone(),
                name_span: Span::empty_at(span.start),
                collection: collection.clone(),
                body: Box::new(Stmt::new(
                    StmtKind::Block(alloc::vec![
                        Stmt::new(
                            StmtKind::Expression(Expr::new(
                                ExprKind::Deconstruction {
                                    var_span,
                                    targets: targets.to_vec(),
                                    value: Box::new(name_expr(&iteration, collection.span)),
                                },
                                targets_span,
                            )),
                            targets_span,
                        ),
                        body.clone(),
                    ]),
                    body.span,
                )),
            },
            span,
        );
        self.bind_statement(&lowered).kind
    }
}

impl Binder {
    /// Whether the targets, at any depth, both declare and assign: a declaration (a typed or `var` one, `var _`
    /// among them) and a target that is neither a declaration nor a simple discard. Through C# 7.3 that is an error
    /// (ECMA-334 7th ed 12.21.2, Simple assignment), and from C# 10 it is the mixed form.
    fn mixes_declarations_and_assignments(&mut self, targets: &[DeconstructionTarget]) -> bool {
        fn declares(targets: &[DeconstructionTarget]) -> bool {
            targets.iter().any(|target| match target {
                DeconstructionTarget::Declaration { .. } | DeconstructionTarget::Discard { .. } => true,
                DeconstructionTarget::Nested { targets, .. } => declares(targets),
                DeconstructionTarget::Expression(_) => false,
            })
        }
        declares(targets) && self.assigns(targets)
    }

    /// Whether a target, at any depth, assigns rather than declares: one that is neither a declaration (a typed or
    /// `var` one, a discard that is written as one among them) nor a simple discard.
    fn assigns(&mut self, targets: &[DeconstructionTarget]) -> bool {
        targets.iter().any(|target| match target {
            DeconstructionTarget::Declaration { .. } | DeconstructionTarget::Discard { .. } => false,
            DeconstructionTarget::Nested { targets, .. } => self.assigns(targets),
            DeconstructionTarget::Expression(expr) => !self.names_a_discard(expr),
        })
    }
}

/// The span `CS8185` is reported at, or `None` when no target declares anything.
fn first_declaration_span(
    targets: &[DeconstructionTarget],
    var_span: Option<Span>,
) -> Option<Span> {
    if let Some(at) = var_span {
        return Some(at);
    }
    for target in targets {
        match target {
            DeconstructionTarget::Declaration { span, .. } | DeconstructionTarget::Discard { span, .. } => {
                return Some(*span);
            }
            DeconstructionTarget::Nested { targets, .. } => {
                if let Some(at) = first_declaration_span(targets, None) {
                    return Some(at);
                }
            }
            DeconstructionTarget::Expression(_) => {}
        }
    }
    None
}

/// Whether `value` reads the synthesized iteration variable of a deconstructing `foreach`'s lowering
/// ([`Binder::bind_foreach_deconstruction`]), whose name no source can write.
pub(crate) fn is_foreach_iteration(value: &Expr) -> bool {
    matches!(&value.kind, ExprKind::Name { name, .. } if names_foreach_iteration(name))
}

fn names_foreach_iteration(name: &str) -> bool {
    name.starts_with("<deconstruct>") && name.ends_with("$item")
}

/// Whether an assignment to a member or an element of `place` can change a local that `place` does not name: through a
/// pointer, or through a reference that a call returned.
fn can_point_at_a_local(place: &BoundExpr) -> bool {
    match &place.kind {
        BoundExprKind::Dereference { .. } => true,
        BoundExprKind::ElementAccess { receiver, .. } => !matches!(receiver.ty, TypeSymbol::Array { .. }),
        BoundExprKind::FieldAccess { receiver, .. } => can_point_at_a_local(receiver),
        _ => false,
    }
}

/// The `var` a target with no written type declares with.
///
/// A leaf under a `var (...)` designation and an explicit `var a` are the same declaration, and
/// both take their type from the element -- which is exactly what an ordinary implicitly typed
/// local does, so the rewritten statement says `var` and the existing inference answers.
fn inferred_type_ref(span: Span) -> TypeRef {
    TypeRef::new(TypeRefKind::Name(alloc::vec!["var".into()]), span)
}
