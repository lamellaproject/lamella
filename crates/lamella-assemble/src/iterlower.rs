//! Turns an iterator block into ordinary bound method bodies. The entry
//! method creates the enumerator or sequence. Only an advance can run the
//! source body (ECMA-334 4th ed 26.2, Enumerator objects, and 26.3,
//! Enumerable objects).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use lamella_binder::symbols::TypeParameterConstraints;
use lamella_binder::{
    Accessibility, Binder, BoundDeclarator, BoundExpr, BoundExprKind as E, BoundLabel, BoundStmt,
    BoundStmtKind as S, ConversionKind, FieldReference, MethodReference, SpecialType, TypeSymbol,
};
use lamella_syntax::ast::{AssignmentOperator, BinaryOperator, Literal, UnaryOperator};
use lamella_syntax::span::Span;
use lamella_syntax::token::IntegerSuffix;

mod generic;
use generic::IteratorParameters;

const STATE: &str = "<>state";
const CURRENT: &str = "<>current";
const SAVED: &str = "<>resume";
const RECEIVER: &str = "<>this";
const CREATOR: &str = "<>thread";
const UNCLAIMED: i32 = -2;
pub(crate) const DISPOSING: &str = "<>disposing";
pub(crate) const BOOL: TypeSymbol = TypeSymbol::Special(SpecialType::Boolean);
const INT: TypeSymbol = TypeSymbol::Special(SpecialType::Int32);

#[derive(Debug)]
pub(crate) struct IteratorMachine {
    pub name: Box<str>,
    pub symbol: TypeSymbol,
    pub instance: TypeSymbol,
    pub constraints: Vec<TypeParameterConstraints>,
    pub element: TypeSymbol,
    pub fields: Vec<(Box<str>, TypeSymbol)>,
    pub constructor_parameters: Vec<(Box<str>, TypeSymbol)>,
    pub constructor: BoundStmt,
    pub stub: BoundStmt,
    pub get_enumerator: Option<BoundStmt>,
    pub advance: BoundStmt,
    pub move_next: BoundStmt,
    pub dispose: BoundStmt,
    pub reset: BoundStmt,
    pub current: BoundStmt,
    pub object_current: BoundStmt,
}

struct IteratorRewriter<'a> {
    binder: &'a Binder,
    machine: TypeSymbol,
    element: TypeSymbol,
    span: Span,
    routes: Vec<ResumeRoute>,
    try_depth: usize,
    inputs: Vec<(Box<str>, TypeSymbol)>,
    fields: Vec<(Box<str>, TypeSymbol)>,
    scopes: Vec<BTreeMap<Box<str>, IteratorStorage>>,
    latest: BTreeMap<Box<str>, IteratorStorage>,
}

#[derive(Clone, Copy)]
enum IteratorStorage {
    Field(usize),
    Slot,
}

struct ResumeRoute {
    state: i32,
    target: BoundLabel,
}

