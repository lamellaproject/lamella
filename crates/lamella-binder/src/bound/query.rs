//! A query binds as an ordinary invocation tree. Its source map identifies
//! the extra checks on range variables and the origin of each operation
//! (C# 3.0 spec 7.15.2, Query expression translation).

use super::*;
use alloc::collections::BTreeSet;
use lamella_syntax::ast::query::{QueryCall, QueryExpansion, QueryOrigins, QueryUse};

#[derive(Debug, Default)]
pub(super) struct State {
    declarations: BTreeMap<ScopeId, BTreeSet<Box<str>>>,
    calls: Vec<(Span, Span)>,
    selectors: BTreeMap<Span, Selector>,
}

#[derive(Debug, Default)]
struct Selector {
    errors: Vec<Diagnostic>,
    tried: bool,
    collection: Option<(TypeSymbol, TypeSymbol)>,
    extension_source: Option<TypeSymbol>,
}

impl State {
    pub(super) fn active(&self) -> bool {
        !self.calls.is_empty()
    }

    fn selector(&mut self, value: &Expr) -> Option<&mut Selector> {
        // The generated lambda shares the span of its body and has no
        // written arrow. A lambda inside it has an arrow of its own.
        if self.active()
            && matches!(value.kind, ExprKind::Lambda { arrow, .. } if arrow == value.span)
        {
            self.selectors.get_mut(&value.span)
        } else {
            None
        }
    }

    pub(super) fn keep_errors(&mut self, value: &Expr, errors: &[Diagnostic]) {
        let Some(selector) = self.selector(value) else {
            return;
        };
        for error in errors {
            if matches!(
                error.kind,
                DiagnosticKind::NameNotFound { .. }
                    | DiagnosticKind::RangeVariableConflict(_)
                    | DiagnosticKind::LocalShadowsEnclosing { .. }
                    | DiagnosticKind::InconsistentSimpleName { .. }
                    | DiagnosticKind::InvalidAnonymousMemberValue(_)
                    | DiagnosticKind::PropertyCannotBeAssigned { .. }
                    | DiagnosticKind::NoImplicitConversion { .. }
            ) && !selector.errors.contains(error)
            {
                selector.errors.push(error.clone());
            }
        }
    }

    pub(super) fn keep_source(&mut self, value: &Expr, source: &TypeSymbol) {
        if let Some(selector) = self.selector(value) {
            selector.extension_source = Some(source.clone());
        }
    }

    pub(super) fn keep_output(
        &mut self,
        value: &Expr,
        source: Option<&TypeSymbol>,
        result: Option<&TypeSymbol>,
    ) {
        let Some(selector) = self.selector(value) else {
            return;
        };
        selector.tried = true;
        if let (Some(source), Some(result)) = (source, result) {
            selector.collection = Some((source.clone(), result.clone()));
        }
    }
}

impl Binder {
    pub(crate) fn remember_query_conflicts(&mut self, lists: &[&[Stmt]]) {
        let Some(scope) = self.innermost_scope_id() else {
            return;
        };
        let mut declarations = BTreeSet::new();
        for statements in lists {
            let body = &statements[self.body_initializer_statements.min(statements.len())..];
            crate::top_level::statement_list_names(body, &mut declarations);
        }
        if !declarations.is_empty() {
            self.query.declarations.insert(scope, declarations);
        }
    }

    pub(super) fn forget_query_conflicts(&mut self, scope: ScopeId) {
        self.query.declarations.remove(&scope);
    }

    // Generated calls have no opening parenthesis. Use the beginning of
    // the clause instead (ECMA-334 5th ed 22.5.5.1, General).
    pub(super) fn query_call_position(&self, span: Span) -> Option<u32> {
        (span.is_empty()
            && self
                .query
                .calls
                .iter()
                .any(|(at, _)| at.start == span.start))
        .then_some(span.start)
    }

    pub(super) fn query_method_source(&mut self, source: &BoundExpr, span: Span) -> bool {
        if !span.is_empty() || !self.query.active() {
            return false;
        }
        let BoundExprKind::MethodGroup { receiver, name, .. } = &source.kind else {
            return false;
        };
        let Some(&(_, at)) = self
            .query
            .calls
            .iter()
            .rev()
            .find(|(op, _)| op.start == span.start)
        else {
            return false;
        };
        let methods = self.methods_in_chain(&receiver.ty, name);
        let display = methods.first().map_or_else(
            || name.clone(),
            |m| Self::quote_method_candidate(&receiver.ty, m),
        );
        self.report(Diagnostic::new(
            DiagnosticKind::ImportedMethodAsReceiver(display),
            at,
        ));
        true
    }

