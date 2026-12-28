//! Check an async function's declared task and the builder that creates it
//! (ECMA-334 7th ed 15.15.1, General, and 15.15.2, Task-type builder pattern).

use super::{
    AnonymousFunctionBody, Binder, BoundExpr, Diagnostic, DiagnosticKind, Feature, LambdaReturn,
    LanguageVersion, MethodContext, Span, TypeSymbol,
};
use crate::diagnostic::DiagnosticPhase;
use crate::program::named_symbol;
use crate::special::SpecialType;
use crate::symbols::{Accessibility, MethodSymbol, ParameterMode, TypeKind, mangled_arity, unmangled_type_name};
use crate::task_types::{NAMESPACE, TaskType, classify_task};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use lamella_syntax::ast::{Expr, ExprKind, LambdaBody, Member, Stmt};

mod constraints;
mod lowering;
mod overrides;

pub(super) use overrides::MethodBuilder;

// Trial conversions restore this table when they leave scope. Only the
// selected delegate needs a builder, and its errors cannot affect the choice.
#[derive(Clone, Debug, Default)]
pub(super) struct TaskLambdaChecks {
    builders: Vec<Diagnostic>,
    returns: BTreeMap<Span, (usize, Box<str>)>,
}

impl Binder {
    pub(super) fn returns_a_task(&self, ty: &TypeSymbol) -> bool {
        super::is_system_task(ty) || super::is_system_task_of_t(ty)
            || classify_task(self.model(), self.language_version(), ty).is_some()
    }

    pub(crate) fn check_async_method_return(&mut self, member: &Member, ty: &TypeSymbol) {
        if let Member::Method { name_span, body, .. } = member
            && !self.method_builders.contains_key(name_span)
        {
            self.check_method_task_type(ty, *name_span, body.as_ref());
        }
    }

    fn check_method_task_type(&mut self, ty: &TypeSymbol, name: Span, body: Option<&Stmt>) {
        if let Some(body) = body && self.task_has_result(ty) {
            self.task_method_names.insert(body.span.start, (self.diagnostics.len(), name));
        }
        self.check_task_declaration(ty, name, body);
    }

    // Flow analysis reports a missing return at the block. The declaration
    // supplies the name to underline. The lambda's delegate supplies the task
    // name in a return error. Byte offsets belong to this source file alone.
    pub(crate) fn finish_task_diagnostics(&mut self) {
        self.finish_method_builders();
        self.diagnostics.append(&mut self.task_lambdas.builders);
        if self.task_method_names.is_empty() && self.task_lambdas.returns.is_empty() {
            return;
        }
        for (index, diagnostic) in self.diagnostics.iter_mut().enumerate() {
            if matches!(diagnostic.kind, DiagnosticKind::NotAllPathsReturn { .. })
                && let Some(&(first, name)) = self.task_method_names.get(&diagnostic.span.start)
                && index >= first
            {
                diagnostic.span = name;
            }
            if let Some((first, task)) = self.task_lambdas.returns.get(&diagnostic.span)
                && index >= *first
            {
                diagnostic.kind = match &diagnostic.kind {
                    DiagnosticKind::AsyncReturnOfTask { result } => DiagnosticKind::ReturnedTaskInsteadOfResult {
                        task: task.clone(),
                        result: result.clone(),
                    },
                    DiagnosticKind::AsyncLambdaReturnsValueToTask => {
                        DiagnosticKind::UnexpectedLambdaTaskResult(task.clone())
                    }
                    _ => continue,
                };
            }
        }
        self.task_method_names.clear();
        self.task_lambdas.returns.clear();
    }

    // The result supplies the target type even before a return expression
    // has a type of its own (ECMA-334 7th ed 15.6.11, Method body).
    pub(super) fn effective_value<'a>(&'a self, method: &'a MethodContext) -> &'a TypeSymbol {
        if method.is_async
            && let Some(task) = classify_task(self.model(), self.language_version(), &method.return_type)
        {
            return task.result.unwrap_or(&TypeSymbol::Special(SpecialType::Void));
        }
        method.return_value_type()
    }

    pub(crate) fn task_has_result(&self, ty: &TypeSymbol) -> bool {
        self.projected_task_result(ty).is_some()
    }