impl ResumeRoute {
    fn dispatch(&self, span: Span) -> BoundStmt {
        branch(
            compare(BinaryOperator::Equal, local(SAVED, INT), int_expr(self.state)),
            stmt(S::Goto(self.target.clone()), span),
            span,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn lower_iterator(
    binder: &Binder,
    name: Box<str>,
    enclosing: &TypeSymbol,
    method_parameters: &[Box<str>],
    mut constraints: Vec<TypeParameterConstraints>,
    result: &TypeSymbol,
    receiver: Option<&TypeSymbol>,
    parameters: &[(Box<str>, TypeSymbol)],
    mut body: BoundStmt,
) -> Result<IteratorMachine, crate::EmitError> {
    let (interface, mut element) = match result {
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => (definition, arguments[0].clone()),
        TypeSymbol::Named(parts) => (parts, TypeSymbol::Special(SpecialType::Object)),
        _ => {
            return Err(crate::EmitError::Unsupported(
                "an iterator without a collection interface",
            ));
        }
    };
    let enumerable = interface
        .last()
        .is_some_and(|name| &**name == "IEnumerable");
    // A ref struct cannot occupy a field of the enumerator (ECMA-334
    // 7th ed 16.2.3, Ref modifier). The binder checks parameter uses.
    // Leave unused ref struct parameters on the original method.
    let mut inputs: Vec<_> = receiver
        .into_iter()
        .map(|ty| (RECEIVER.into(), ty.clone()))
        .chain(
            parameters
                .iter()
                .filter(|(_, ty)| !binder.type_is_by_ref_like(ty))
                .cloned(),
        )
        .collect();
    // Build the entry point in its original scope. Its constructor
    // arguments still refer to the method's own type parameters.
    let mut arguments: Vec<_> = inputs
        .iter()
        .map(|(name, ty)| {
            if &**name == RECEIVER {
                BoundExpr {
                    kind: E::This,
                    ty: ty.clone(),
                }
            } else {
                local(name, ty.clone())
            }
        })
        .collect();
    let slots =
        IteratorParameters::iterator_parameters(binder, enclosing, &name, method_parameters)?;
    let creation = slots.iterator_instantiation(enclosing, &name)?;
    let mut machine = creation.clone();
    let symbol = if let TypeSymbol::Instantiation {
        definition,
        arguments,
    } = &creation
    {
        slots.iterator_type(&mut machine);
        slots.iterator_constraints(&mut constraints);
        slots.iterator_type(&mut element);
        for (_, ty) in &mut inputs {
            slots.iterator_type(ty);
        }
        slots.iterator_statement(&mut body);
        lamella_binder::definition_symbol(definition, arguments.len())
    } else {
        creation.clone()
    };
    let mut rewriter = IteratorRewriter {
        binder,
        machine,
        element: element.clone(),
        span: body.span,
        routes: Vec::new(),
        try_depth: 0,
        inputs,
        fields: vec![(STATE.into(), INT), (CURRENT.into(), element.clone())],
        scopes: vec![BTreeMap::new()],
        latest: BTreeMap::new(),
    };
    let advance = rewriter.iterator_advance(body, enumerable);
    if contains_yield(&advance) {
        return Err(crate::EmitError::Unsupported(
            "an iterator suspension left after lowering",
        ));
    }
    let current = rewriter.field(CURRENT, element.clone());
    let box_current = matches!(element, TypeSymbol::Parameter(_)) || binder.is_value_type(&element);
    let object_current = if box_current {
        BoundExpr {
            kind: E::Conversion {
                operand: Box::new(current.clone()),
                conversion: ConversionKind::Boxing,
            },
            ty: TypeSymbol::Special(SpecialType::Object),
        }
    } else {
        current.clone()
    };
    let exception = TypeSymbol::Named(["System".into(), "NotSupportedException".into()].into());
    let span = rewriter.span;
    let mut constructor_parameters = rewriter.inputs.clone();
    let thread_id = if enumerable {
        creator_thread_id(binder)
    } else {
        None
    };
    let constructor = rewriter.iterator_constructor(enumerable, thread_id.as_ref());
    let get_enumerator = enumerable.then(|| {
        constructor_parameters.push((STATE.into(), INT));
        arguments.push(int_expr(UNCLAIMED));
        rewriter.iterator_get_enumerator(thread_id)
    });
    rewriter.fields.append(&mut rewriter.inputs);
    Ok(IteratorMachine {
        name,
        element,
        stub: slots.iterator_stub(&creation, arguments, span),
        constraints,
        constructor_parameters,
        constructor,
        get_enumerator,
        advance,
        move_next: return_value(rewriter.call(false), span),
        dispose: rewriter.iterator_dispose(),
        reset: stmt(S::Throw(Some(construct(&exception, Vec::new()))), span),
        current: return_value(current, span),
        object_current: return_value(object_current, span),
        fields: rewriter.fields,
        instance: rewriter.machine,
        symbol,
    })
}

pub(crate) fn contains_yield(statement: &BoundStmt) -> bool {
    matches!(statement.kind, S::Yield(..)) || statement.children().into_iter().any(contains_yield)
}

impl IteratorRewriter<'_> {
    /// A struct receiver can change like any other value parameter.
    /// Save its initial value for later enumerators. A class receiver
    /// always refers to the same object (ECMA-334 4th ed 26.1.4, This
    /// access, and 26.3.1, The GetEnumerator method).
    fn needs_saved_input(&self, name: &str, ty: &TypeSymbol) -> bool {
        name != RECEIVER || self.binder.is_value_type(ty)
    }

    /// The working arguments belong to a single traversal. Only the
    /// sequence retains a second copy for subsequent requests (ECMA-334
    /// 4th ed 26.2, Enumerator objects, and 26.3, Enumerable objects).
    fn iterator_constructor(
        &mut self,
        enumerable: bool,
        thread_id: Option<&BoundExpr>,
    ) -> BoundStmt {
        let span = self.span;
        let mut stores: Vec<_> = self
            .inputs
            .iter()
            .map(|(name, ty)| {
                assign(
                    self.field(name, ty.clone()),
                    local(name, ty.clone()),
                    self.span,
                )
            })
            .collect();
        if enumerable {
            stores.push(assign(self.field(STATE, INT), local(STATE, INT), span));
            let mut save = Vec::new();
            if let Some(id) = thread_id {
                self.fields.push((CREATOR.into(), INT));
                save.push(assign(self.field(CREATOR, INT), id.clone(), span));
            }
            for (name, ty) in &self.inputs {
                if !self.needs_saved_input(name, ty) {
                    continue;
                }
                let field = saved_input(name);
                save.push(assign(
                    self.field(&field, ty.clone()),
                    local(name, ty.clone()),
                    span,
                ));
                self.fields.push((field, ty.clone()));
            }
            if !save.is_empty() {
                stores.push(branch(
                    compare(
                        BinaryOperator::Equal,
                        local(STATE, INT),
                        int_expr(UNCLAIMED),
                    ),
                    stmt(S::Block(save), span),
                    span,
                ));
            }
        }
        stmt(S::Block(stores), span)
    }

    /// Both interfaces acquire an enumerator here (ECMA-334 4th ed
    /// 26.3.1, The GetEnumerator method). Only the creating thread can
    /// claim the original object. Its working arguments are still intact.
    fn iterator_get_enumerator(&self, thread_id: Option<BoundExpr>) -> BoundStmt {
        let span = self.span;
        let mut body = Vec::new();
        if let Some(id) = thread_id {
            let claim = stmt(
                S::Block(vec![
                    assign(self.field(STATE, INT), int_expr(0), span),
                    return_value(self.receiver(), span),
                ]),
                span,
            );
            body.push(branch(
                compare(
                    BinaryOperator::Equal,
                    self.field(STATE, INT),
                    int_expr(UNCLAIMED),
                ),
                branch(
                    compare(BinaryOperator::Equal, self.field(CREATOR, INT), id),
                    claim,
                    span,
                ),
                span,
            ));
        }
        let mut arguments: Vec<_> = self
            .inputs
            .iter()
            .map(|(name, ty)| {
                if self.needs_saved_input(name, ty) {
                    self.field(&saved_input(name), ty.clone())
                } else {
                    self.field(name, ty.clone())
                }
            })
            .collect();
        arguments.push(int_expr(0));
        body.push(return_value(construct(&self.machine, arguments), span));
        stmt(S::Block(body), span)
    }

    /// Keep a field for each ordinary local so the next call sees its
    /// saved value (ECMA-334 4th ed 26.2.1, The MoveNext method). A ref
    /// struct must stay in a slot (ECMA-334 7th ed 16.2.3, Ref modifier).
    /// The binder checks that its value does not cross a suspension.
    fn declare_iterator_local(&mut self, name: &str, ty: &TypeSymbol) -> IteratorStorage {
        let storage = if self.binder.type_is_by_ref_like(ty) {
            IteratorStorage::Slot
        } else {
            let index = self.fields.len();
            self.fields
                .push((format!("<{name}>5__{index}").into(), ty.clone()));
            IteratorStorage::Field(index)
        };
        self.scopes
            .last_mut()
            .expect("iterator scope")
            .insert(name.into(), storage);
        self.latest.insert(name.into(), storage);
        storage
    }

    /// Reserve the variables of a statement list before rewriting uses.
    /// Sibling blocks can declare different variables with the same name.
    fn open_iterator_scope<'s>(&mut self, statements: impl Iterator<Item = &'s BoundStmt>) {
        self.scopes.push(BTreeMap::new());
        for statement in statements {
            let mut inner = statement;
            while let S::Labeled { body, .. } = &inner.kind {
                inner = body;
            }
            if let S::Local { ty, declarators } = &inner.kind {
                for declarator in declarators {
                    self.declare_iterator_local(&declarator.name, ty);
                }
            }
        }
    }

    fn local_storage(&self, name: &str) -> Option<IteratorStorage> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name))
            // The block we generate for deconstruction ends after the assignments.
            // The declared names belong to the enclosing declaration space
            // (ECMA-334 7th ed 12.17, Declaration expressions).
            .or_else(|| self.latest.get(name))
            .copied()
    }

    fn iterator_local_field(&self, name: &str) -> Option<BoundExpr> {
        let (field, ty) = match self.local_storage(name) {
            Some(IteratorStorage::Field(index)) => &self.fields[index],
            Some(IteratorStorage::Slot) => return None,
            None => self.inputs.iter().find(|(input, _)| &**input == name)?,
        };
        Some(self.field(field, ty.clone()))
    }

    /// Use one location for reads, writes and references. Only source
    /// expressions go through this walk. A generated use of this always
    /// means the enumerator.
    fn map_iterator_expr(&mut self, expr: &BoundExpr) -> BoundExpr {
        crate::awaitlower::map_expr(expr, &mut |node| {
            match &node.kind {
                E::Local(name) => self.iterator_local_field(name),
                E::This => self.iterator_local_field(RECEIVER),
                // Use the saved instance. The base class of the type that
                // declares the iterator determines which implementation
                // to call (ECMA-334 4th ed 14.5.8, Base access).
                E::Base => Some(BoundExpr {
                    kind: E::BaseOf(Box::new(self.iterator_local_field(RECEIVER)?)),
                    ty: node.ty.clone(),
                }),
                E::Ref { out: true, operand } => {
                    // The same variable can occur in both a ref and an
                    // out argument (ECMA-334 2nd ed 12.1.5, Reference
                    // parameters, and 12.1.6, Output parameters). Keep
                    // its field even after a deconstruction block ends.
                    if let E::Local(name) = &operand.kind
                        && !self.inputs.iter().any(|(input, _)| input == name)
                        && !self.scopes.iter().any(|scope| scope.contains_key(name))
                        && !matches!(self.latest.get(name),
                            Some(IteratorStorage::Field(i)) if self.fields[*i].1 == operand.ty)
                    {
                        self.declare_iterator_local(name, &operand.ty);
                    }
                    None
                }
                // A pattern's own locals, its designations and the values of its subpatterns, keep their
                // values across a suspension like any other local. Each gets its field here, and the walk
                // into the pattern's effects and predicate then rewrites every read and write to name it.
                E::PatternTest(test) => {
                    for slot in &test.slots {
                        self.declare_iterator_local(&slot.name, &slot.ty);
                    }
                    None
                }
                E::TypeTest {
                    declares: Some(_), ..
                } => self.iterator_pattern(node),
                _ => None,
            }
        })
    }

    /// Copy the slot to the iterator field on a match, before the
    /// enclosing expression consumes the Boolean result.
    fn iterator_pattern(&mut self, node: &BoundExpr) -> Option<BoundExpr> {
        let E::TypeTest {
            operation,
            operand,
            target,
            declares: Some(name),
        } = &node.kind
        else {
            return None;
        };
        let IteratorStorage::Field(index) = self.declare_iterator_local(name, target) else {
            return None;
        };
        let operand = self.map_iterator_expr(operand);
        let slot = format!("<>pattern{index}");
        let test = BoundExpr {
            kind: E::TypeTest {
                operation: *operation,
                operand: Box::new(operand),
                target: target.clone(),
                declares: Some(slot.clone().into()),
            },
            ty: BOOL,
        };
        let field = self.field(&self.fields[index].0, target.clone());
        let store = assignment(field, local(&slot, target.clone()));
        Some(crate::lambdalower::store_pattern_on_match(test, store))
    }

    /// Save the old state for dispatch. Set the field to -1 before any
    /// source expression runs. This keeps a recursive call from resuming
    /// the block and leaves the object finished if an exception escapes
    /// (ECMA-334 4th ed 26.2.1, The MoveNext method).
    fn iterator_advance(&mut self, mut body: BoundStmt, enumerable: bool) -> BoundStmt {
        self.rewrite_iterator_statement(&mut body);
        let span = self.span;
        let mut statements = vec![stmt(
            S::Local {
                ty: INT,
                declarators: vec![BoundDeclarator {
                    name: SAVED.into(),
                    name_span: span,
                    initializer: Some(self.field(STATE, INT)),
                }],
            },
            span,
        )];
        if enumerable {
            // The enumerable can also serve as its first enumerator
            // (ECMA-334 4th ed 26.3, Enumerable objects). Until GetEnumerator
            // claims it, let MoveNext return false to preserve that traversal.
            statements.push(branch(
                compare(
                    BinaryOperator::Equal,
                    local(SAVED, INT),
                    int_expr(UNCLAIMED),
                ),
                return_value(boolean(false), span),
                span,
            ));
        }
        statements.push(assign(self.field(STATE, INT), int_expr(-1), span));
        statements.extend(self.routes.iter().map(|route| route.dispatch(span)));
        statements.push(branch(
            compare(BinaryOperator::NotEqual, local(SAVED, INT), int_expr(0)),
            return_value(boolean(false), span),
            span,
        ));
        statements.push(body);
        statements.push(return_value(boolean(false), span));
        stmt(S::Block(statements), span)
    }

    fn rewrite_iterator_statement(&mut self, statement: &mut BoundStmt) {
        match &mut statement.kind {
            S::Block(statements) => {
                self.open_iterator_scope(statements.iter());
                for inner in statements {
                    self.rewrite_iterator_statement(inner);
                }
                self.scopes.pop();
            }
            S::Local { ty, declarators } => {
                if self.binder.type_is_by_ref_like(ty) {
                    for declarator in declarators {
                        if let Some(expr) = &mut declarator.initializer {
                            *expr = self.map_iterator_expr(expr);
                        }
                    }
                } else {
                    let mut stores = Vec::new();
                    for declarator in declarators {
                        if let Some(expr) = &declarator.initializer {
                            let field = self
                                .iterator_local_field(&declarator.name)
                                .expect("predeclared iterator local");
                            stores.push(assign(
                                field,
                                self.map_iterator_expr(expr),
                                statement.span,
                            ));
                        }
                    }
                    statement.kind = S::Block(stores);
                }
            }
            S::If {
                condition,
                then_branch,
                else_branch,
            } => {
                *condition = self.map_iterator_expr(condition);
                self.rewrite_iterator_statement(then_branch);
                if let Some(other) = else_branch {
                    self.rewrite_iterator_statement(other);
                }
            }
            S::Labeled { body, .. } | S::Checked(body) | S::Unchecked(body) => {
                self.rewrite_iterator_statement(body);
            }
            S::While { condition, body } | S::DoWhile { body, condition } => {
                *condition = self.map_iterator_expr(condition);
                self.rewrite_iterator_statement(body);
            }
            S::For {
                initializer,
                condition,
                iterators,
                body,
            } => {
                self.open_iterator_scope(initializer.iter().chain(iterators.iter()));
                for inner in initializer {
                    self.rewrite_iterator_statement(inner);
                }
                if let Some(test) = condition {
                    *test = self.map_iterator_expr(test);
                }
                for inner in iterators {
                    self.rewrite_iterator_statement(inner);
                }
                self.rewrite_iterator_statement(body);
                self.scopes.pop();
            }
            S::ForEach { .. } => {
                let original = core::mem::replace(&mut statement.kind, S::Empty);
                statement.kind = iterator_array_loop(original, statement.span, self.fields.len());
                self.rewrite_iterator_statement(statement);
            }
            S::Switch {
                expression,
                sections,
                ..
            } => {
                *expression = self.map_iterator_expr(expression);
                self.rewrite_iterator_switch(sections);
            }
            S::Try { .. } => {
                let original = core::mem::replace(&mut statement.kind, S::Empty);
                statement.kind = self.rewrite_protected_iterator(original, statement.span);
            }
            S::Expression(expr) | S::Throw(Some(expr)) => {
                *expr = self.map_iterator_expr(expr);
            }
            S::Yield(value, _) => {
                let value = value.as_ref().map(|expr| self.map_iterator_expr(expr));
                *statement = self.rewrite_yield(value, statement.span);
            }
            _ => {}
        }
    }

    /// Enter a suspended try at its start. Each enclosing dispatch goes
    /// to the label just before the try. The dispatch inside it can then
    /// select a nested try or the point after the yield.
    fn rewrite_protected_iterator(&mut self, original: S, span: Span) -> S {
        let S::Try {
            mut body,
            mut catches,
            mut finally,
        } = original
        else {
            unreachable!("expected a try statement");
        };
        let first = self.routes.len();
        self.try_depth += 1;
        self.rewrite_iterator_statement(&mut body);
        self.try_depth -= 1;
        self.rewrite_iterator_catches(&mut catches);
        if let Some(cleanup) = &mut finally {
            self.rewrite_iterator_statement(cleanup);
        }
        if first == self.routes.len() {
            return S::Try {
                body,
                catches,
                finally,
            };
        }

        // Nested regions can share their first suspension. Siblings at
        // the same depth always start with different suspension numbers.
        let label = BoundLabel::generated(format!("<>try{}_{first}", self.try_depth));
        let mut protected = Vec::new();
        for route in &mut self.routes[first..] {
            protected.push(route.dispatch(span));
            route.target = label.clone();
        }
        protected.push(*body);

        // Only a successful suspension leaves the state positive. Skip
        // cleanup on that exit. Disposal resumes with state -1 and takes
        // the same exit as yield break (ECMA-334 4th ed 26.2.1, The
        // MoveNext method, and 26.2.3, The Dispose method).
        let finally = finally.map(|cleanup| {
            let condition = compare(BinaryOperator::LessThan, self.field(STATE, INT), int_expr(0));
            let span = cleanup.span;
            Box::new(branch(condition, *cleanup, span))
        });
        let region = S::Try {
            body: Box::new(stmt(S::Block(protected), span)),
            catches,
            finally,
        };
        S::Labeled {
            label,
            body: Box::new(stmt(region, span)),
        }
    }

    /// A catch clause cannot suspend (ECMA-334 4th ed 15.14, The yield
    /// statement). Its filter and body share the exception variable's slot
    /// (ECMA-334 6th ed 12.11, The try statement). Hide any field with the
    /// same source name from an earlier block.
    fn rewrite_iterator_catches(&mut self, catches: &mut [lamella_binder::BoundCatch]) {
        for catch in catches {
            let mut scope = BTreeMap::new();
            if let Some(name) = &catch.name {
                scope.insert(name.clone(), IteratorStorage::Slot);
            }
            self.scopes.push(scope);
            if let Some(filter) = &mut catch.filter {
                *filter = self.map_iterator_expr(filter);
            }
            self.rewrite_iterator_statement(&mut catch.body);
            self.scopes.pop();
        }
    }

    /// The sections share locals declared directly in their statement
    /// lists. A pattern and its guard introduce variables only in their
    /// own section (ECMA-334 7th ed 7.3, Declarations).
    fn rewrite_iterator_switch(&mut self, sections: &mut [lamella_binder::BoundSwitchSection]) {
        self.open_iterator_scope(sections.iter().flat_map(|section| &section.statements));
        for section in sections {
            self.scopes.push(BTreeMap::new());
            for name in &section.label_variables {
                self.latest.remove(name);
            }
            for label in &mut section.labels {
                if let lamella_binder::BoundSwitchLabel::Pattern { test, guard, .. } = label {
                    for expr in test.iter_mut().chain(guard) {
                        *expr = self.map_iterator_expr(expr);
                    }
                }
            }
            section.label_variables.retain(|name| {
                !matches!(self.local_storage(name), Some(IteratorStorage::Field(_)))
            });
            for inner in &mut section.statements {
                self.rewrite_iterator_statement(inner);
            }
            self.scopes.pop();
        }
        self.scopes.pop();
    }

    /// Publish the suspension only after the converted value has reached
    /// Current (ECMA-334 4th ed 26.2.1, The MoveNext method).
    fn rewrite_yield(&mut self, value: Option<BoundExpr>, span: Span) -> BoundStmt {
        let Some(value) = value else {
            return return_value(boolean(false), span);
        };
        let state = self.routes.len() as i32 + 1;
        let target = BoundLabel::generated(format!("<>resume{state}"));
        self.routes.push(ResumeRoute {
            state,
            target: target.clone(),
        });
        // A loop can enter the same try again on this call. Consume the
        // saved state so that entry starts at the top of the loop body.
        let resume = if self.try_depth > 0 {
            assign(local(SAVED, INT), int_expr(0), span)
        } else {
            stmt(S::Empty, span)
        };
        stmt(
            S::Block(vec![
                assign(self.field(CURRENT, self.element.clone()), value, span),
                assign(self.field(STATE, INT), int_expr(state), span),
                return_value(boolean(true), span),
                stmt(
                    S::Labeled {
                        label: target,
                        body: Box::new(resume),
                    },
                    span,
                ),
                branch(
                    local(DISPOSING, BOOL),
                    return_value(boolean(false), span),
                    span,
                ),
            ]),
            span,
        )
    }

    /// Only a suspended enumerator has a location to leave. Before the
    /// first step, disposal ends the iteration without entering the body
    /// (ECMA-334 4th ed 26.2.3, The Dispose method).
    fn iterator_dispose(&self) -> BoundStmt {
        let span = self.span;
        stmt(
            S::Block(vec![
                branch(
                    compare(BinaryOperator::Equal, self.field(STATE, INT), int_expr(0)),
                    assign(self.field(STATE, INT), int_expr(-1), span),
                    span,
                ),
                branch(
                    compare(
                        BinaryOperator::LessThan,
                        int_expr(0),
                        self.field(STATE, INT),
                    ),
                    stmt(S::Expression(self.call(true)), span),
                    span,
                ),
            ]),
            span,
        )
    }

    fn receiver(&self) -> BoundExpr {
        BoundExpr {
            kind: E::This,
            ty: self.machine.clone(),
        }
    }

    fn field(&self, name: &str, ty: TypeSymbol) -> BoundExpr {
        BoundExpr {
            kind: E::FieldAccess {
                receiver: Box::new(self.receiver()),
                name: name.into(),
                field: Some(FieldReference {
                    declaring_type: self.machine.clone(),
                    name: name.into(),
                    ty: ty.clone(),
                    is_static: false,
                    is_readonly: false,
                    is_volatile: false,
                    accessibility: Accessibility::Private,
                    constant: None,
                    declaring_instantiation: None,
                }),
            },
            ty,
        }
    }

    fn call(&self, disposing: bool) -> BoundExpr {
        iterator_call(&self.machine, "Advance", vec![boolean(disposing)], BOOL)
    }
}

