//! Checks which reads in an iterator require a ref struct value from before suspension.

use super::{
    AssignmentOperator, Binder, BoundExpr, BoundExprKind, BoundStmt, BoundStmtKind, Diagnostic,
    DiagnosticKind, Expr, ExprKind, IteratorContext, LanguageVersion, Span, SpecialType, Stmt, TypeKind, TypeSymbol,
    type_display, without_parentheses,
};
use crate::statement::BoundLabel;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use lamella_syntax::ast::{
    Argument, BinaryOperator, DeconstructionTarget, ForInitializer, Initializer, InterpolationPart,
    Literal, MemberInitializerValue, Pattern, StmtKind, SwitchLabel, UnaryOperator, UsingResource,
    VariableDeclarator,
};

mod receiver_writes;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Variable {
    Local(u32),
    Parameter(Box<str>),
}

#[derive(Clone, Debug)]
struct Place {
    variable: Variable,
    fields: Vec<Box<str>>,
    site: Span,
}

#[derive(Default, Debug)]
pub(super) struct Bindings {
    places: BTreeMap<Span, Place>,
    constants: BTreeMap<Span, bool>,
    receiver_writes: BTreeMap<Span, receiver_writes::ReceiverWrite>,
}

impl Binder {
    /// Record the declaration while the scope is open. The bound expression
    /// has the type and the selected member, but only the syntax has the
    /// position of the name. Overload resolution may visit it several times.
    pub(super) fn record_iterator_operand(&mut self, expr: &Expr, bound: &BoundExpr) {
        self.record_receiver_write(expr, bound);
        if bound.ty == TypeSymbol::Special(SpecialType::Boolean)
            && let Some(Literal::Boolean(value)) = self.constant_value(bound)
            && let Some(iterator) = &mut self.iterator
        {
            iterator.bindings.constants.insert(expr.span, value);
        }
        match (&expr.kind, &bound.kind) {
            (ExprKind::Name { .. }, BoundExprKind::Local(name)) if self.type_is_by_ref_like(&bound.ty) => {
                let Some((depth, _)) = self.lookup_local_depth(name) else { return };
                let scope = self.open_scope_id_list()[depth];
                let Some(iterator) = &mut self.iterator else { return };
                let variable = if let Some(input) = iterator.parameters.get_mut(name)
                    && input.scope == scope
                {
                    input.uses.insert(expr.span);
                    Variable::Parameter(name.clone())
                } else if let Some(site) = iterator.declarations.get(&scope).and_then(|names| names.get(name)) {
                    Variable::Local(site.start)
                } else {
                    return;
                };
                iterator.bindings.places.insert(expr.span, Place {
                    variable, fields: Vec::new(), site: expr.span,
                });
            }
            (ExprKind::MemberAccess { receiver, .. },
                BoundExprKind::FieldAccess { receiver: object, field: Some(field), name })
                if !field.is_static && self.is_value_type(&object.ty) =>
            {
                let Some(iterator) = &mut self.iterator else { return };
                let places = &mut iterator.bindings.places;
                if let Some(mut place) = places.get(&without_parentheses(receiver).span).cloned() {
                    place.fields.push(name.clone());
                    place.site = expr.span;
                    places.insert(expr.span, place);
                }
            }
            _ => {}
        }
    }

