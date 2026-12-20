//! Binds the yield statements that belong to one function body.

use super::{
    AssignmentOperator, Binder, BoundExpr, BoundExprKind, BoundStmt, BoundStmtKind, Diagnostic, DiagnosticKind, Expr,
    ExprKind, Feature, LanguageVersion, ScopeId, Span, SpecialType, TypeKind, TypeRefKind, TypeSymbol,
    is_value_tuple, type_display, without_parentheses, written_pointer_types,
};
use crate::diagnostic::DiagnosticPhase;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::ToString;
use alloc::vec::Vec;
use lamella_syntax::ast::{
    Modifier, Parameter, ParameterModifier, Stmt, TOP_LEVEL_ENTRY_POINT, TOP_LEVEL_ENTRY_POINT_DISPLAY,
};

mod storage;

#[derive(Debug)]
pub(super) struct IteratorContext {
    first_yield: Span,
    yield_type: Option<TypeSymbol>,
    parameters: BTreeMap<Box<str>, IteratorParameter>,
    declarations: BTreeMap<ScopeId, BTreeMap<Box<str>, Span>>,
    locals: BTreeMap<u32, TypeSymbol>,
    bindings: storage::Bindings,
}

#[derive(Debug)]
struct IteratorParameter {
    scope: ScopeId,
    declaration: Option<Span>,
    ty: TypeSymbol,
    uses: BTreeSet<Span>,
}

#[derive(Debug)]
pub(super) struct IteratorSafety {
    body: Span,
    blocks: Vec<Span>,
    last_pointer: Option<Span>,
    array_values: Vec<Span>,
    receiver: Option<(Box<str>, Vec<Span>)>,
}

impl IteratorSafety {
    /// Indirection and indexing check their operand before the operator.
    /// The operand already carries the error. An address or a fixed
    /// statement needs its own check before binding its children.
    pub(super) fn has_pointer_operand(&self, span: Span) -> bool {
        self.last_pointer.is_some_and(|p| span.start <= p.start && p.end <= span.end)
    }

    /// A member lookup on an array of pointers can use the array without
    /// reading a pointer (ECMA-334 4th ed 27.2, Pointer types, and 27.5,
    /// Pointers in expressions). Wait for the enclosing expression to
    /// identify that case.
    fn record_pointer_array(&mut self, expr: &Expr, ty: &TypeSymbol) {
        let target = match &expr.kind {
            ExprKind::Invocation { receiver, .. } => receiver.as_ref(),
            _ => expr,
        };
        if let ExprKind::MemberAccess { receiver, .. } = &target.kind {
            self.array_values.retain(|span| *span != receiver.span);
        }
        if let TypeSymbol::Array { element, .. } = ty
            && matches!(element.as_ref(), TypeSymbol::Pointer(_))
        {
            self.array_values.push(expr.span);
        }
    }

    /// A method group can contain both static and instance methods.
    /// For an unqualified call, record a read of `this` only if overload
    /// resolution selects an instance method (ECMA-334 4th ed 14.5.2,
    /// Simple names, and 14.5.5.1, Method invocations).
    fn record_receiver(&mut self, expr: &Expr, bound: &BoundExpr) {
        let Some((_, reads)) = &mut self.receiver else { return };
        match (&expr.kind, &bound.kind) {
            (ExprKind::This, BoundExprKind::This) => reads.push(expr.span),
            (ExprKind::Name { .. }, BoundExprKind::FieldAccess { receiver, field: Some(field), .. })
                if !field.is_static && matches!(receiver.kind, BoundExprKind::This) => reads.push(expr.span),
            (ExprKind::Name { .. }, BoundExprKind::PropertyAccess { receiver, .. })
                if matches!(receiver.kind, BoundExprKind::This) => reads.push(expr.span),
            (ExprKind::Invocation { receiver, .. }, BoundExprKind::Call { callee, method: Some(method), .. })
                if !method.is_static
                    && matches!(without_parentheses(receiver).kind, ExprKind::Name { .. })
                    && let BoundExprKind::MethodGroup { receiver: object, .. } = &callee.kind
                    && matches!(object.kind, BoundExprKind::This) =>
            {
                reads.push(without_parentheses(receiver).span);
            }
            // A simple assignment to this or its field needs no old value.
            // An instance property setter still needs its receiver
            // (ECMA-334 4th ed 14.14.1, Simple assignment).
            (ExprKind::Assignment { target, operator: AssignmentOperator::Assign, .. },
                BoundExprKind::Assignment { target: place, .. })
                if matches!(place.kind, BoundExprKind::This)
                    || matches!(&place.kind, BoundExprKind::FieldAccess { receiver, .. }
                        if matches!(receiver.kind, BoundExprKind::This)) =>
            {
                reads.retain(|span| span.start < target.span.start || span.end > target.span.end);
            }
            _ => {}
        }
    }
}