fn saved_input(name: &str) -> Box<str> {
    format!("<>initial_{name}").into()
}

/// Without both library getters, each request gets a fresh enumerator.
fn creator_thread_id(binder: &Binder) -> Option<BoundExpr> {
    let info = binder.model().get("System.Threading", "Thread")?;
    if !info.is_external
        || info.kind != lamella_binder::TypeKind::Class
        || info.accessibility != Accessibility::Public
    {
        return None;
    }
    let thread = TypeSymbol::Named(["System".into(), "Threading".into(), "Thread".into()].into());
    let mut receiver = BoundExpr {
        kind: E::TypeReference(thread.clone()),
        ty: thread.clone(),
    };
    for (name, is_static, ty) in [
        ("CurrentThread", true, thread.clone()),
        ("ManagedThreadId", false, INT),
    ] {
        let property = info.find_property(name)?;
        if !property.has_getter
            || property.getter_accessibility != Some(Accessibility::Public)
            || property.is_static != is_static
            || property.ty != ty
        {
            return None;
        }
        receiver = BoundExpr {
            kind: E::PropertyAccess {
                receiver: Box::new(receiver),
                declaring_type: thread.clone(),
                setter_declaring_type: thread.clone(),
                getter_instantiation: None,
                setter_instantiation: None,
                name: name.into(),
            },
            ty,
        };
    }
    Some(receiver)
}

