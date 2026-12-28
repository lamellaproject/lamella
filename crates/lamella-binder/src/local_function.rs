//! Local functions (C# 7.0, ECMA-334 7th ed 13.6.4): the binder's half.
//!
//! A local function is a method declared inside a block. Its name is in scope throughout the
//! block -- before the declaration as well as after it -- so every local function of a block is
//! declared, signature and all, when the block opens, and each body is bound where it is written,
//! with what it reads from the enclosing function recorded as it binds. Where the function finally
//! lives (a static method, an instance method of the enclosing type, or a method of a display
//! class) is decided after the whole method is bound, by [`crate::closure`], because it depends on
//! every call, conversion and lambda in the method.

use crate::bound::{Binder, BoundExpr, BoundExprKind, Capture, MethodReference, ScopeId};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::statement::{BoundStmt, BoundStmtKind};
use crate::symbols::{Accessibility, MethodSymbol, ParameterInfo, ParameterMode};
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use lamella_syntax::ast::{
    Literal, LocalFunction, Modifier, ParameterModifier, Stmt, StmtKind, TypeRefKind,
};
use lamella_syntax::span::Span;
use lamella_syntax::version::Feature;

/// A local function's identity: unique within a compilation, increasing in the order the
/// declarations are reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalFunctionId(pub u32);

/// The prefix of the name a reference to a local function carries in the bound tree.
///
/// Unspellable in C# -- no identifier begins with `<` -- so no source method can be mistaken for
/// one, and none survives the lowering, which replaces every reference.
const REFERENCE_PREFIX: &str = "<local function>";

impl LocalFunctionId {
    /// The name a [`MethodReference`] to this function carries until the lowering names it.
    #[must_use]
    pub fn reference_name(self) -> Box<str> {
        format!("{REFERENCE_PREFIX}{}", self.0).into()
    }

    /// The function a reference name names, or `None` for every ordinary method name.
    #[must_use]
    pub fn from_reference_name(name: &str) -> Option<LocalFunctionId> {
        name.strip_prefix(REFERENCE_PREFIX)?
            .parse()
            .ok()
            .map(LocalFunctionId)
    }

    /// The function `method` calls or converts, or `None` when it is an ordinary method.
    #[must_use]
    pub fn of(method: &MethodReference) -> Option<LocalFunctionId> {
        LocalFunctionId::from_reference_name(&method.name)
    }
}

/// A bound local function declaration: the payload of [`BoundStmtKind::LocalFunction`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundLocalFunction {
    /// Its identity, which every reference to it carries.
    pub id: LocalFunctionId,
    /// The name the source gave it, which its metadata name spells.
    pub name: Box<str>,
    /// The name's span, where a diagnostic about the function itself is reported.
    pub name_span: Span,
    /// The parameters, named as written and typed as read in the body: a `ref int` parameter is
    /// `int` here, and [`Self::parameter_modes`] says it is passed by reference.
    pub parameters: Vec<(Box<str>, TypeSymbol)>,
    /// How each parameter is passed, parallel to [`Self::parameters`].
    pub parameter_modes: Vec<ParameterMode>,
    /// Each parameter's folded default argument, parallel to [`Self::parameters`].
    pub defaults: Vec<Option<Literal>>,
    /// Whether the last parameter is a `params` array.
    pub is_params: bool,
    /// The return type.
    pub return_type: TypeSymbol,
    /// The bound body; an expression body is the block it means.
    pub body: Box<BoundStmt>,
    /// The locals and parameters of enclosing functions the body reads, in first-seen order,
    /// with those of every lambda and local function nested in it.
    pub captures: Vec<Capture>,
    /// Whether the body, or anything nested in it, reads `this`.
    pub captures_this: bool,
    /// How many of `captures` precede the first read of `this`, when it reads `this`.
    pub this_position: Option<usize>,
    /// The local functions declared outside this one that its body calls or converts, nested
    /// functions included, in first-seen order. Not itself: a recursive call captures nothing.
    pub captured_functions: Vec<LocalFunctionId>,
    /// The scope the declaration was written in.
    pub declared_in: Option<ScopeId>,
    /// The scope its parameters were declared in -- the function's own outermost scope.
    pub body_scope: Option<ScopeId>,
    /// Whether it was declared `static`, so it captures nothing (C# 8.0).
    pub is_static: bool,
    /// Whether it was declared `async`, so its body runs as a state machine and it returns before
    /// the body ends (ECMA-334 7th ed 15.15, Async Functions).
    pub is_async: bool,
    /// Whether the binder found a yield in this function's own body.
    pub is_iterator: bool,
    /// The lifted method needs the declared permission as well as the reference type.
    pub returns_readonly_ref: bool,
}