    /// After a yield return, a ref struct variable in scope is considered
    /// unassigned (C# 13.0 proposal, Allow ref and unsafe in iterators and
    /// async, Detailed design). Keep the offending reads so a loop reports
    /// each source site once, however many paths reach it.
    pub(super) fn check_iterator_storage(
        &mut self, context: &IteratorContext, body: &Stmt, bound: &BoundStmt,
    ) -> BTreeSet<u32> {
        let mut crossings = BTreeSet::new();
        let mut graph = Graph::new(context);
        graph.bind_targets(self, bound);
        if context.locals.is_empty() && context.parameters.is_empty() && graph.resource_types.is_empty() {
            return crossings;
        }
        let start = graph.statement(body, EXIT);
        let mut entries = core::mem::take(&mut graph.suspended_handlers);
        entries.push(start);
        let entry = graph.node(Action::Entry, entries);
        let predecessors = graph.predecessors(entry);
        for (index, node) in graph.nodes.iter().enumerate() {
            let Action::Read(place) = &node.action else { continue };
            let ty = match &place.variable {
                Variable::Local(start) => context.locals.get(start),
                // A parameter use already needs a slot in the iterator.
                // Each field starts with the parameter's assignment state
                // (ECMA-334 4th ed 12.1.2.2, Instance variables in structs,
                // and 12.3.1, Initially assigned variables). Reading a field
                // before writing it needs that field's incoming value.
                Variable::Parameter(name) if !place.fields.is_empty() => {
                    context.parameters.get(name).map(|input| &input.ty)
                }
                Variable::Parameter(_) => None,
            };
            if let Some(ty) = ty && graph.crosses(self, index, place, ty, &predecessors) {
                if !place.fields.is_empty() || !graph.disposals.contains_key(&place.site) {
                    self.report(Diagnostic::new(DiagnosticKind::IteratorStorage(type_display(ty)), place.site));
                }
                if let Variable::Local(start) = place.variable {
                    crossings.insert(start);
                }
            }
        }
        for (site, ty) in graph.disposals {
            if let Some(place) = context.bindings.places.get(&site)
                && let Variable::Local(start) = place.variable
            {
                crossings.insert(start);
            }
            self.report(Diagnostic::new(DiagnosticKind::IteratorStorage(type_display(&ty)), site));
        }
        crossings
    }
}

enum Action {
    Entry,
    Pass,
    Read(Place),
    Write(Place),
    Suspend,
}

struct Node {
    action: Action,
    next: Vec<usize>,
}

const EXIT: usize = 0;

/// A jump out of a try carries the assignments made on every path to
/// the end of its finally (ECMA-334 2nd ed 12.3.3.14, Try-finally
/// statements). Keep the destinations separate so assignments made
/// before one jump cannot reach the target of another.
struct Finally {
    region: Span,
    writes: Option<Vec<Place>>,
    targets: BTreeMap<usize, usize>,
}

impl Finally {
    fn through_finally(&mut self, nodes: &mut Vec<Node>, target: usize) -> usize {
        let Some(writes) = &self.writes else { return EXIT };
        if target == EXIT || writes.is_empty() {
            return target;
        }
        *self.targets.entry(target).or_insert_with(|| {
            let mut next = target;
            for place in writes {
                nodes.push(Node { action: Action::Write(place.clone()), next: vec![next] });
                next = nodes.len() - 1;
            }
            next
        })
    }
}

/// Build each statement with its continuation already known. A loop
/// header and a label get their own nodes so a back edge can refer to
/// them before their successors are available.
struct Graph<'a> {
    context: &'a IteratorContext,
    nodes: Vec<Node>,
    labels: BTreeMap<BoundLabel, usize>,
    jumps: BTreeMap<Span, usize>,
    sections: BTreeMap<Span, Option<usize>>,
    cases: BTreeMap<Span, usize>,
    case_targets: Vec<usize>,
    resource_types: BTreeMap<Span, TypeSymbol>,
    disposals: BTreeMap<Span, TypeSymbol>,
    suspensions: usize,
    suspended_handlers: Vec<usize>,
    handlers: Vec<Finally>,
    target_sites: BTreeMap<usize, u32>,
    break_to: usize,
    continue_to: usize,
}

impl<'a> Graph<'a> {
    fn new(context: &'a IteratorContext) -> Self {
        Self {
            context,
            nodes: vec![Node { action: Action::Pass, next: Vec::new() }],
            labels: BTreeMap::new(),
            jumps: BTreeMap::new(),
            sections: BTreeMap::new(),
            cases: BTreeMap::new(),
            case_targets: Vec::new(),
            resource_types: BTreeMap::new(),
            disposals: BTreeMap::new(),
            suspensions: 0,
            suspended_handlers: Vec::new(),
            handlers: Vec::new(),
            target_sites: BTreeMap::new(),
            break_to: EXIT,
            continue_to: EXIT,
        }
    }

    fn node(&mut self, action: Action, next: Vec<usize>) -> usize {
        let id = self.nodes.len();
        self.nodes.push(Node { action, next });
        id
    }

    fn step(&mut self, action: Action, next: usize) -> usize {
        self.node(action, vec![next])
    }

