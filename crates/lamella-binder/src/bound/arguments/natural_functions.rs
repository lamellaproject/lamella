//! Bind a function's signature when the source supplies some or all of it.

use super::{
    AnonymousFunctionBody, Binder, BoundExpr, BoundStmt, Box, Diagnostic, DiagnosticKind, Expr, ExprKind, Feature,
    FunctionSignature, LambdaBody, LanguageVersion, ParameterMode, Span, TypeRef, TypeRefKind, TypeSymbol, Vec,
    anonymous_function, callback_body, callback_parameter_list, error_expr, is_inferred_delegate_type,
    without_parentheses,
};
use crate::symbols::ParameterInfo;

fn written_result(lambda: &Expr) -> Option<&TypeRef> {
    match &lambda.kind {
        ExprKind::Lambda { header, .. } => header.result.as_deref(),
        _ => None,
    }
}

fn returned_function(lambda: &Expr) -> Option<&Expr> {
    match callback_body(lambda)? {
        AnonymousFunctionBody::Lambda(LambdaBody::Expression(value)) => anonymous_function(value),
        _ => None,
    }
}

impl super::CallTrials<'_> {
    /// No candidate remains to check the lambda headers. Each written
    /// result still needs its own version check (C# 10 proposal, Lambda
    /// improvements, Explicit return type).
    pub(super) fn report_written_results(&self, binder: &mut Binder) {
        if binder.language_version < LanguageVersion::CSharp10 {
            for &(_, value) in &self.deferred {
                if let Some(ty) = anonymous_function(value).and_then(written_result) {
                    binder.gate_feature(Feature::LambdaReturnType, ty.span);
                }
            }
        }
    }
}

impl Binder {
    /// In a var declaration the initializer can supply the delegate type
    /// (C# 10 proposal, Lambda improvements). The trial finds its signature.
    /// Only the conversion to that delegate records captures and local uses.
    pub(crate) fn natural_initializer(&mut self, name: &str, expr: &Expr) -> BoundExpr {
        let Some(function) = anonymous_function(expr) else {
            let value = self.bind_inferred_value(name, expr);
            return self.realize_group(without_parentheses(expr), value);
        };
        // The local cannot occur in its own initializer (C# 3.0 spec,
        // 8.5.1, Local variable declarations). Use the same lookup as a
        // forward reference in a for statement so that a nearer declaration
        // in the function body can still introduce the same name.
        let before = self.diagnostic_count();
        let names = [(name.into(), expr.span.end)].into();
        self.for_declarators.push((self.scopes.len() - 1, names));
        let mut value = self.realize_function(function, function.span);
        self.for_declarators.pop();
        if self.language_version < LanguageVersion::CSharp10 {
            // Keep reads of captured locals for the unused variable check.
            // The rejected initializer supplies no type to subsequent uses.
            self.diagnostics.truncate(before);
            self.check_function_header(function);
            self.gate_feature(Feature::InferredDelegateType, function.span);
            value.ty = TypeSymbol::Error;
        }
        value
    }

    fn check_function_header(&mut self, function: &Expr) {
        if let Some(parameters) = callback_parameter_list(function) {
            let explicit = parameters.iter().any(|p| p.ty.is_some());
            for parameter in parameters.iter() {
                if let Some(ty) = &parameter.ty {
                    self.resolve_type_ref(ty);
                } else if explicit {
                    self.report(Diagnostic::new(DiagnosticKind::LambdaParameterTypesMixed, parameter.span));
                }
            }
        }
        if let Some(ty) = written_result(function) {
            self.written_lambda_result(ty);
        }
    }

    pub(super) fn realize_function(&mut self, function: &Expr, site: Span) -> BoundExpr {
        let before = self.diagnostic_count();
        if callback_parameter_list(function).is_none_or(|ps| ps.iter().any(|p| p.ty.is_none())) {
            self.check_function_header(function);
            self.report(Diagnostic::new(DiagnosticKind::LambdaTypeNotInferred, site));
            return error_expr();
        }
        let signature = self.with_call_probe(|binder| binder.natural_signature(function));
        let Some(signature) = signature.filter(|s| !s.result.is_error()) else {
            self.report_natural_failure(function, before, site);
            return error_expr();
        };
        self.diagnostics.truncate(before);
        let Some(delegate) = self.delegate_for_signature(signature) else {
            self.gate_feature(Feature::InferredDelegateType, function.span);
            return error_expr();
        };
        self.bind_target_typed(function, &delegate).unwrap_or_else(error_expr)
    }

    fn report_natural_failure(&mut self, function: &Expr, before: usize, site: Span) {
        // A result that needs a target cannot supply the delegate type.
        // Preserve errors within the body, including a new expression
        // without a target in a separate local declaration.
        if let Some(AnonymousFunctionBody::Lambda(LambdaBody::Expression(body))) = callback_body(function) {
            let span = without_parentheses(body).span;
            let errors = self.take_diagnostics_since(before);
            self.diagnostics.extend(errors.into_iter().filter(|error| {
                error.span != span || !matches!(error.kind,
                    DiagnosticKind::NoTargetTypeForNew | DiagnosticKind::NoTargetTypeForTuple { .. })
            }));
        }
        if !self.errors_since(before) {
            self.report(Diagnostic::new(DiagnosticKind::LambdaTypeNotInferred, site));
        }
    }

    pub(super) fn natural_signature(&mut self, function: &Expr) -> Option<FunctionSignature> {
        self.lambda_signature(function)
    }