/// A local function as the block that declares it sees it: the signature its calls bind against.
#[derive(Debug, Clone)]
pub(crate) struct LocalFunctionSymbol {
    pub(crate) id: LocalFunctionId,
    pub(crate) name: Box<str>,
    /// The declaration statement's span, which identifies the declaration.
    pub(crate) declaration: Span,
    /// The name's span.
    pub(crate) name_span: Span,
    /// The scope it is declared in: the block it is in scope throughout.
    pub(crate) scope: ScopeId,
    /// Its signature as overload resolution sees it, named by [`LocalFunctionId::reference_name`].
    pub(crate) method: MethodSymbol,
    /// Each parameter as the body reads it.
    pub(crate) parameters: Vec<(Box<str>, TypeSymbol)>,
    pub(crate) is_static: bool,
    pub(crate) is_async: bool,
    /// Whether anything refers to it -- itself included, measured (`CS8321`).
    pub(crate) used: bool,
}

/// Every local function declared directly in `statements`, in source order, with the span of its
/// declaration statement.
///
/// **A USING DECLARATION'S BODY IS THE SAME BLOCK.** The parser represents `using var x = e;
/// rest...` as a using statement whose body is the rest of the block, but C# declares `x` -- and
/// any local function after it -- in the block itself, so a call written before the `using` must
/// find a function declared after it (dotnet/iot's samples do exactly that, in the resource's own
/// initializer).
fn block_local_functions<'a>(statements: &'a [Stmt], found: &mut Vec<(&'a LocalFunction, Span)>) {
    for statement in statements {
        match &statement.kind {
            StmtKind::LocalFunction(function) => found.push((function, statement.span)),
            StmtKind::Using {
                body,
                declaration: true,
                ..
            } => {
                if let StmtKind::Block(rest) = &body.kind {
                    block_local_functions(rest, found);
                }
            }
            _ => {}
        }
    }
}

/// Every `const` local declaration written directly in the block whose statements these are, with its statement's span,
/// in source order. A using declaration's body is part of its block, as it is for [`block_local_functions`].
fn block_constants<'a>(
    statements: &'a [Stmt],
    found: &mut Vec<(&'a lamella_syntax::ast::TypeRef, &'a [lamella_syntax::ast::VariableDeclarator], Span)>,
) {
    for statement in statements {
        match &statement.kind {
            StmtKind::LocalDeclaration {
                ty,
                declarators,
                is_const: true,
            } => found.push((ty, declarators.as_slice(), statement.span)),
            StmtKind::Using {
                body,
                declaration: true,
                ..
            } => {
                if let StmtKind::Block(rest) = &body.kind {
                    block_constants(rest, found);
                }
            }
            _ => {}
        }
    }
}

impl Binder {
    /// Declares every local function written directly in the block whose statements these are, in
    /// the scope the block has just opened (13.6.4: in scope throughout the block).
    ///
    pub(crate) fn declare_local_functions(&mut self, statements: &[Stmt]) {
        // A block records its output variables before its functions are declared. The sections of
        // a switch are not one statement list, so `declare_switch_local_functions` records none.
        if let Some(scope) = self.innermost_scope_id() {
            self.collect_block_outputs(scope, statements);
        }
        self.declare_local_functions_of(&[statements]);
    }

    /// Declares every local function written directly in a section of a switch, in the scope the switch has just opened.
    /// A declaration written directly in a section's statement list belongs to the enclosing switch block (ECMA-334 7th
    /// ed 7.3, Declarations), and a local function is in scope throughout the block that declares it, before its
    /// declaration too (13.6.4, Local function declarations), so a call in any section of the switch reaches it.
    pub(crate) fn declare_switch_local_functions(&mut self, sections: &[lamella_syntax::ast::SwitchSection]) {
        let lists: Vec<&[Stmt]> = sections.iter().map(|section| section.statements.as_slice()).collect();
        self.declare_local_functions_of(&lists);
    }