    fn branch(&mut self, yes: usize, no: usize) -> usize {
        if yes == no { yes } else { self.node(Action::Pass, vec![yes, no]) }
    }

    fn bind_targets(&mut self, binder: &Binder, stmt: &BoundStmt) {
        match &stmt.kind {
            // A resource expression supplies the name span of the hidden
            // local that holds its value until disposal.
            BoundStmtKind::Local { ty, declarators }
                if binder.language_version() >= LanguageVersion::CSharp8 && binder.type_is_by_ref_like(ty) =>
            {
                for local in declarators {
                    self.resource_types.insert(local.name_span, ty.clone());
                }
            }
            BoundStmtKind::Labeled { label, .. } | BoundStmtKind::Goto(label) => {
                let target = if let Some(&target) = self.labels.get(label) {
                    target
                } else {
                    let target = self.node(Action::Pass, Vec::new());
                    self.labels.insert(label.clone(), target);
                    target
                };
                self.jumps.insert(stmt.span, target);
                if matches!(stmt.kind, BoundStmtKind::Labeled { .. }) {
                    self.target_sites.insert(target, stmt.span.start);
                }
            }
            BoundStmtKind::GotoSwitch(section) => {
                self.cases.insert(stmt.span, *section);
            }
            BoundStmtKind::Switch { expression, sections, .. } => {
                if let Some(selected) = crate::flow::iterator_switch_entry(expression, sections, binder.model()) {
                    self.sections.insert(stmt.span, selected);
                }
            }
            _ => {}
        }
        for child in stmt.children() {
            self.bind_targets(binder, child);
        }
    }

    /// Only a reachable edge can carry a value across suspension. This
    /// excludes, for example, a read after an unconditional yield break.
    fn predecessors(&self, entry: usize) -> Vec<Vec<usize>> {
        let mut incoming = vec![Vec::new(); self.nodes.len()];
        let mut work = vec![entry];
        while let Some(from) = work.pop() {
            for &to in &self.nodes[from].next {
                if incoming[to].is_empty() {
                    work.push(to);
                }
                incoming[to].push(from);
            }
        }
        incoming
    }

    /// Trace each part of this read backward to the writes that supply it.
    /// The pair of a node and a field path needs only one visit, including
    /// when a jump takes the search around a loop.
    fn crosses(
        &self, binder: &Binder, index: usize, read: &Place, ty: &TypeSymbol, predecessors: &[Vec<usize>],
    ) -> bool {
        let mut work = vec![(index, read.fields.clone())];
        let mut seen = BTreeSet::new();
        while let Some((at, fields)) = work.pop() {
            if !seen.insert((at, fields.clone())) {
                continue;
            }
            for &before in &predecessors[at] {
                match &self.nodes[before].action {
                    Action::Suspend => return true,
                    Action::Entry if matches!(read.variable, Variable::Parameter(_)) => return true,
                    Action::Write(write) if write.variable == read.variable => {
                        if fields.starts_with(&write.fields) {
                            continue;
                        }
                        if write.fields.starts_with(&fields) {
                            for part in remaining(binder, ty, fields.len(), &write.fields) {
                                work.push((before, part));
                            }
                            continue;
                        }
                    }
                    _ => {}
                }
                work.push((before, fields.clone()));
            }
        }
        false
    }
}

/// A struct is assigned when all its instance variables are assigned
/// (ECMA-334 2nd ed 12.3, Definite assignment). When a write supplies only
/// part of a value, keep its siblings at each level of the field path.
/// This visits only types along a path that occurs in the program.
fn remaining(binder: &Binder, root: &TypeSymbol, depth: usize, written: &[Box<str>]) -> Vec<Vec<Box<str>>> {
    let mut needed = Vec::new();
    let mut ty = root.clone();
    for (index, name) in written.iter().enumerate() {
        let Some(info) = binder.type_info_of(&ty) else { return vec![written[..depth].to_vec()] };
        if index >= depth && (info.kind != TypeKind::Struct || !info.hidden_instance_field_types.is_empty()) {
            needed.push(written[..index].to_vec());
            break;
        }
        let mut child = None;
        for field in &info.fields {
            if field.is_static || field.constant.is_some() {
                continue;
            }
            if field.name == *name {
                child = Some(field.ty.clone());
            } else if index >= depth {
                let mut sibling = written[..index].to_vec();
                sibling.push(field.name.clone());
                needed.push(sibling);
            }
        }
        let Some(field_type) = child else { return vec![written[..depth].to_vec()] };
        ty = field_type;
    }
    needed
}