pub(crate) fn iterator_forwarder(
    owner: &TypeSymbol,
    name: &str,
    result: &TypeSymbol,
    span: Span,
) -> BoundStmt {
    return_value(iterator_call(owner, name, Vec::new(), result.clone()), span)
}

fn iterator_call(
    owner: &TypeSymbol,
    name: &str,
    arguments: Vec<BoundExpr>,
    result: TypeSymbol,
) -> BoundExpr {
    let parameters = arguments.iter().map(|arg| arg.ty.clone()).collect();
    BoundExpr {
        kind: E::Call {
            callee: Box::new(BoundExpr {
                kind: E::MethodGroup {
                    receiver_is_explicit: false,
                    receiver: Box::new(BoundExpr {
                        kind: E::This,
                        ty: owner.clone(),
                    }),
                    name: name.into(),
                },
                ty: TypeSymbol::Error,
            }),
            arguments,
            method: Some(instance_method(owner, name, parameters, result.clone())),
        },
        ty: result,
    }
}

/// Expose the array and index as locals so both survive a suspension.
/// Read the collection once and convert each element on entry to the
/// body (ECMA-334 4th ed 15.8.4, The foreach statement).
fn iterator_array_loop(original: S, span: Span, number: usize) -> S {
    let S::ForEach {
        name,
        element_type,
        collection,
        element_conversion,
        body,
    } = original
    else {
        unreachable!("expected an array loop");
    };
    let TypeSymbol::Array { element, rank: 1 } = &collection.ty else {
        unreachable!("the binder admits only vectors on the indexed path");
    };
    let array = format!("<>array{number}");
    let index = format!("<>index{number}");
    let item = BoundExpr {
        kind: E::ElementAccess {
            receiver: Box::new(local(&array, collection.ty.clone())),
            indices: vec![local(&index, INT)],
        },
        ty: (**element).clone(),
    };
    let current = match element_conversion {
        Some(conversion) => BoundExpr {
            kind: E::Sequence {
                spilled: vec![item],
                value: conversion,
            },
            ty: element_type,
        },
        None => item,
    };
    let system_array = TypeSymbol::Named(["System".into(), "Array".into()].into());
    let length = BoundExpr {
        kind: E::PropertyAccess {
            receiver: Box::new(local(&array, collection.ty.clone())),
            declaring_type: system_array.clone(),
            setter_declaring_type: system_array,
            getter_instantiation: None,
            setter_instantiation: None,
            name: "Length".into(),
        },
        ty: INT,
    };
    let next = BoundExpr {
        kind: E::Binary {
            operator: BinaryOperator::Add,
            left: Box::new(local(&index, INT)),
            right: Box::new(int_expr(1)),
            checked: false,
        },
        ty: INT,
    };
    S::For {
        initializer: vec![
            iterator_declaration(array.into(), collection, span),
            iterator_declaration(index.clone().into(), int_expr(0), span),
        ],
        condition: Some(compare(
            BinaryOperator::LessThan,
            local(&index, INT),
            length,
        )),
        iterators: vec![assign(local(&index, INT), next, span)],
        body: Box::new(stmt(
            S::Block(vec![iterator_declaration(name, current, span), *body]),
            span,
        )),
    }
}