    pub(super) fn bind_query(&mut self, query: &QueryExpansion) -> BoundExpr {
        let mark = self.diagnostics.len();
        self.check_range_declarations(&query.origins);
        self.check_range_uses(&query.origins);
        self.check_query_source(&query.expression);
        if self.diagnostics.len() > mark {
            return error_expr();
        }
        let depth = self.query.calls.len();
        let outer = core::mem::take(&mut self.query.selectors);
        for call in &query.origins.calls {
            self.query.calls.push((call.at, call.source));
            for &span in &call.arguments {
                self.query.selectors.insert(span, Selector::default());
            }
        }
        let result = self.bind_expression(&query.expression);
        self.query.calls.truncate(depth);
        let selectors = core::mem::replace(&mut self.query.selectors, outer);
        self.query_diagnostics(&query.origins, selectors, mark);
        result
    }

    fn check_query_source(&mut self, mut input: &Expr) {
        while input.span.is_empty() {
            let ExprKind::Invocation { receiver, .. } = &input.kind else {
                break;
            };
            let ExprKind::MemberAccess {
                receiver: source,
                name,
            } = &receiver.kind
            else {
                break;
            };
            if matches!(
                without_parentheses(source).kind,
                ExprKind::Literal(Literal::Null)
            ) {
                self.report(Diagnostic::new(DiagnosticKind::NullQuerySource, name.span));
                break;
            }
            input = source;
        }
    }

    fn check_range_declarations(&mut self, origins: &QueryOrigins) {
        // The block also owns names declared after the query. Method type
        // parameters count in nested scopes (C# 3.0 spec 10.6.1, Method
        // parameters) until a nested function can reuse an enclosing name
        // (C# 8 proposal, Name shadowing in nested functions).
        let can_shadow = self.language_version >= LanguageVersion::CSharp8;
        let floor = if can_shadow {
            self.lambda_frames.last().map_or(0, |f| f.scope_floor)
        } else {
            0
        };
        for range in &origins.ranges {
            let name = &range.name.text;
            let kind = if range.duplicate {
                DiagnosticKind::DuplicateRangeVariable(name.clone())
            } else if (!can_shadow || self.lambda_frames.is_empty())
                && self
                    .lookup_type_parameter(name)
                    .is_some_and(|(parameter, _)| parameter.owner.is_method())
            {
                DiagnosticKind::RangeVariableTypeParameter(name.clone())
            } else if self.local_in_current_scope(name)
                || self.local_in_enclosing_scope(name)
                || self.scope_ids.iter().skip(floor).any(|id| {
                    self.query
                        .declarations
                        .get(id)
                        .is_some_and(|names| names.contains(name))
                })
            {
                DiagnosticKind::RangeVariableConflict(name.clone())
            } else {
                continue;
            };
            self.report(Diagnostic::new(kind, range.name.span));
        }
    }

    fn check_range_uses(&mut self, origins: &QueryOrigins) {
        // Assignment includes writing an output argument (C# 4.0 spec
        // 7.16.2, Query expression translation, and 5.1.6, Output
        // parameters). The restriction extends to ref arguments in
        // ECMA-334 5th ed 12.17.3.1, General.
        let assignment = self.language_version >= LanguageVersion::CSharp4;
        let reference = self.language_version >= LanguageVersion::CSharp5;
        for usage in &origins.uses {
            let (kind, span) = match usage {
                QueryUse::Write(name) if assignment => (
                    DiagnosticKind::ReadOnlyRangeVariable(name.text.clone()),
                    name.span,
                ),
                QueryUse::Reference { name, out } if reference || (*out && assignment) => (
                    DiagnosticKind::RangeVariableByReference(name.text.clone()),
                    name.span,
                ),
                QueryUse::Await(span) => (DiagnosticKind::AwaitInQuerySelector, *span),
                _ => continue,
            };
            self.report(Diagnostic::new(kind, span));
        }
    }