impl Graph<'_> {
    fn statements(&mut self, statements: &[Stmt], next: usize) -> usize {
        statements.iter().rev().fold(next, |to, stmt| self.statement(stmt, to))
    }

    fn target(&mut self, position: u32, next: Vec<usize>) -> usize {
        let target = self.node(Action::Pass, next);
        self.target_sites.insert(target, position);
        target
    }

    fn jump(&mut self, target: usize) -> usize {
        let Some(&site) = self.target_sites.get(&target) else { return target };
        let mut first = target;
        // Build backward so the innermost finally runs first
        // (ECMA-334 2nd ed 15.9, Jump statements).
        for handler in &mut self.handlers {
            if site <= handler.region.start || site >= handler.region.end {
                first = handler.through_finally(&mut self.nodes, first);
            }
        }
        first
    }

    fn loop_body(&mut self, body: &Stmt, repeat: usize, next: usize) -> usize {
        let outer = (self.continue_to, self.break_to);
        self.continue_to = self.target(body.span.start, vec![repeat]);
        self.break_to = self.target(body.span.start, vec![next]);
        let first = self.statement(body, repeat);
        (self.continue_to, self.break_to) = outer;
        first
    }

    fn statement(&mut self, stmt: &Stmt, next: usize) -> usize {
        use StmtKind as S;
        match &stmt.kind {
            S::LocalFunction(_) | S::Empty | S::Error => next,
            S::Block(statements) => self.statements(statements, next),
            S::Expression(expr) => self.expression(expr, next),
            S::LocalDeclaration { declarators, .. } => self.declarations(declarators, next),
            S::YieldReturn(expr) => {
                self.suspensions += 1;
                let suspend = self.step(Action::Suspend, next);
                self.expression(expr, suspend)
            }
            S::YieldBreak => EXIT,
            S::Throw(expr) | S::Return(expr) => expr.as_ref().map_or(EXIT, |e| self.expression(e, EXIT)),
            S::Break => self.jump(self.break_to),
            S::Continue => self.jump(self.continue_to),
            S::Labeled { statement, .. } => {
                let body = self.statement(statement, next);
                if let Some(&target) = self.jumps.get(&stmt.span) {
                    self.nodes[target].next.push(body);
                }
                body
            }
            S::Goto(_) => {
                let target = self.jumps.get(&stmt.span)
                    .or_else(|| self.cases.get(&stmt.span).and_then(|&i| self.case_targets.get(i)))
                    .copied().unwrap_or(EXIT);
                self.jump(target)
            }
            S::If { condition, then_branch, else_branch } => {
                let yes = self.statement(then_branch, next);
                let no = else_branch.as_ref().map_or(next, |other| self.statement(other, next));
                self.condition(condition, yes, no)
            }
            S::While { condition, body } | S::DoWhile { body, condition } => {
                let head = self.node(Action::Pass, Vec::new());
                let first = self.loop_body(body, head, next);
                let test = self.condition(condition, first, next);
                self.nodes[head].next.push(test);
                if matches!(stmt.kind, S::While { .. }) { test } else { first }
            }
            S::For { initializer, condition, iterators, body } => {
                let head = self.node(Action::Pass, Vec::new());
                let repeat = self.expressions(iterators, head);
                let first = self.loop_body(body, repeat, next);
                let test = condition.as_ref().map_or(first, |e| self.condition(e, first, next));
                self.nodes[head].next.push(test);
                match initializer {
                    Some(ForInitializer::Declaration { declarators, .. }) => self.declarations(declarators, test),
                    Some(ForInitializer::Expressions(values)) => self.expressions(values, test),
                    None => test,
                }
            }
            S::ForEach { collection, body, .. } | S::ForEachDeconstruction { collection, body, .. } => {
                let head = self.node(Action::Pass, vec![next]);
                let first = self.loop_body(body, head, next);
                let assign = match &stmt.kind {
                    S::ForEach { name_span, .. } => self.declaration(*name_span, first),
                    S::ForEachDeconstruction { targets, .. } => self.deconstruction(targets, first),
                    _ => unreachable!(),
                };
                self.nodes[head].next.push(assign);
                self.expression(collection, head)
            }
            S::Switch { expression, sections } => {
                let outer = self.break_to;
                self.break_to = self.target(stmt.span.start, vec![next]);
                let targets = sections.iter().map(|_| self.target(stmt.span.start, Vec::new())).collect();
                let outer_cases = core::mem::replace(&mut self.case_targets, targets);
                let selected = self.sections.remove(&stmt.span);
                let mut entries = Vec::new();
                let mut default = false;
                for (index, section) in sections.iter().enumerate() {
                    let body = self.statements(&section.statements, next);
                    self.nodes[self.case_targets[index]].next.push(body);
                    if selected.is_some_and(|entry| entry != Some(index)) {
                        continue;
                    }
                    for label in &section.labels {
                        let entry = match label {
                            SwitchLabel::Case(_) => body,
                            SwitchLabel::Default => {
                                default = true;
                                body
                            }
                            SwitchLabel::Pattern { pattern, guard, .. } => {
                                let success = guard.as_ref().map_or(body, |g| self.condition(g, body, EXIT));
                                self.pattern(pattern, success)
                            }
                        };
                        entries.push(entry);
                    }
                }
                if entries.is_empty() || (!default && selected.is_none()) {
                    entries.push(next);
                }
                self.break_to = outer;
                self.case_targets = outer_cases;
                let choose = self.node(Action::Pass, entries);
                self.expression(expression, choose)
            }
            S::Checked(body) | S::Unchecked(body) => self.statement(body, next),
            S::Fixed { init, body, .. } | S::Lock { expression: init, body } => {
                let first = self.statement(body, next);
                self.expression(init, first)
            }
            S::Using { resource, body, .. } => {
                let before = self.suspensions;
                let first = self.statement(body, next);
                match resource {
                    UsingResource::Expression(expr) => {
                        if self.suspensions != before
                            && !self.place(expr).is_some_and(|p| {
                                p.fields.is_empty() && matches!(p.variable, Variable::Parameter(_))
                            })
                        {
                            self.disposal(expr.span, without_parentheses(expr).span);
                        }
                        self.expression(expr, first)
                    }
                    UsingResource::Declaration { declarators, .. } => {
                        if self.suspensions != before {
                            for variable in declarators {
                                self.disposal(variable.name_span, variable.name_span);
                            }
                        }
                        self.declarations(declarators, first)
                    }
                }
            }
            S::Try { body, catches, finally_block } => {
                // A finally can run from the state at entry to the try.
                // Analyze its reads separately from the writes on each
                // exit (ECMA-334 2nd ed 12.3.3.14, Try-finally statements,
                // and 12.3.3.15, Try-catch-finally statements).
                let mut after = next;
                let cleanup = finally_block.as_ref().map(|handler| {
                    let end = self.node(Action::Pass, Vec::new());
                    let entry = self.statement(handler, end);
                    let writes = self.finally_writes(handler.span, entry, end);
                    let mut region = Finally { region: stmt.span, writes, targets: BTreeMap::new() };
                    after = region.through_finally(&mut self.nodes, next);
                    self.handlers.push(region);
                    (handler.span, entry)
                });
                let before = self.suspensions;
                let mut first = self.statement(body, after);
                for catch in catches {
                    let handler = self.statement(&catch.body, after);
                    let filtered = catch.filter.as_ref().map_or(handler, |e| self.condition(e, handler, EXIT));
                    first = self.branch(first, filtered);
                }
                if let Some((span, entry)) = cleanup {
                    self.handlers.pop();
                    if self.suspensions != before {
                        self.finally_uses(span, entry);
                    } else {
                        first = self.branch(first, entry);
                    }
                }
                first
            }
        }
    }

    /// Disposal can enter the finally at a suspension (ECMA-334 4th ed
    /// 26.2.3, The Dispose method). Every outside local used there needs
    /// storage accessible from Dispose, including the target of a write.
    /// A field read can also need the value that preceded the suspension.
    fn finally_uses(&mut self, span: Span, entry: usize) {
        let suspended = self.step(Action::Suspend, entry);
        self.suspended_handlers.push(suspended);
        let sites = Span::empty_at(span.start)..Span::empty_at(span.end);
        for (_, place) in self.context.bindings.places.range(sites) {
            if place.fields.is_empty()
                && let Variable::Local(start) = place.variable
                && start < span.start
                && let Some(ty) = self.context.locals.get(&start)
            {
                self.disposals.insert(place.site, ty.clone());
            }
        }
    }

    /// A write is guaranteed if omitting every store to that place or
    /// its containing struct leaves no route to the end. Keep individual
    /// fields so a whole assignment on one arm can meet a partial write
    /// on another. None means that the finally cannot complete normally.
    fn finally_writes(&self, span: Span, entry: usize, end: usize) -> Option<Vec<Place>> {
        if !self.reaches(entry, end, None) {
            return None;
        }
        let mut writes: Vec<Place> = Vec::new();
        for node in &self.nodes[end + 1..] {
            if let Action::Write(place) = &node.action
                && !matches!(place.variable, Variable::Local(start) if start >= span.start)
                && !writes.iter().any(|p| p.variable == place.variable && place.fields.starts_with(&p.fields))
                && !self.reaches(entry, end, Some(place))
            {
                writes.push(place.clone());
            }
        }
        Some(writes)
    }

    fn reaches(&self, entry: usize, end: usize, omit: Option<&Place>) -> bool {
        let mut work = vec![entry];
        let mut seen = BTreeSet::new();
        while let Some(at) = work.pop() {
            if at == end {
                return true;
            }
            if !seen.insert(at) {
                continue;
            }
            let node = &self.nodes[at];
            if let (Some(place), Action::Write(write)) = (omit, &node.action)
                && place.variable == write.variable && place.fields.starts_with(&write.fields)
            {
                continue;
            }
            work.extend_from_slice(&node.next);
        }
        false
    }

    /// The implicit finally reads each resource when the iterator is
    /// disposed while suspended (ECMA-334 4th ed 15.13, The using statement,
    /// and 26.2.3, The Dispose method). A ref struct can supply its own
    /// Dispose method (C# 8.0 proposal, "pattern-based using" and "using
    /// declarations", pattern-based using). A simple name needs one diagnostic
    /// for that use, even when the acquisition itself also crosses a suspension.
    fn disposal(&mut self, resource: Span, site: Span) {
        if let Some(ty) = self.resource_types.get(&resource) {
            self.disposals.insert(site, ty.clone());
        }
    }

    fn declaration(&mut self, name: Span, next: usize) -> usize {
        if !self.context.locals.contains_key(&name.start) {
            return next;
        }
        let place = Place { variable: Variable::Local(name.start), fields: Vec::new(), site: name };
        self.step(Action::Write(place), next)
    }

    fn declarations(&mut self, declarations: &[VariableDeclarator], mut next: usize) -> usize {
        for variable in declarations.iter().rev() {
            next = self.declaration(variable.name_span, next);
            if let Some(value) = &variable.initializer {
                next = self.expression(value, next);
            }
        }
        next
    }

    fn pattern(&mut self, pattern: &Pattern, next: usize) -> usize {
        match pattern {
            Pattern::Declaration { span, .. } => self.declaration(*span, next),
            _ => next,
        }
    }

    fn deconstruction(&mut self, targets: &[DeconstructionTarget], mut next: usize) -> usize {
        for target in targets.iter().rev() {
            next = match target {
                DeconstructionTarget::Declaration { name_span, .. } => self.declaration(*name_span, next),
                DeconstructionTarget::Expression(expr) => self.assign(expr, None, false, next),
                DeconstructionTarget::Nested { targets, .. } => self.deconstruction(targets, next),
                DeconstructionTarget::Discard { .. } => next,
            }
        }
        next
    }
}