    /// A written result already includes the task type of an async lambda.
    /// A returned function needs its own delegate before it can become the
    /// result of the outer function (C# 10 proposal, Lambda improvements).
    pub(super) fn explicit_or_nested_output(&self, lambda: &Expr, known: bool) -> bool {
        written_result(lambda).is_some()
            || ((!known || self.language_version >= LanguageVersion::CSharp10) && returned_function(lambda).is_some())
    }

    pub(super) fn lambda_output(
        &mut self,
        lambda: &Expr,
        parameters: Vec<TypeSymbol>,
        modes: Vec<ParameterMode>,
    ) -> Option<FunctionSignature> {
        let result = if let Some(ty) = written_result(lambda) {
            self.written_lambda_result(ty)
        } else {
            let signature = self.natural_signature(returned_function(lambda)?)?;
            let ty = self.delegate_for_signature(signature)?;
            if matches!(lambda.kind, ExprKind::Lambda { is_async: true, .. }) {
                TypeSymbol::Instantiation {
                    definition: ["System", "Threading", "Tasks", "Task"].map(Box::from).into(),
                    arguments: [ty].into(),
                }
            } else {
                ty
            }
        };
        Some(FunctionSignature { parameters, modes, result })
    }

    pub(super) fn nested_function_result(&mut self, value: &Expr) -> BoundExpr {
        let ty = self.with_call_probe(|binder| binder.natural_signature(value))
            .and_then(|signature| self.delegate_for_signature(signature))
            .unwrap_or(TypeSymbol::Error);
        BoundExpr { ty, ..error_expr() }
    }

    /// When a local needs its own delegate, infer the result from the
    /// values first. Binding to the delegate then diagnoses a bare return
    /// or a reachable end point (C# 10 proposal, Lambda improvements).
    pub(super) fn incomplete_output(&self, body: &BoundStmt, infer_output: bool, bare: bool) -> bool {
        (infer_output || self.language_version < LanguageVersion::CSharp10)
            && (bare || !crate::flow::method_body_always_exits(body, self.model()))
    }

    pub(super) fn probe_natural_delegates<T>(&mut self, bind: impl FnOnce(&mut Self) -> T) -> T {
        // Inferring a return type enters a nested function and can stop
        // at the first unknown parameter. Keep the enclosing iterator and
        // its yield restrictions outside the trial, even on that path.
        let iterator = self.iterator.take();
        let try_depth = self.try_with_catch_depth;
        let outer = core::mem::replace(&mut self.delegate_trials.probing, true);
        let value = bind(self);
        self.delegate_trials.probing = outer;
        self.try_with_catch_depth = try_depth;
        self.iterator = iterator;
        value
    }

    /// Use an anonymous delegate for a parameter mode, pointer or arity
    /// that Action and Func cannot represent (C# 10 proposal, Lambda
    /// improvements, Delegate types).
    pub(super) fn delegate_for_signature(&self, signature: FunctionSignature) -> Option<TypeSymbol> {
        self.delegate_with_options(signature, None)
    }

    pub(super) fn delegate_with_options(
        &self,
        signature: FunctionSignature,
        options: Option<(&[ParameterInfo], bool)>,
    ) -> Option<TypeSymbol> {
        let FunctionSignature { mut parameters, modes, result } = signature;
        if parameters.len() != modes.len() || matches!(result, TypeSymbol::ByRef(_))
            || parameters.iter().chain(core::iter::once(&result)).any(|ty| {
                ty.is_error() || is_inferred_delegate_type(ty)
                    || matches!(ty, TypeSymbol::Pointer(_) if self.has_open_type_parameter(ty))
            })
        {
            return None;
        }
        if options.is_some() || parameters.len() > 16 || modes.iter().any(|mode| *mode != ParameterMode::Value)
            || matches!(result, TypeSymbol::Pointer(_))
            || parameters.iter().any(|ty| matches!(ty, TypeSymbol::Pointer(_)))
        {
            return Some(self.delegate_trials.intern(self.model(), parameters, modes, result, options));
        }
        let name = if result.is_void() {
            "Action"
        } else {
            parameters.push(result);
            "Func"
        };
        let definition = ["System", name].map(Box::from).into();
        let delegate = if parameters.is_empty() {
            TypeSymbol::Named(definition)
        } else {
            TypeSymbol::Instantiation { definition, arguments: parameters.into() }
        };
        self.is_delegate_type(&delegate).then_some(delegate)
    }

    /// An explicit return type must match the delegate result by identity
    /// (C# 10 proposal, Lambda improvements). Once the two agree, the usual
    /// delegate conversion checks the body against that same type.
    pub(in crate::bound) fn bind_function_target(
        &mut self,
        expr: &Expr,
        target: &TypeSymbol,
    ) -> Option<BoundExpr> {
        if let Some(value) = self.convert_function_base(expr, target) {
            return Some(value);
        }
        self.delegate_trials.publish(&mut self.model, target);
        let ExprKind::Lambda { arrow, .. } = &expr.kind else {
            return None;
        };
        let written = written_result(expr)?;
        let result = self.written_lambda_result(written);
        let invoke = self.delegate_invoke_signature(target)?;
        if result == invoke.return_type {
            return None;
        }
        self.report(Diagnostic::new(
            DiagnosticKind::LambdaReturnTypeMismatch(target.short_name().into()),
            *arrow,
        ));
        Some(error_expr())
    }

    fn written_lambda_result(&mut self, ty: &TypeRef) -> TypeSymbol {
        self.gate_feature(Feature::LambdaReturnType, ty.span);
        if !ty.verbatim_name
            && let TypeRefKind::Name(parts) = &ty.kind
            && let [name] = &parts[..]
            && &**name == "var"
        {
            self.report(Diagnostic::new(DiagnosticKind::LambdaVarReturnType, ty.span));
        }
        self.resolve_type_ref(ty)
    }
}