fn iterator_declaration(name: Box<str>, value: BoundExpr, span: Span) -> BoundStmt {
    stmt(
        S::Local {
            ty: value.ty.clone(),
            declarators: vec![BoundDeclarator {
                name,
                name_span: span,
                initializer: Some(value),
            }],
        },
        span,
    )
}

fn instance_method(
    owner: &TypeSymbol,
    name: &str,
    parameters: Vec<TypeSymbol>,
    return_type: TypeSymbol,
) -> MethodReference {
    let declaring_instantiation = if let TypeSymbol::Instantiation { arguments, .. } = owner {
        Some(Box::new(lamella_binder::TypeInstantiation {
            type_parameters: arguments
                .iter()
                .map(|argument| {
                    let TypeSymbol::Parameter(slot) = argument else {
                        unreachable!("the iterator has one slot per type argument")
                    };
                    slot.as_ref().clone()
                })
                .collect(),
            parameters: parameters.clone(),
            return_type: return_type.clone(),
            return_required_modifiers: Vec::new(),
        }))
    } else {
        None
    };
    MethodReference {
        declaring_type: owner.clone(),
        name: name.into(),
        parameters,
        return_type,
        is_static: false,
        is_vararg: false,
        instantiation: None,
        declaring_instantiation,
    }
}