impl Graph<'_> {
    fn place(&self, expr: &Expr) -> Option<&Place> {
        self.context.bindings.places.get(&without_parentheses(expr).span)
    }

    /// Keep true and false exits separate. For Boolean `test && Get(out r)`,
    /// only the true exit guarantees that the call ran (ECMA-334 4th ed
    /// 14.11.1, Boolean conditional logical operators).
    fn condition(&mut self, expr: &Expr, yes: usize, no: usize) -> usize {
        use ExprKind as E;
        if let Some(&value) = self.context.bindings.constants.get(&expr.span) {
            return if value { yes } else { no };
        }
        match &expr.kind {
            E::Literal(Literal::Boolean(value)) => if *value { yes } else { no },
            E::Parenthesized(inner) | E::Checked(inner) | E::Unchecked(inner) => self.condition(inner, yes, no),
            E::Unary { operator: UnaryOperator::Not, operand } => self.condition(operand, no, yes),
            E::Binary { operator: BinaryOperator::LogicalAnd, left, right } => {
                let rhs = self.condition(right, yes, no);
                self.condition(left, rhs, no)
            }
            E::Binary { operator: BinaryOperator::LogicalOr, left, right } => {
                let rhs = self.condition(right, yes, no);
                self.condition(left, yes, rhs)
            }
            E::Conditional { condition, when_true, when_false } => {
                let left = self.condition(when_true, yes, no);
                let right = self.condition(when_false, yes, no);
                self.condition(condition, left, right)
            }
            E::TypeTest { operand, target, .. } => {
                let success = self.pattern(target, yes);
                let test = self.branch(success, no);
                self.expression(operand, test)
            }
            _ => {
                let test = self.branch(yes, no);
                self.expression(expr, test)
            }
        }
    }

    fn expressions(&mut self, values: &[Expr], next: usize) -> usize {
        values.iter().rev().fold(next, |to, expr| self.expression(expr, to))
    }

    fn expression(&mut self, expr: &Expr, next: usize) -> usize {
        use ExprKind as E;
        let next = self.receiver_expression(expr, next);
        if let Some(place) = self.place(expr) {
            return self.step(Action::Read(place.clone()), next);
        }
        match &expr.kind {
            E::Query(query) => self.expression(&query.expression, next),
            E::Assignment { operator, target, value } => {
                self.assign(target, Some(value), *operator != AssignmentOperator::Assign, next)
            }
            E::PostfixUnary { operand, .. }
            | E::Unary { operator: UnaryOperator::PreIncrement | UnaryOperator::PreDecrement, operand } => {
                self.assign(operand, None, true, next)
            }
            E::Binary { operator: BinaryOperator::LogicalAnd | BinaryOperator::LogicalOr, .. }
            | E::Conditional { .. } | E::TypeTest { .. } => self.condition(expr, next, next),
            E::Binary { left, right, .. } => {
                let rhs = self.expression(right, next);
                self.expression(left, rhs)
            }
            E::NullCoalescing { left, right }
            | E::ConditionalAccess { receiver: left, access: right } => {
                let rhs = self.expression(right, next);
                let test = self.branch(next, rhs);
                self.expression(left, test)
            }
            E::Invocation { receiver, arguments, .. } | E::ElementAccess { receiver, arguments } => {
                let args = self.arguments(arguments, next);
                self.expression(receiver, args)
            }
            E::ObjectCreation { arguments, initializer, .. } => {
                let init = initializer.as_ref().map_or(next, |i| self.initializer(i, next));
                self.arguments(arguments, init)
            }
            E::ArgListCall(args) => self.arguments(args, next),
            E::ArrayInitializer(values) => self.expressions(values, next),
            E::ArrayCreation { lengths, initializer, .. } => {
                let init = initializer.as_ref().map_or(next, |i| self.expression(i, next));
                self.expressions(lengths, init)
            }
            E::StackAlloc { count, initializer, .. } => {
                let init = initializer.as_ref().map_or(next, |values| self.expressions(values, next));
                count.as_ref().map_or(init, |e| self.expression(e, init))
            }
            E::InterpolatedString(parts) => parts.iter().rev().fold(next, |to, part| match part {
                InterpolationPart::Hole { expression, .. } => self.expression(expression, to),
                InterpolationPart::Literal(_) => to,
            }),
            E::Tuple { elements } => elements.iter().rev().fold(next, |to, e| self.expression(&e.value, to)),
            E::AnonymousObject(members) => members.iter().rev().fold(next, |to, m| self.expression(&m.value, to)),
            E::With { receiver, initializers, .. } => {
                let values = initializers.iter().rev().fold(next, |to, i| self.expression(&i.value, to));
                self.expression(receiver, values)
            }
            E::Range { start, end, .. } => {
                let after_start = end.as_ref().map_or(next, |e| self.expression(e, next));
                start.as_ref().map_or(after_start, |s| self.expression(s, after_start))
            }
            E::IndexFromEnd { operand, .. } => self.expression(operand, next),
            E::Deconstruction { targets, value, .. } => {
                let stores = self.deconstruction(targets, next);
                self.expression(value, stores)
            }
            E::SwitchExpression { governing, arms, .. } => {
                let mut select = EXIT;
                for arm in arms.iter().rev() {
                    let value = self.expression(&arm.value, next);
                    let guarded = arm.guard.as_ref().map_or(value, |g| self.condition(g, value, select));
                    let matched = self.pattern(&arm.pattern, guarded);
                    select = self.branch(matched, select);
                }
                self.expression(governing, select)
            }
            E::Throw(value) => self.expression(value, EXIT),
            E::Parenthesized(value) | E::Checked(value) | E::Unchecked(value)
            | E::Dereference(value) | E::AddressOf(value) | E::Await(value) | E::MakeRef(value)
            | E::RefType(value) | E::RefValue { reference: value, .. }
            | E::Cast { operand: value, .. } | E::Unary { operand: value, .. }
            | E::MemberAccess { receiver: value, .. } | E::RefArgument { operand: value, .. }
            | E::ConstructedType { name: value, .. } => self.expression(value, next),
            E::Literal(_) | E::Name { .. } | E::This | E::Base | E::PredefinedType(_)
            | E::DeclarationExpression { .. } | E::TypeOf(_) | E::SizeOf(_) | E::DefaultValue(_)
            | E::ConditionalReceiver | E::ArgListHandle | E::Lambda { .. } | E::AnonymousMethod { .. }
            | E::Error => next,
        }
    }

    /// The write follows evaluation of the right operand (ECMA-334 2nd ed
    /// 12.3.3.22, Simple assignment expressions). A store through a property
    /// or an indexer still evaluates its receiver before that operand.
    fn assign(&mut self, target: &Expr, value: Option<&Expr>, read: bool, next: usize) -> usize {
        if let Some(start) = self.receiver_assignment(target, value, read, next) { return start; }
        if let Some(place) = self.place(target).cloned() {
            let write = self.step(Action::Write(place.clone()), next);
            let rhs = value.map_or(write, |e| self.expression(e, write));
            if read { self.step(Action::Read(place), rhs) } else { rhs }
        } else {
            let rhs = value.map_or(next, |e| self.expression(e, next));
            self.expression(target, rhs)
        }
    }

    /// Evaluate all arguments before applying the writes from the call
    /// (ECMA-334 2nd ed 12.3.3.21, Invocation expressions and object creation
    /// expressions). A ref argument also reads the incoming value.
    fn arguments(&mut self, arguments: &[Argument], mut next: usize) -> usize {
        for argument in arguments {
            if let ExprKind::RefArgument { operand, .. } = &argument.value.kind {
                if let ExprKind::DeclarationExpression { name_span, .. } = operand.kind {
                    next = self.declaration(name_span, next);
                } else if let Some(place) = self.place(operand) {
                    next = self.step(Action::Write(place.clone()), next);
                }
            }
        }
        for argument in arguments.iter().rev() {
            if let ExprKind::RefArgument { operand, out: true, .. } = &argument.value.kind
                && self.place(operand).is_some()
            {
                continue;
            }
            next = self.expression(&argument.value, next);
        }
        next
    }

    fn initializer(&mut self, init: &Initializer, mut next: usize) -> usize {
        match init {
            Initializer::Object(members) => {
                for member in members.iter().rev() {
                    next = match &member.value {
                        MemberInitializerValue::Expression(value) => self.expression(value, next),
                        MemberInitializerValue::Nested(inner) => self.initializer(inner, next),
                    };
                    if let Some(index) = &member.index { next = self.arguments(&index.arguments, next); }
                }
            }
            Initializer::Collection(elements) => {
                for element in elements.iter().rev() {
                    next = self.expressions(&element.arguments, next);
                }
            }
        }
        next
    }
}