    pub(super) fn projected_task_result<'ty>(&self, ty: &'ty TypeSymbol) -> Option<&'ty TypeSymbol> {
        super::task_result(ty).or_else(|| classify_task(self.model(), self.language_version(), ty)?.result)
    }

    // Compare the inferred result even when the two task definitions differ
    // (ECMA-334 7th ed 12.6.4.6, Exactly matching expression).
    pub(super) fn matches_task_output(&self, lambda: &Expr, output: &TypeSymbol, target: &TypeSymbol) -> bool {
        if output == target {
            return true;
        }
        if !matches!(lambda.kind, ExprKind::Lambda { is_async: true, .. }) {
            return false;
        }
        let Some(task) = classify_task(self.model(), self.language_version(), target) else {
            return false;
        };
        match task.result {
            Some(result) => super::task_result(output) == Some(result),
            None => super::is_system_task(output),
        }
    }

    pub(super) fn check_lambda_task(
        &mut self,
        ty: &TypeSymbol,
        is_async: bool,
        body: &AnonymousFunctionBody<'_>,
        arrow: Span,
    ) -> LambdaReturn {
        let site = match body {
            AnonymousFunctionBody::Lambda(LambdaBody::Expression(expr)) => expr.span,
            AnonymousFunctionBody::Lambda(LambdaBody::Block(block)) => block.span,
            AnonymousFunctionBody::Method(block) => block.span,
        };
        if is_async
            && let Some(task) = classify_task(self.model(), self.language_version(), ty)
        {
            let errors = self.builder_diagnostics(ty, &task, arrow, site);
            self.task_lambdas.builders.extend(errors);
        }
        let expression = matches!(body, AnonymousFunctionBody::Lambda(LambdaBody::Expression(_)));
        self.lambda_task_return(ty, is_async, None, expression.then_some(site))
    }

    // Both forms of a lambda have the result of the delegate's task
    // (ECMA-334 7th ed 10.7.1, General).
    pub(super) fn lambda_task_return(
        &mut self, ty: &TypeSymbol, is_async: bool, statement: Option<Span>, expression: Option<Span>,
    ) -> LambdaReturn {
        if is_async && let Some(task) = classify_task(self.model(), self.language_version(), ty) {
            let returns = task.result.cloned().map_or(LambdaReturn::Nothing, LambdaReturn::Value);
            let site = if task.result.is_some() { expression } else { statement };
            if let Some(site) = site {
                let name = self.short_type_display(ty);
                self.task_lambdas.returns.insert(site, (self.diagnostics.len(), name));
            }
            return returns;
        }
        LambdaReturn::of(ty, is_async)
    }

    pub(super) fn returns_resultless_task(&self, method: &MethodContext) -> bool {
        method.is_async && (super::is_system_task(&method.return_type)
            || classify_task(self.model(), self.language_version(), &method.return_type)
                .is_some_and(|task| task.result.is_none()))
    }

    // A task can itself convert to the result, for example by boxing to
    // object (ECMA-334 7th ed 13.10.5, The return statement).
    pub(super) fn check_custom_task_return(
        &mut self,
        method: &MethodContext,
        value: Option<&BoundExpr>,
        syntax: Option<&Expr>,
        span: Span,
    ) -> bool {
        if !method.is_async {
            return false;
        }
        let ty = &method.return_type;
        let Some(task) = classify_task(self.model(), self.language_version(), ty) else {
            return false;
        };
        let expression = syntax.map_or(span, |expr| expr.span);
        match (task.result, value) {
            (None, Some(expr)) if !expr.ty.is_error() => self.report(Diagnostic::new(
                DiagnosticKind::UnexpectedTaskResult {
                    method: method.name.clone(),
                    task: self.short_type_display(ty),
                },
                span,
            )),
            (None, _) => {}
            (Some(result), None) => self.report(Diagnostic::new(
                DiagnosticKind::ReturnValueRequired { ty: self.short_type_display(result) },
                span,
            )),
            (Some(result), Some(expr)) if &expr.ty == ty && !self.assignable(expr, result) => {
                self.report(Diagnostic::new(
                    DiagnosticKind::ReturnedTaskInsteadOfResult {
                        task: self.short_type_display(ty),
                        result: self.short_type_display(result),
                    },
                    expression,
                ));
            }
            (Some(result), Some(expr)) => self.check_assignable(expr, result, expression),
        }
        true
    }

    pub(crate) fn check_task_declaration(&mut self, ty: &TypeSymbol, name: Span, body: Option<&Stmt>) {
        let Some(task) = classify_task(self.model(), self.language_version(), ty) else {
            self.report(Diagnostic::new(DiagnosticKind::AsyncReturnType, name));
            return;
        };
        let site = body.map_or(name, |stmt| stmt.span);
        for error in self.builder_diagnostics(ty, &task, name, site) {
            self.report(error);
        }
    }

    fn builder_diagnostics(
        &self, ty: &TypeSymbol, task: &TaskType<'_, '_>, name: Span, site: Span,
    ) -> Vec<Diagnostic> {
        if let Err(errors) = self.check_task_builder(ty, task) {
            return errors.into_iter().map(|kind| {
                Diagnostic { kind, span: site, phase: DiagnosticPhase::Body }
            }).collect();
        }
        self.feature_error(Feature::CustomTaskType).into_iter().map(|kind| {
            Diagnostic { kind, span: name, phase: DiagnosticPhase::Emission }
        }).collect()
    }

    fn check_task_builder(&self, ty: &TypeSymbol, task: &TaskType<'_, '_>) -> Result<(), Vec<DiagnosticKind>> {
        let single = |kind| alloc::vec![kind];
        let builder = self.construct_builder(task).map_err(single)?;
        let info = self.model().get_by_symbol(&builder).ok_or_else(|| single(DiagnosticKind::AsyncReturnType))?;
        if !self.type_is_accessible_here(&builder)
            || (self.language_version() >= LanguageVersion::CSharp8 && task.accessibility != info.accessibility)
        {
            return Err(single(DiagnosticKind::AsyncReturnType));
        }
        // The seventh edition requires accessible members (ECMA-334 7th ed
        // 15.15.2, Task-type builder pattern).
        let visible = |access| access == Accessibility::Public
            || (self.language_version() < LanguageVersion::CSharp8 && self.is_accessible(&builder, access));
        let missing = |member: &str| DiagnosticKind::MissingCompilerMember {
            member: alloc::format!("{}.{member}", self.short_type_display(&builder)).into(),
        };
        if !matches!(info.kind, TypeKind::Class | TypeKind::Struct) {
            return Err(single(missing("Create")));
        }
        self.check_builder_argument(task).map_err(single)?;
        let find_method = |name: &str| info.methods.iter().find(|method| {
            &*method.name == name && visible(method.accessibility)
                && builder_signature(method, &builder, task.result)
        });
        // The stub needs both the factory and the task property. Diagnose
        // each before checking the calls that need a working builder.
        let mut errors = Vec::new();
        let property = info.properties.iter().find(|p| {
            &*p.name == "Task" && !p.is_static && p.explicit_interface.is_none()
                && p.has_getter && if self.language_version() < LanguageVersion::CSharp8 {
                    p.getter_accessibility.is_some_and(visible)
                } else {
                    visible(p.accessibility)
                }
        });
        match property {
            None => errors.push(missing("Task")),
            Some(p) if &p.ty != ty => errors.push(DiagnosticKind::WrongBuilderTask {
                builder: self.short_type_display(&builder),
                task: self.short_type_display(ty),
                actual: self.short_type_display(&p.ty),
            }),
            Some(_) => {}
        }
        if find_method("Create").is_none() {
            errors.push(missing("Create"));
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        for name in ["Start", "SetStateMachine", "SetException", "SetResult",
                     "AwaitOnCompleted", "AwaitUnsafeOnCompleted"] {
            let method = find_method(name).ok_or_else(|| single(missing(name)))?;
            if name == "Start"
                && let Some(error) = self.builder_call_errors(&builder, method, None).into_iter().next()
            {
                return Err(single(error));
            }
        }
        Ok(())
    }

    fn construct_builder(&self, task: &TaskType<'_, '_>) -> Result<TypeSymbol, DiagnosticKind> {
        let wrong_arity = || DiagnosticKind::InvalidGenericBuilder(self.short_type_display(task.builder));
        let TypeSymbol::Named(parts) = task.builder else {
            return Err(if task.result.is_some() && matches!(task.builder, TypeSymbol::Instantiation { .. }) {
                wrong_arity()
            } else {
                DiagnosticKind::AsyncReturnType
            });
        };
        let (last, scope) = parts.split_last().ok_or(DiagnosticKind::AsyncReturnType)?;
        if scope.iter().any(|name| mangled_arity(name) != 0) {
            return Err(DiagnosticKind::AsyncReturnType);
        }
        match (task.result, mangled_arity(last)) {
            (None, 0) => Ok(task.builder.clone()),
            (Some(result), 1) => {
                let mut definition = parts.clone();
                definition[scope.len()] = unmangled_type_name(last);
                Ok(TypeSymbol::Instantiation {
                    definition,
                    arguments: core::iter::once(result.clone()).collect(),
                })
            }
            (Some(_), _) => Err(wrong_arity()),
            _ => Err(DiagnosticKind::AsyncReturnType),
        }
    }
}