    /// [`Self::declare_local_functions`] for a block written as several statement lists, in source order.
    fn declare_local_functions_of(&mut self, lists: &[&[Stmt]]) {
        self.remember_query_conflicts(lists);
        let mut found = Vec::new();
        let mut constants = Vec::new();
        for statements in lists {
            block_local_functions(statements, &mut found);
            block_constants(statements, &mut constants);
        }
        let Some(scope) = self.innermost_scope_id() else {
            return;
        };
        for (function, declaration) in found {
            if self
                .local_functions
                .iter()
                .any(|declared| declared.declaration == declaration)
            {
                continue;
            }
            if self
                .local_functions
                .iter()
                .any(|declared| declared.scope == scope && declared.name == function.name)
            {
                self.duplicate_local_functions.push(declaration);
                continue;
            }
            let preceding: Vec<(&lamella_syntax::ast::TypeRef, &[lamella_syntax::ast::VariableDeclarator])> =
                if function.parameters.iter().any(|parameter| parameter.default_value.is_some()) {
                    constants
                        .iter()
                        .filter(|(_, _, at)| at.end <= declaration.start)
                        .map(|&(ty, declarators, _)| (ty, declarators))
                        .collect()
                } else {
                    Vec::new()
                };
            if !preceding.is_empty() {
                self.declare_scratch_constants(&preceding);
            }
            let symbol = if function.modifiers.contains(&Modifier::Unsafe) {
                self.with_unsafe_region(declaration, |binder| {
                    binder.local_function_symbol(function, declaration, scope)
                })
            } else {
                self.local_function_symbol(function, declaration, scope)
            };
            // A local function has the same signature rules as a method
            // (ECMA-334 7th ed 13.6.4, Local function declarations).
            for (parameter, (_, ty)) in function.parameters.iter().zip(&symbol.parameters) {
                self.check_static_parameter_type(ty, parameter.ty.span);
            }
            if self.language_version() < lamella_syntax::version::LanguageVersion::CSharp8
                && let Some(name) = self.invalid_static_signature_type(&symbol.method.return_type)
            {
                self.report(Diagnostic::new(DiagnosticKind::StaticReturnType(name), function.name_span));
            }
            if !preceding.is_empty() {
                self.exit_scope();
            }
            self.local_functions.push(symbol);
        }
    }

    /// Opens a scope that declares `constants`, `const` locals of the block a local function is declared in, each with
    /// the value its initializer folds to, in order. A local function's signature is resolved when its block opens,
    /// before the block declares any of its locals, so without them a default value that names a constant written
    /// before the function could not bind (ECMA-334 7th ed 7.7, Scopes). Their diagnostics are dropped, since the block
    /// reports them when it reaches their statements. The caller closes the scope, which evicts the constants.
    fn declare_scratch_constants(
        &mut self,
        constants: &[(&lamella_syntax::ast::TypeRef, &[lamella_syntax::ast::VariableDeclarator])],
    ) {
        let mark = self.diagnostic_count();
        self.enter_scope();
        for &(ty, declarators) in constants {
            let declared = self.resolve_type_ref(ty);
            for declarator in declarators {
                let value = declarator.initializer.as_ref().and_then(|initializer| {
                    let bound = self.bind_expression(initializer);
                    let converted = self.convert(bound, &declared);
                    self.constant_value(&converted)
                });
                self.declare_const_local(&declarator.name, value, declared.clone());
            }
        }
        self.truncate_diagnostics(mark);
    }