    fn query_diagnostics(
        &mut self,
        origins: &QueryOrigins,
        selectors: BTreeMap<Span, Selector>,
        mark: usize,
    ) {
        if self.diagnostics.len() == mark {
            return;
        }
        let errors = self.diagnostics.split_off(mark);
        for mut diagnostic in errors {
            // The generated lambda has no arrow of its own. The conversion
            // error already points at the expression the programmer wrote.
            if matches!(diagnostic.kind, DiagnosticKind::LambdaReturnDoesNotConvert)
                && selectors.contains_key(&diagnostic.span)
                && self.diagnostics[mark..].iter().any(|d| {
                    d.span == diagnostic.span
                        && matches!(d.kind, DiagnosticKind::NoImplicitConversion { .. })
                })
            {
                continue;
            }
            if matches!(
                diagnostic.kind,
                DiagnosticKind::LambdaNeedsDelegateTarget { .. }
            ) && let Some(call) = origins
                .calls
                .iter()
                .find(|c| c.arguments.contains(&diagnostic.span))
                && self.selector_errors(call, &selectors)
            {
                continue;
            }
            if let Some(call) = origins
                .calls
                .iter()
                .find(|c| c.at.start == diagnostic.span.start)
            {
                let missing = matches!(&diagnostic.kind, DiagnosticKind::MemberNotFoundOnExpression { member, .. }
                    if member.as_ref() == call.method);
                let inferred = matches!(
                    diagnostic.kind,
                    DiagnosticKind::TypeArgumentsCannotBeInferred { .. }
                );
                let attempted = call
                    .arguments
                    .iter()
                    .any(|s| selectors.get(s).is_some_and(|t| t.tried));
                if inferred || (missing && attempted) {
                    if self.selector_errors(call, &selectors) {
                        continue;
                    }
                    if !attempted
                        && let Some(source) = call
                            .arguments
                            .iter()
                            .find_map(|s| selectors.get(s)?.extension_source.as_ref())
                    {
                        diagnostic.kind = DiagnosticKind::MissingQueryOperation(
                            self.short_type_display(source),
                            call.method,
                        );
                        diagnostic.span = call.source;
                    } else {
                        self.query_inference(&mut diagnostic, call, &selectors);
                    }
                } else if missing
                    && let DiagnosticKind::MemberNotFoundOnExpression { type_name, .. } =
                        &diagnostic.kind
                {
                    diagnostic.kind = if type_name.ends_with("[]") {
                        DiagnosticKind::MissingSequenceOperation(type_name.clone(), call.method)
                    } else {
                        DiagnosticKind::MissingQueryOperation(type_name.clone(), call.method)
                    };
                    diagnostic.span = call.source;
                }
            }
            self.diagnostics.push(diagnostic);
        }
        for diagnostic in &mut self.diagnostics[mark..] {
            if let DiagnosticKind::NameNotFound { .. } = &diagnostic.kind {
                for usage in &origins.uses {
                    if let QueryUse::OppositeKey { name, right } = usage
                        && name.span == diagnostic.span
                    {
                        diagnostic.kind = if *right {
                            DiagnosticKind::OuterNameInInnerKey(name.text.clone())
                        } else {
                            DiagnosticKind::InnerNameInOuterKey(name.text.clone())
                        };
                        break;
                    }
                }
            }
        }
    }

    // A failed selector may be the reason the result type could not
    // be inferred. Report the error in the written expression first.
    fn selector_errors(&mut self, call: &QueryCall, selectors: &BTreeMap<Span, Selector>) -> bool {
        let before = self.diagnostics.len();
        for span in &call.arguments {
            let Some(selector) = selectors.get(span) else {
                continue;
            };
            for error in &selector.errors {
                let mut error = error.clone();
                match &error.kind {
                    DiagnosticKind::InvalidAnonymousMemberValue(ty) if ty.as_ref() == "void" => {
                        if let Some(name) = &call.binding {
                            error.kind = DiagnosticKind::VoidRangeVariable;
                            error.span = name.span;
                        }
                    }
                    DiagnosticKind::NoImplicitConversion { .. } if call.method != "Where" => {
                        continue;
                    }
                    _ => {}
                }
                self.diagnostics.push(error);
            }
        }
        self.diagnostics.len() != before
    }

    fn query_inference(
        &self,
        diagnostic: &mut Diagnostic,
        call: &QueryCall,
        selectors: &BTreeMap<Span, Selector>,
    ) {
        diagnostic.kind = match call.method {
            "Join" | "GroupJoin" => DiagnosticKind::QueryKeyInference("join", call.method),
            "OrderBy" | "ThenBy" | "OrderByDescending" | "ThenByDescending" => {
                DiagnosticKind::QueryKeyInference("orderby", call.method)
            }
            "GroupBy" => DiagnosticKind::QueryKeyInference("group", call.method),
            "Select" => DiagnosticKind::QuerySelectorInference("select", call.method),
            "SelectMany" => {
                let collection = call.arguments[0];
                if let Some((source, result)) = selectors
                    .get(&collection)
                    .and_then(|s| s.collection.as_ref())
                {
                    diagnostic.kind = DiagnosticKind::QueryCollectionInference(
                        self.short_type_display(result),
                        self.short_type_display(source),
                    );
                    diagnostic.span = collection;
                    return;
                }
                DiagnosticKind::QuerySelectorInference("from", call.method)
            }
            _ => return,
        };
        diagnostic.span = call.at;
    }
}