#[derive(PartialEq, Eq)]
enum IteratorResult {
    Synchronous,
    Asynchronous,
    Other,
}

impl Binder {
    /// Only the collection interfaces defined by the library can be iterator
    /// results (ECMA-334 4th ed 26.1.1, Enumerator interfaces, and 26.1.2,
    /// Enumerable interfaces). Check the definition so that an alias works
    /// and a source type with the same name does not.
    fn iterator_result(&self, result: &TypeSymbol) -> IteratorResult {
        let generic;
        let definition = match result {
            TypeSymbol::Named(_) => result,
            TypeSymbol::Instantiation { definition, arguments } if arguments.len() == 1 => {
                generic = crate::symbols::definition_symbol(definition, 1);
                &generic
            }
            _ => return IteratorResult::Other,
        };
        let Some(info) = self.type_info_of(definition) else {
            return IteratorResult::Other;
        };
        if info.kind != TypeKind::Interface
            || !self.model.get("System", "Object").is_some_and(|object| info.assembly == object.assembly)
        {
            return IteratorResult::Other;
        }
        match (info.namespace.as_ref(), info.name.as_ref()) {
            ("System.Collections", "IEnumerable" | "IEnumerator")
            | ("System.Collections.Generic", "IEnumerable`1" | "IEnumerator`1") => IteratorResult::Synchronous,
            ("System.Collections.Generic", "IAsyncEnumerable`1" | "IAsyncEnumerator`1") => IteratorResult::Asynchronous,
            _ => IteratorResult::Other,
        }
    }

    /// The iterator keeps copies of its arguments. A reference or output
    /// parameter is an error (ECMA-334 4th ed 26.1, Iterator blocks), as
    /// is an input parameter (ECMA-334 7th ed 15.14.1, General).
    pub(crate) fn check_iterator_parameters(&mut self, parameters: &[Parameter], body: &Stmt) {
        if self.language_version < LanguageVersion::CSharp8 && !parameters.is_empty() {
            self.iterator_parameter_spans.insert(body.span, parameters.iter().map(|p| p.name_span).collect());
        }
        for parameter in parameters {
            let kind = if !matches!(parameter.modifier, None | Some(ParameterModifier::Params)) {
                DiagnosticKind::IteratorByRefParameter
            } else if self.language_version >= LanguageVersion::CSharp8
                && matches!(parameter.ty.kind, TypeRefKind::Pointer(_))
            {
                // Check the outermost type. The type int** is a pointer and
                // int*[] is an array (ECMA-334 4th ed 27.2, Pointer types).
                DiagnosticKind::IteratorPointerParameter
            } else {
                continue;
            };
            let mut error = Diagnostic::new(kind, parameter.name_span);
            error.phase = DiagnosticPhase::Body;
            self.report(error);
        }
    }

    /// Collect value parameters by their resolved type. A parameter passed
    /// by reference already has its own diagnostic at the declaration.
    fn iterator_parameters(&mut self, body: Span) -> BTreeMap<Box<str>, IteratorParameter> {
        let mut inputs = BTreeMap::new();
        let declarations = self.iterator_parameter_spans.remove(&body).unwrap_or_default();
        let Some(scope) = self.innermost_scope_id() else { return inputs };
        let Some(method) = &self.current_method else { return inputs };
        for (index, name) in method.parameter_names.iter().enumerate() {
            if let Some(ty) = self.lookup_local(name)
                && self.type_is_by_ref_like(ty)
                && !method.ref_parameter_names.contains(name)
                && !method.out_parameter_names.contains(name)
            {
                inputs.insert(name.clone(), IteratorParameter {
                    scope,
                    declaration: declarations.get(index).copied(),
                    ty: ty.clone(),
                    uses: BTreeSet::new(),
                });
            }
        }
        inputs
    }