    /// The signature of `function`, resolved in the scope that declares it.
    fn local_function_symbol(
        &mut self,
        function: &LocalFunction,
        declaration: Span,
        scope: ScopeId,
    ) -> LocalFunctionSymbol {
        let id = LocalFunctionId(self.next_local_function_id);
        self.next_local_function_id += 1;
        let entered = self.enter_type_parameters(&function.type_parameters, &function.constraints);
        let return_type = self.resolve_type_ref(&function.return_type);
        let enclosing = self.current_type_or_error();
        let mut signature = Vec::new();
        let mut parameter_info = Vec::new();
        let mut parameters = Vec::new();
        let mut seen_optional = false;
        for (index, parameter) in function.parameters.iter().enumerate() {
            let ty = self.resolve_type_ref(&parameter.ty);
            let mode = match parameter.modifier {
                Some(ParameterModifier::Ref) => ParameterMode::Ref,
                Some(ParameterModifier::Out) => ParameterMode::Out,
                Some(ParameterModifier::In) => ParameterMode::In,
                _ => ParameterMode::Value,
            };
            let judged = crate::program::check_default_shape(self, parameter, &mut seen_optional);
            let default = parameter.default_value.as_ref().and_then(|value| {
                let mark = self.diagnostic_count();
                let (bound, failed) = self.bind_parameter_default(&enclosing, &ty, value);
                if !failed && judged.is_some() {
                    crate::program::check_default_value(self, parameter, index == 0, value, &bound, &ty);
                }
                let refused = judged.is_some()
                    && self.diagnostics()[mark..].iter().any(|diagnostic| {
                        diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
                    });
                self.parameter_default_value(&bound, &ty).or_else(|| {
                    refused.then(|| crate::declaration::default_value_literal(&parameter.ty))
                })
            });
            signature.push(match mode {
                ParameterMode::Value => ty.clone(),
                ParameterMode::In | ParameterMode::Ref | ParameterMode::Out => TypeSymbol::ByRef(Box::new(ty.clone())),
            });
            parameter_info.push(ParameterInfo {
                expansion: None,
                is_receiver: false,
                name: parameter.name.clone(),
                mode,
                default,
                default_type: None,
                caller: None,
            });
            parameters.push((parameter.name.clone(), ty));
        }
        self.exit_type_parameters(entered);
        let is_params = function
            .parameters
            .last()
            .is_some_and(|parameter| parameter.modifier == Some(ParameterModifier::Params));
        LocalFunctionSymbol {
            id,
            name: function.name.clone(),
            declaration,
            name_span: function.name_span,
            scope,
            method: MethodSymbol {
                is_accessor: false,
                is_operator: false,
                name: id.reference_name(),
                return_type,
                return_required_modifiers: crate::bound::reference_results::local_return_modifiers(&function.return_type),
                parameters: signature,
                parameter_info,
                is_static: true,
                is_params,
                is_vararg: false,
                is_virtual: false,
                is_abstract: false,
                is_override: false,
                is_sealed: false,
                accessibility: Accessibility::Private,
                conditional: Vec::new(),
                sets_required_members: false,
                uninstantiated_parameters: None,
                type_parameters: crate::TypeParameterOwner::source_method(self.source_unit, &function.type_parameters),
                explicit_interface: None,
                type_parameter_constraints: Vec::new(),
            },
            parameters,
            is_static: function.modifiers.contains(&Modifier::Static),
            is_async: function.modifiers.contains(&Modifier::Async),
            used: false,
        }
    }

    /// Whether the block being bound, or one around it, declares a local function. One can read and write the locals of
    /// the blocks around it, those that are declared after the code being bound too.
    pub(crate) fn local_functions_are_in_scope(&self) -> bool {
        let open = self.open_scope_id_list();
        self.local_functions.iter().any(|function| open.contains(&function.scope))
    }

    /// The local function `name` resolves to here, with the depth of the scope that declares it,
    /// or `None`. Innermost first, as a local's name resolves.
    pub(crate) fn local_function_in_scope(&self, name: &str) -> Option<(usize, LocalFunctionId)> {
        let open = self.open_scope_id_list();
        open.iter().enumerate().rev().find_map(|(depth, scope)| {
            self.local_functions
                .iter()
                .find(|function| function.scope == *scope && &*function.name == name)
                .map(|function| (depth, function.id))
        })
    }

    /// The method group a reference to local function `id` binds to, recording the reference: a
    /// use for `CS8321`, and a capture of the function by every enclosing function it is declared
    /// outside of.
    pub(crate) fn local_function_group(&mut self, id: LocalFunctionId, depth: usize) -> BoundExpr {
        if let Some(function) = self.local_functions.iter_mut().find(|f| f.id == id) {
            function.used = true;
        }
        self.note_function_capture(id, depth);
        let receiver_type = self.current_type_or_error();
        BoundExpr {
            kind: BoundExprKind::MethodGroup {
                receiver_is_explicit: false,
                receiver: Box::new(BoundExpr {
                    kind: BoundExprKind::TypeReference(receiver_type.clone()),
                    ty: receiver_type,
                }),
                name: id.reference_name(),
            },
            ty: TypeSymbol::Error,
        }
    }