fn construct(ty: &TypeSymbol, arguments: Vec<BoundExpr>) -> BoundExpr {
    let parameters = arguments.iter().map(|arg| arg.ty.clone()).collect();
    BoundExpr {
        kind: E::ObjectCreation {
            arguments,
            constructor: Some(instance_method(
                ty,
                ".ctor",
                parameters,
                TypeSymbol::Special(SpecialType::Void),
            )),
            initializer: None,
        },
        ty: ty.clone(),
    }
}

fn stmt(kind: S, span: Span) -> BoundStmt {
    BoundStmt { kind, span }
}

fn return_value(value: BoundExpr, span: Span) -> BoundStmt {
    stmt(S::Return(Some(value)), span)
}

fn branch(condition: BoundExpr, then_branch: BoundStmt, span: Span) -> BoundStmt {
    stmt(
        S::If {
            condition,
            then_branch: Box::new(then_branch),
            else_branch: None,
        },
        span,
    )
}

fn local(name: &str, ty: TypeSymbol) -> BoundExpr {
    BoundExpr {
        kind: E::Local(name.into()),
        ty,
    }
}

fn boolean(value: bool) -> BoundExpr {
    BoundExpr {
        kind: E::Literal(Literal::Boolean(value)),
        ty: BOOL,
    }
}