    /// Even the first statement runs after the caller has received the
    /// iterator object. Every use of a parameter, including a write, needs
    /// its storage then (ECMA-334 4th ed 26.2, Enumerator objects, and
    /// 26.3, Enumerable objects). A ref struct cannot occupy that field
    /// (ECMA-334 7th ed 16.2.3, Ref modifier).
    fn check_iterator_inputs(&mut self, parameters: BTreeMap<Box<str>, IteratorParameter>) {
        for input in parameters.into_values() {
            // Through C# 7.3 the declaration itself is forbidden even
            // when nothing needs the value (ECMA-334 7th ed 15.14.1, General).
            if input.uses.is_empty() && let Some(span) = input.declaration {
                self.report(Diagnostic::new(DiagnosticKind::IteratorRefStruct(type_display(&input.ty)), span));
            } else {
                for span in input.uses {
                    self.report(Diagnostic::new(DiagnosticKind::IteratorStorage(type_display(&input.ty)), span));
                }
            }
        }
    }

    /// The name check sees each source declaration, including a foreach
    /// variable and a variable declared inside an expression. A declaration
    /// without a subsequent read still needs its own diagnostic position.
    pub(super) fn record_iterator_declaration(&mut self, name: &str, span: Span) {
        if self.iterator.is_some()
            && let Some(scope) = self.innermost_scope_id()
            && let Some(iterator) = &mut self.iterator
        {
            iterator.declarations.entry(scope).or_default().insert(name.into(), span);
        }
    }

    /// Wait for overload resolution to supply the type of an out variable.
    /// Inspect the final binding while the declaring scope is still open.
    pub(super) fn finish_iterator_locals(&mut self, scope: ScopeId) {
        let Some(names) = self.iterator.as_mut().and_then(|it| it.declarations.remove(&scope)) else {
            return;
        };
        for (name, span) in names {
            if self.local_in_current_scope(&name) && self.ref_local(&name).is_none()
                && let Some(ty) = self.lookup_local(&name)
                && self.type_is_by_ref_like(ty)
            {
                let ty = ty.clone();
                if let Some(iterator) = &mut self.iterator {
                    iterator.locals.insert(span.start, ty);
                }
            }
        }
    }

    /// The declaration itself is an error through C# 7.3, even if the
    /// last use precedes suspension (ECMA-334 7th ed 13.6.2.4, Ref local
    /// variable declarations).
    fn check_iterator_locals(&mut self, locals: BTreeMap<u32, TypeSymbol>, crossings: &BTreeSet<u32>) {
        if self.language_version < LanguageVersion::CSharp8 {
            for (start, ty) in locals {
                if !crossings.contains(&start) {
                    self.report(Diagnostic::new(
                        DiagnosticKind::IteratorRefStruct(type_display(&ty)), Span::empty_at(start),
                    ));
                }
            }
        }
    }

    /// The yield in this body makes the return type subject to the iterator
    /// rules (ECMA-334 4th ed 26.1, Iterator blocks). A declaration error
    /// takes precedence over errors that depend on the body.
    pub(crate) fn check_iterator_signature(
        &mut self,
        result: &TypeSymbol,
        member: Box<str>,
        name: Span,
        modifiers: &[Modifier],
    ) {
        // Only the iterator's own unsafe modifier requires the later
        // feature (C# 13.0 proposal, Allow ref and unsafe in iterators
        // and async, Detailed design).
        if self.language_version >= LanguageVersion::CSharp8 && modifiers.contains(&Modifier::Unsafe) {
            self.report_iterator_ref_or_unsafe(name);
        }
        let kind = match self.iterator_result(result) {
            IteratorResult::Synchronous => return,
            IteratorResult::Asynchronous => DiagnosticKind::IteratorRequiresAsync {
                member, ty: self.short_type_display(result),
            },
            IteratorResult::Other if !self.names_a_known_type(result) => return,
            // A ref method or accessor has its own body grammar, outside the
            // list in ECMA-334 7th ed 13.15, The yield statement.
            IteratorResult::Other if matches!(result, TypeSymbol::ByRef(_)) => DiagnosticKind::IteratorByRefReturn(member),
            IteratorResult::Other => DiagnosticKind::InvalidIteratorReturnType {
                member, ty: self.short_type_display(result),
            },
        };
        let mut diagnostic = Diagnostic::new(kind, name);
        diagnostic.phase = DiagnosticPhase::Body;
        self.report(diagnostic);
    }