    /// The one candidate a local function's method group holds, when `name` is a reference name.
    pub(crate) fn local_function_candidate(&self, name: &str) -> Option<MethodSymbol> {
        let id = LocalFunctionId::from_reference_name(name)?;
        self.local_functions
            .iter()
            .find(|function| function.id == id)
            .map(|function| function.method.clone())
    }

    /// Binds a local function's declaration statement: its body, bound here in the scope it is
    /// written in, with what it captures recorded.
    pub(crate) fn bind_local_function(&mut self, function: &LocalFunction, span: Span) -> BoundStmtKind {
        if function.modifiers.contains(&Modifier::Unsafe) {
            self.with_unsafe_region(span, |binder| binder.bind_local_function_body(function, span))
        } else {
            self.bind_local_function_body(function, span)
        }
    }

    /// [`Self::bind_local_function`] in the context its modifiers give it.
    fn bind_local_function_body(&mut self, function: &LocalFunction, span: Span) -> BoundStmtKind {
        let Some(symbol) = self
            .local_functions
            .iter()
            .find(|declared| declared.declaration == span)
            .cloned()
        else {
            if self.duplicate_local_functions.contains(&span) {
                self.report(Diagnostic::new(
                    DiagnosticKind::DuplicateLocal {
                        name: function.name.clone(),
                    },
                    function.name_span,
                ));
            }
            return BoundStmtKind::Empty;
        };
        if !function.type_parameters.is_empty() {
            self.gate_feature(Feature::GenericLocalFunction, function.name_span);
        } else if self.has_type_parameters_in_scope() {
            self.gate_feature(Feature::LocalFunctionInGenericScope, function.name_span);
        }
        if symbol.is_async {
            self.gate_feature(Feature::AsyncLocalFunction, function.name_span);
            self.check_async_local_function_signature(function, &symbol);
        }
        if function.modifiers.contains(&Modifier::Extern) {
            self.gate_feature(Feature::ExternLocalFunction, function.name_span);
        }
        // A yield in a ref body gets CS8154 from the signature check
        // (ECMA-334 7th ed 13.15, The yield statement).
        if matches!(function.return_type.kind, TypeRefKind::ByRef { is_readonly: true, .. })
            && (symbol.is_async || !function.body.as_ref().is_some_and(|body| body.first_yield().is_some()))
        {
            self.gate_feature(Feature::ReadOnlyRefLocalFunction, function.name_span);
        }
        if function.modifiers.contains(&Modifier::Unsafe) && self.unsafe_option_missing() {
            self.report(Diagnostic::new(
                DiagnosticKind::UnsafeCodeRequiresOption,
                function.name_span,
            ));
        }
        if self.local_in_current_scope(&function.name) {
            self.report(Diagnostic::new(
                DiagnosticKind::DuplicateLocal {
                    name: function.name.clone(),
                },
                function.name_span,
            ));
        }
        let Some(body) = &function.body else {
            if !function.modifiers.contains(&Modifier::Extern) {
                self.report(Diagnostic::new(
                    DiagnosticKind::LocalFunctionMissingBody {
                        signature: self.local_function_signature(&symbol),
                    },
                    function.name_span,
                ));
            }
            return BoundStmtKind::LocalFunction(Box::new(self.bodiless_local_function(&symbol, span)));
        };
        let declared_in = self.innermost_scope_id();
        let entered = self.enter_type_parameters(&function.type_parameters, &function.constraints);
        self.enter_scope();
        let body_scope = self.innermost_scope_id();
        if let Some(scope) = body_scope {
            self.mark_function_scope(scope);
        }
        self.push_function_frame(Some(symbol.id), symbol.is_static);
        for ((name, ty), parameter) in symbol.parameters.iter().zip(&function.parameters) {
            self.check_nested_parameter_name(name, parameter.name_span);
            self.declare_local(name, ty.clone());
        }
        let outer = self.enter_local_function_body(function, &symbol);
        if !symbol.is_async && !function.parameters.is_empty() && body.first_yield().is_some() {
            self.check_iterator_parameters(&function.parameters, body);
        }
        let (bound, is_iterator) = self.bind_possible_iterator(&function.name, body);
        self.exit_local_function_body(outer);
        if is_iterator && !symbol.is_async {
            self.check_iterator_signature(
                &symbol.method.return_type, self.local_function_signature(&symbol), function.name_span,
                &function.modifiers,
            );
        }
        let frame = self.pop_function_frame();
        self.exit_scope();
        self.exit_type_parameters(entered);
        let return_type = &symbol.method.return_type;
        let returns_value = if symbol.is_async {
            self.task_has_result(return_type)
        } else {
            !return_type.is_void() && !return_type.is_error()
        };
        if returns_value && !is_iterator && !crate::flow::method_body_always_exits(&bound, self.model()) {
            self.report(Diagnostic::new(
                DiagnosticKind::NotAllPathsReturn {
                    method: self.local_function_signature(&symbol),
                },
                function.name_span,
            ));
        }
        self.report_reference_captures(&frame.captures, &frame.capture_spans, &frame.repeated_capture_uses);
        let labels = crate::flow::check_labels(&bound);
        self.extend_diagnostics(labels);
        let function = BoundLocalFunction {
            id: symbol.id,
            name: symbol.name.clone(),
            name_span: symbol.name_span,
            parameters: symbol.parameters.clone(),
            parameter_modes: symbol
                .method
                .parameter_info
                .iter()
                .map(|info| info.mode)
                .collect(),
            defaults: symbol
                .method
                .parameter_info
                .iter()
                .map(|info| info.default.clone())
                .collect(),
            is_params: symbol.method.is_params,
            return_type: symbol.method.return_type.clone(),
            body: Box::new(bound),
            captures: frame.captures,
            captures_this: frame.captures_this,
            this_position: frame.this_position,
            captured_functions: frame.captured_functions,
            declared_in,
            body_scope,
            is_static: symbol.is_static,
            is_async: symbol.is_async,
            is_iterator,
            returns_readonly_ref: !symbol.method.return_required_modifiers.is_empty(),
        };
        self.method_local_functions.push(function.clone());
        BoundStmtKind::LocalFunction(Box::new(function))
    }