fn builder_signature(method: &MethodSymbol, builder: &TypeSymbol, result: Option<&TypeSymbol>) -> bool {
    if method.is_vararg || method.is_accessor || method.explicit_interface.is_some() {
        return false;
    }
    let parameters = method.parameters.as_slice();
    let ordinary = method.type_parameters.is_empty();
    if &*method.name == "Create" {
        return ordinary && method.is_static && parameters.is_empty() && &method.return_type == builder;
    }
    if method.is_static || !method.return_type.is_void() {
        return false;
    }
    match &*method.name {
        "SetException" => ordinary && parameters == [named_symbol("System", "Exception")],
        "SetStateMachine" => ordinary && parameters == [named_symbol(NAMESPACE, "IAsyncStateMachine")],
        // SetResult(T) takes the builder's type parameter. A concrete overload
        // can look identical after substitution (ECMA-334 7th ed 15.15.2,
        // Task-type builder pattern).
        "SetResult" => ordinary && match result {
            None => parameters.is_empty(),
            Some(ty) => parameters == core::slice::from_ref(ty)
                && matches!(method.declaration_parameters(), [TypeSymbol::Parameter(_)]),
        },
        "Start" | "AwaitOnCompleted" | "AwaitUnsafeOnCompleted" => {
            let arity = if &*method.name == "Start" { 1 } else { 2 };
            parameters.len() == arity && method.type_parameters.len() == arity
                && method.signature_parameter_modes().all(|mode| mode == ParameterMode::Ref)
                && parameters.iter().zip(&method.type_parameters).all(|(ty, slot)| {
                    matches!(ty, TypeSymbol::ByRef(inner)
                        if matches!(&**inner, TypeSymbol::Parameter(p) if &**p == slot))
                })
        }
        _ => false,
    }
}