    /// An async iterator returns one of the two asynchronous interfaces
    /// (C# 8.0 proposal, Async Streams, Async Iterators, Syntax). Check the
    /// signature before lowering an async method or a synchronous iterator.
    pub(crate) fn check_async_iterator(&mut self, result: &TypeSymbol, member: Box<str>, name: Span) {
        let ordinary = result.is_void() || super::is_system_task(result) || super::is_system_task_of_t(result);
        if !ordinary && self.iterator_result(result) != IteratorResult::Asynchronous && self.names_a_known_type(result) {
            self.report(Diagnostic::new(DiagnosticKind::AsyncReturnType, name));
            return;
        }

        // The remaining checks depend on the yield in the body. A declaration
        // error in any source file takes precedence over them.
        let first = self.diagnostics.len();
        if !ordinary || !self.language_version.supports(Feature::AsyncStreams) {
            self.gate_feature(Feature::AsyncStreams, name);
        }
        if ordinary {
            self.report(Diagnostic::new(
                DiagnosticKind::InvalidIteratorReturnType { member, ty: self.short_type_display(result) },
                name,
            ));
        }
        self.mark_body_phase(first);
    }

    /// Classify the entire block before binding any of its statements. A yield
    /// anywhere in the body makes it an iterator block, even if a return comes
    /// first (ECMA-334 4th ed 26.1, Iterator blocks).
    pub(crate) fn bind_possible_iterator(&mut self, name: &str, body: &Stmt) -> (BoundStmt, bool) {
        let Some(first_yield) = body.first_yield() else {
            return (self.bind_iterator_body(body), false);
        };
        if name == TOP_LEVEL_ENTRY_POINT
            && let Some(method) = &self.current_method
        {
            self.report(Diagnostic::new(
                DiagnosticKind::InvalidIteratorReturnType {
                    member: TOP_LEVEL_ENTRY_POINT_DISPLAY.into(),
                    ty: self.short_type_display(&method.return_type),
                },
                Span::empty_at(body.span.start),
            ));
        }
        self.iterator = Some(IteratorContext {
            first_yield,
            yield_type: self.yield_type(),
            parameters: self.iterator_parameters(body.span),
            declarations: BTreeMap::new(),
            locals: BTreeMap::new(),
            bindings: storage::Bindings::default(),
        });
        let bound = self.bind_iterator_body(body);
        let context = self.iterator.take().expect("nested functions restore the iterator context");
        if !self.current_method.as_ref().is_some_and(|method| method.is_async) {
            let crossings = self.check_iterator_storage(&context, body, &bound);
            if let Some(form) = self.pending_iterator_form(&context, &bound) {
                self.iterator_refusal(context.first_yield, form);
            }
            self.check_iterator_inputs(context.parameters);
            self.check_iterator_locals(context.locals, &crossings);
        }
        (bound, true)
    }

    /// An iterator block cannot contain an unsafe context (ECMA-334 4th ed
    /// 26.1, Iterator blocks). The parser keeps the extent of each unsafe
    /// block, including the keyword, even when the block is empty.
    ///
    /// A lambda inherits this restriction. A local function has its own
    /// body, so remove its blocks from the enclosing iterator's list
    /// (C# 13.0 proposal, Allow ref and unsafe in iterators and async,
    /// Breaking changes).
    fn bind_iterator_body(&mut self, body: &Stmt) -> BoundStmt {
        let inside = |region: &Span| body.span.start < region.start && region.end < body.span.end;
        let mut outer = self.iterator_safety.take();
        if let Some(safety) = &mut outer {
            safety.blocks.retain(|region| !inside(region));
        }
        if self.iterator.is_some() && !self.current_method.as_ref().is_some_and(|method| method.is_async) {
            self.iterator_safety = Some(IteratorSafety {
                body: body.span,
                blocks: self.unsafe_regions.iter().flatten().copied().filter(inside).collect(),
                last_pointer: None,
                array_values: Vec::new(),
                receiver: self.iterator_receiver(body.span),
            });
        }
        let bound = if let Some(parent) = &outer
            && self.iterator.is_none()
            && self.language_version < LanguageVersion::CSharp8
        {
            self.bind_inside_iterator(body, parent.body)
        } else {
            self.bind_statement(body)
        };
        if let Some(safety) = self.iterator_safety.take() {
            for region in safety.blocks.into_iter().chain(safety.array_values) {
                self.report_iterator_ref_or_unsafe(Span::empty_at(region.start));
            }
            if let Some((ty, mut reads)) = safety.receiver {
                // An overload probe can bind the same receiver more than once.
                reads.sort_unstable_by_key(|span| span.start);
                reads.dedup();
                for span in reads {
                    self.report(Diagnostic::new(DiagnosticKind::IteratorStorage(ty.clone()), span));
                }
            }
        }
        self.iterator_safety = outer;
        bound
    }