    /// The declaration of a function written with no body, as the analyses over the method see it.
    fn bodiless_local_function(&self, symbol: &LocalFunctionSymbol, span: Span) -> BoundLocalFunction {
        BoundLocalFunction {
            id: symbol.id,
            name: symbol.name.clone(),
            name_span: symbol.name_span,
            parameters: symbol.parameters.clone(),
            parameter_modes: symbol.method.parameter_info.iter().map(|info| info.mode).collect(),
            defaults: symbol.method.parameter_info.iter().map(|info| info.default.clone()).collect(),
            is_params: symbol.method.is_params,
            return_type: symbol.method.return_type.clone(),
            body: Box::new(BoundStmt {
                kind: BoundStmtKind::Block(Vec::new()),
                span,
            }),
            captures: Vec::new(),
            captures_this: false,
            this_position: None,
            captured_functions: Vec::new(),
            declared_in: self.innermost_scope_id(),
            body_scope: None,
            is_static: symbol.is_static,
            is_async: symbol.is_async,
            is_iterator: false,
            returns_readonly_ref: !symbol.method.return_required_modifiers.is_empty(),
        }
    }

    /// Checks an async local function's return type and parameters, as an async method's are
    /// checked (ECMA-334 7th ed 15.15.1, General): it returns `void`, `Task` or `Task<T>`, and it
    /// has no `ref`, `out` or `in` parameter and no parameter of a ref struct type, because its
    /// body keeps the parameters after it has returned to its caller.
    fn check_async_local_function_signature(&mut self, function: &LocalFunction, symbol: &LocalFunctionSymbol) {
        let return_type = &symbol.method.return_type;
        if function.body.as_ref().is_some_and(|body| body.first_yield().is_some()) {
            self.check_async_iterator(return_type, self.local_function_signature(symbol), function.name_span);
            return;
        }
        let returns_a_task = return_type.is_void()
            || crate::bound::is_system_task(return_type)
            || crate::bound::is_system_task_of_t(return_type);
        if !returns_a_task && self.names_a_known_type(return_type) {
            self.check_task_declaration(return_type, function.name_span, function.body.as_ref());
        }
        for (parameter, (_, ty)) in function.parameters.iter().zip(&symbol.parameters) {
            let by_reference = matches!(
                parameter.modifier,
                Some(ParameterModifier::In | ParameterModifier::Ref | ParameterModifier::Out)
            );
            if by_reference {
                self.report(Diagnostic::new(DiagnosticKind::AsyncByRefParameter, parameter.name_span));
            }
            if crate::conversion::is_by_ref_like(self.model(), ty) {
                self.report(Diagnostic::new(
                    DiagnosticKind::AsyncByRefLikeParameter { ty: ty.to_string().into() },
                    parameter.name_span,
                ));
            }
        }
    }