fn int_expr(value: i32) -> BoundExpr {
    let magnitude = BoundExpr {
        kind: E::Literal(Literal::Integer {
            value: u64::from(value.unsigned_abs()),
            decimal: false,
            suffix: IntegerSuffix::None,
        }),
        ty: INT,
    };
    if value >= 0 {
        magnitude
    } else {
        BoundExpr {
            kind: E::Unary {
                operator: UnaryOperator::Minus,
                operand: Box::new(magnitude),
                checked: false,
            },
            ty: INT,
        }
    }
}

fn compare(operator: BinaryOperator, left: BoundExpr, right: BoundExpr) -> BoundExpr {
    BoundExpr {
        kind: E::Binary {
            operator,
            left: Box::new(left),
            right: Box::new(right),
            checked: false,
        },
        ty: BOOL,
    }
}

fn assign(target: BoundExpr, value: BoundExpr, span: Span) -> BoundStmt {
    stmt(S::Expression(assignment(target, value)), span)
}

fn assignment(target: BoundExpr, value: BoundExpr) -> BoundExpr {
    let ty = target.ty.clone();
    BoundExpr {
        kind: E::Assignment {
            operator: AssignmentOperator::Assign,
            target: Box::new(target),
            value: Box::new(value),
            checked: false,
        },
        ty,
    }
}