    /// An instance iterator takes a copy of its struct receiver when
    /// called (ECMA-334 4th ed 26.1.4, This access). A ref struct cannot
    /// occupy that field even if the body never reads it (ECMA-334 7th ed
    /// 16.2.3, Ref modifier). A local function has its own parameter scope
    /// and takes no implicit copy.
    fn iterator_receiver(&self, body: Span) -> Option<(Box<str>, Vec<Span>)> {
        if self.in_static_method() || self.innermost_scope_id() != self.method_body_scope_ids()[0] {
            return None;
        }
        let ty = self.current_type_as_value();
        self.type_is_by_ref_like(&ty).then(|| (type_display(&ty), alloc::vec![Span::empty_at(body.start)]))
    }

    /// The enclosing iterator starts a safe context. A local function
    /// can introduce its own unsafe context with a modifier or a block
    /// (ECMA-334 7th ed 13.3.1, General, and 23.2, Unsafe contexts).
    fn bind_inside_iterator(&mut self, body: &Stmt, parent: Span) -> BoundStmt {
        let outer = self.unsafe_regions.take();
        self.unsafe_regions = Some(outer.iter().flatten().copied().filter(|region| {
            parent.start < region.start && region.end < parent.end
        }).collect());
        let bound = self.bind_statement(body);
        self.unsafe_regions = outer;
        bound
    }

    /// Check the resolved operand while its source position is available.
    /// A pointer value requires an unsafe context (ECMA-334 4th ed 27.5,
    /// Pointers in expressions), which the iterator block excludes (26.1,
    /// Iterator blocks). Return true if this check handles the pointer.
    pub(super) fn observe_iterator_operand(&mut self, expr: &Expr, bound: &BoundExpr) -> bool {
        if self.in_nameof {
            return false;
        }
        if self.iterator.is_some() {
            self.record_iterator_operand(expr, bound);
        }
        let Some(safety) = &mut self.iterator_safety else { return false };
        if self.iterator.is_some() {
            safety.record_receiver(expr, bound);
        }
        if self.language_version >= LanguageVersion::CSharp8 {
            safety.record_pointer_array(expr, &bound.ty);
        }
        if matches!(bound.ty, TypeSymbol::Pointer(_)) {
            safety.last_pointer = Some(expr.span);
            // Taking an address checks the ampersand before binding its operand.
            if !matches!(expr.kind, ExprKind::AddressOf(_)) {
                self.check_unsafe_site(expr.span);
            }
            return true;
        }
        match (&expr.kind, &bound.kind) {
            // A typeof operand permits a pointer outside an unsafe context
            // from C# 3 (C# 3.0 spec 18.2, Pointer types). From C# 8 the
            // iterator restriction also covers the written operand.
            (ExprKind::TypeOf(target), _) if self.language_version >= LanguageVersion::CSharp8 => {
                let mut pointers = Vec::new();
                written_pointer_types(target, true, &mut pointers);
                for span in pointers {
                    self.report_iterator_ref_or_unsafe(Span::empty_at(span.start));
                }
            }
            // Outside an unsafe context the ordinary sizeof check already
            // reports CS0233 (ECMA-334 4th ed 27.5.8, The sizeof operator).
            // Inside one the iterator still defines a safe context (26.1,
            // Iterator blocks).
            (ExprKind::SizeOf(_), BoundExprKind::SizeOf(ty))
                if !ty.is_error() && self.in_unsafe_context(expr.span) =>
            {
                let version = self.language_version();
                let unsafe_only = matches!(
                    version,
                    LanguageVersion::CSharp1 | LanguageVersion::CSharp3 | LanguageVersion::CSharp4
                );
                if unsafe_only
                    || super::sizeof_constant(ty, &|t| self.integral_constant_type(t), version).is_none()
                {
                    self.report_iterator_ref_or_unsafe(Span::empty_at(expr.span.start));
                }
            }
            _ => {}
        }
        false
    }