    /// The function as csc renders it in a diagnostic: its name and parameter types, `F(bool)`.
    pub(crate) fn local_function_signature(&self, symbol: &LocalFunctionSymbol) -> Box<str> {
        let mut text = String::from(&*symbol.name);
        text.push('(');
        for (index, ty) in symbol.method.parameters.iter().enumerate() {
            if index > 0 {
                text.push_str(", ");
            }
            match ty {
                TypeSymbol::ByRef(inner) => {
                    let mode = match symbol.method.parameter_mode(index) {
                        Some(ParameterMode::Out) => "out ",
                        Some(ParameterMode::In) => "in ",
                        _ => "ref ",
                    };
                    text.push_str(mode);
                    text.push_str(&inner.to_string());
                }
                other => text.push_str(&other.to_string()),
            }
        }
        text.push(')');
        text.into()
    }

    /// Check whether a local function converted to a delegate, reached from a lambda, declared
    /// `async` or written as an iterator captures a variable of a nested scope, itself or through
    /// the local functions it calls, whose variables it must keep alive as well. Where the feature
    /// for delegates and async functions is provided, only an iterator is refused for it.
    ///
    /// Run once the method is bound, because a conversion may follow the declaration.
    pub(crate) fn gate_local_function_closures(&mut self, first: u32) {
        let feature = Feature::LocalFunctionDelegateNestedCapture;
        let lowered = feature.gate_against(self.language_version()).is_none();
        let converted = self.converted_local_functions.borrow().clone();
        let functions = &self.method_local_functions;
        let mut refused = Vec::new();
        for root in functions.iter().filter(|f| f.id.0 >= first) {
            let async_or_delegate = root.is_async
                || converted.contains(&root.id)
                || self.lambda_captured_local_functions.contains(&root.id);
            if !(async_or_delegate && !lowered) && !root.is_iterator {
                continue;
            }
            let mut seen = alloc::vec![root.id];
            let mut pending = alloc::vec![root];
            let mut nested = false;
            while let Some(function) = pending.pop() {
                if function
                    .captures
                    .iter()
                    .any(|capture| !self.is_method_body_scope(capture.scope))
                {
                    nested = true;
                    break;
                }
                for callee in &function.captured_functions {
                    if !seen.contains(callee) {
                        seen.push(*callee);
                        if let Some(target) = functions.iter().find(|f| f.id == *callee) {
                            pending.push(target);
                        }
                    }
                }
            }
            if nested {
                refused.push((root.id, root.name_span, async_or_delegate));
            }
        }
        // A nested function finishes binding before its enclosing function.
        // Report the diagnostics in declaration order.
        refused.sort_unstable_by_key(|&(id, ..)| id);
        for (_, span, async_or_delegate) in refused {
            if async_or_delegate && !lowered {
                self.gate_feature(feature, span);
            } else {
                self.iterator_refusal(
                    span, "iterator local function capturing a variable from a nested scope",
                );
            }
        }
    }

    /// `CS8321` for each local function declared since `first` that nothing referred to, in
    /// declaration order.
    pub(crate) fn unused_local_functions(&self, first: u32) -> Vec<LocalFunctionId> {
        self.local_functions
            .iter()
            .filter(|function| function.id.0 >= first && !function.used)
            .map(|function| function.id)
            .collect()
    }
}