    /// Admit only bodies for which the emitter can build the entire iterator.
    /// A nested function binds in its own scope and needs a separate decision.
    fn pending_iterator_form(&self, context: &IteratorContext, bound: &BoundStmt) -> Option<&'static str> {
        self.current_method.as_ref()?;
        if context.yield_type.is_none() {
            return Some(Feature::Iterators.refusal_description());
        }
        Self::pending_iterator_statement(bound)
    }

    fn pending_iterator_statement(statement: &BoundStmt) -> Option<&'static str> {
        use BoundStmtKind as S;
        match &statement.kind {
            S::Block(_) | S::If { .. } | S::While { .. } | S::DoWhile { .. } | S::For { .. }
            | S::Switch { .. } | S::Checked(_) | S::Unchecked(_) | S::Labeled { .. }
            | S::Try { .. } => {
                statement.children().into_iter().find_map(Self::pending_iterator_statement)
            }
            S::Local { .. } | S::LocalFunction(_) | S::Yield(..) | S::Expression(_) | S::Empty | S::Throw(_)
            | S::Break | S::Continue | S::Goto(_) | S::GotoSwitch(_) => None,
            S::Lock { .. } | S::Using { .. } => Some("iterators with using or lock statements"),
            S::ForEach { collection, body, .. } => match collection.ty {
                TypeSymbol::Array { rank: 1, .. } => Self::pending_iterator_statement(body),
                _ => Some("iterators with foreach loops"),
            },
            _ => Some("iterators with additional control flow"),
        }
    }

    /// A language error anywhere in the compilation takes precedence over an
    /// emission refusal. Report the refusal once for the entire body.
    pub(crate) fn iterator_refusal(&mut self, site: Span, form: &'static str) {
        let mut refusal = Diagnostic::new(
            DiagnosticKind::FeatureNotInThisBuild {
                feature: form.into(),
                permitted_by: self.language_version,
                instead: Feature::Iterators.instead(),
            },
            Span::empty_at(site.start),
        );
        refusal.phase = DiagnosticPhase::Emission;
        self.report(refusal);
    }

    /// Check each ref local and each implicit ref struct enumerator in a
    /// synchronous iterator (ECMA-334 7th ed 13.6.2.4,
    /// Ref local variable declarations, and 13.9.5, The foreach statement).
    /// The later feature is described in the C# 13.0 proposal, Allow ref and
    /// unsafe in iterators and async, Detailed design.
    pub(crate) fn gate_iterator_ref_or_unsafe(&mut self, span: Span) {
        if self.iterator.is_none() || self.current_method.as_ref().is_some_and(|method| method.is_async) {
            return;
        }
        self.report_iterator_ref_or_unsafe(span);
    }

    pub(super) fn report_iterator_ref_or_unsafe(&mut self, span: Span) {
        self.report(Diagnostic {
            kind: DiagnosticKind::FeatureRequiresLaterVersion {
                feature: "ref and unsafe in async and iterator methods".into(),
                required: "13.0".into(),
                current: self.language_version,
            },
            span,
            phase: DiagnosticPhase::Body,
        });
    }

    pub(crate) fn enter_iterator_try(&mut self, has_catch: bool) -> u32 {
        let outer = self.try_with_catch_depth;
        if has_catch {
            self.try_with_catch_depth += 1;
        }
        outer
    }

    pub(crate) fn exit_iterator_try(&mut self, outer: u32) {
        self.try_with_catch_depth = outer;
    }

    /// A finally clause forbids either form of yield. A try with catches
    /// forbids yielding a value anywhere in that statement, including in
    /// its handlers (ECMA-334 4th ed 15.14, The yield statement).
    fn check_yield_place(&mut self, has_value: bool, span: Span) {
        let kind = if self.finally_depth > 0 {
            DiagnosticKind::YieldInFinally
        } else if has_value && self.try_with_catch_depth > 0 {
            DiagnosticKind::YieldInTryWithCatch
        } else if has_value && self.in_catch() {
            DiagnosticKind::YieldInCatch
        } else {
            return;
        };
        self.report(Diagnostic::new(kind, span));
    }

    /// Both generic interfaces supply their element type. Both nongeneric
    /// interfaces yield object (ECMA-334 4th ed 26.1.3, Yield type).
    fn yield_type(&self) -> Option<TypeSymbol> {
        let result = &self.current_method.as_ref()?.return_type;
        if self.iterator_result(result) != IteratorResult::Synchronous {
            return None;
        }
        Some(match result {
            TypeSymbol::Instantiation { arguments, .. } => arguments[0].clone(),
            _ => TypeSymbol::Special(SpecialType::Object),
        })
    }

    /// Bind the implicit conversion as part of the expression that runs on
    /// this step (ECMA-334 4th ed 15.14, The yield statement).
    fn convert_yield_value(&mut self, expr: &Expr) -> BoundExpr {
        let Some(target) = self.iterator.as_ref().and_then(|it| it.yield_type.clone()) else {
            return self.bind_expression(expr);
        };
        let operand = without_parentheses(expr);
        let value = if let ExprKind::Tuple { elements } = &operand.kind {
            // Only a tuple type supplies element types (ECMA-334 7th ed
            // 10.2.13, Implicit tuple conversions). For boxing, construct
            // the tuple with its own element types first.
            let tuple = crate::conversion::nullable_underlying(&target).unwrap_or(&target);
            if is_value_tuple(tuple) {
                self.bind_tuple_toward(elements, tuple, operand)
            } else {
                self.bind_tuple_expression(elements)
            }
        } else if let Some(value) = self.bind_target_typed(operand, &target) {
            return value;
        } else {
            self.bind_convertible(expr)
        };
        if let Some(kind) = self.yield_conversion_error(&value, &target) {
            self.report(Diagnostic::new(kind, operand.span));
            return value;
        }
        self.convert_at(value, expr, &target)
    }

    /// A void call produces no value to cast (ECMA-334 4th ed 14.1,
    /// Expression classifications). For a value, an explicit conversion
    /// can use an operator as well as a predefined cast (ECMA-334 4th ed
    /// 13.4.4, User-defined explicit conversions).
    fn yield_conversion_error(&self, value: &BoundExpr, target: &TypeSymbol) -> Option<DiagnosticKind> {
        let from = &value.ty;
        if target.is_error() || from.is_error() || matches!(value.kind, BoundExprKind::TypeReference(_)) {
            return None;
        }
        if from.is_void() {
            return Some(DiagnosticKind::NoImplicitConversion {
                from: from.to_string().into(),
                to: target.to_string().into(),
            });
        }
        if !self.assignable(value, target)
            && !crate::conversion::can_cast(&self.model, from, target)
            && matches!(
                self.find_user_conversion(from, target, "op_Explicit", true, self.conversion_constant(value)),
                Ok(Some(_))
            )
        {
            return Some(DiagnosticKind::ExplicitConversionExists {
                from: from.to_string().into(),
                to: target.to_string().into(),
            });
        }
        None
    }

    pub(crate) fn bind_yield(&mut self, value: Option<&Expr>, span: Span) -> BoundStmtKind {
        if self.in_lambda() {
            self.report(Diagnostic::new(DiagnosticKind::YieldInLambda, span));
        } else if self.iterator.is_none() {
            if self.language_version.supports(Feature::Iterators) {
                self.iterator_refusal(span, "standalone yield statements");
            } else {
                self.gate_feature(Feature::Iterators, Span::empty_at(span.start));
            }
            return BoundStmtKind::Error;
        }
        self.check_yield_place(value.is_some(), span);
        let operand = value.map_or(span, |expr| without_parentheses(expr).span);
        BoundStmtKind::Yield(value.map(|expr| self.convert_yield_value(expr)), operand)
    }
}
