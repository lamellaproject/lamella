//! Track the storage a reference can designate and report the argument that prevents
//! a reference from escaping (ECMA-334 7th ed 9.7.2.1, General).

use super::{
    Binder, BoundExpr, BoundExprKind, Box, Capture, Diagnostic, DiagnosticKind, Expr, LambdaFrame,
    LanguageVersion, MethodContext, MethodReference, RefCallLimit, RefLocal, RestrictedRefStorage, Span, Vec,
};
use crate::reference::ref_safety::MemberContract;

/// Each successive context permits fewer uses. The maximum is the narrowest
/// context shared by all possible sources of a reference (ECMA-334 7th ed
/// 9.7.2.6, Function invocation). A return-only reference can leave the
/// method through a return statement (C# 11 proposal, Low Level Struct Improvements).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Context {
    Caller,
    ReturnOnly,
    Function,
    Block(usize),
}

impl Context {
    pub(super) fn depth(self) -> usize {
        match self {
            Self::Caller | Self::ReturnOnly => 0,
            Self::Function => 1,
            Self::Block(depth) => depth,
        }
    }

    pub(super) fn can_reach(self, destination: Self) -> bool {
        self <= destination
    }

    fn unscoped_parameter(version: LanguageVersion) -> Self {
        if version >= LanguageVersion::CSharp8 { Self::ReturnOnly } else { Self::Caller }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DeclaredContexts {
    reference: Context,
    pub(super) value: Context,
}

impl DeclaredContexts {
    pub(super) fn value(value: Context) -> Self {
        Self { reference: Context::Caller, value }
    }

    /// Current can return an address into storage held by its receiver
    /// (ECMA-334 7th ed 9.7.2.6, Function invocation). Keep this limit
    /// when another reference names the iteration variable.
    pub(super) fn limit_iteration_reference(&mut self, alias: &mut RefLocal, context: Context) {
        self.reference = self.reference.max(context);
        alias.depth = self.reference.depth();
        alias.returnable &= self.reference.can_reach(Context::ReturnOnly);
    }
}

impl MethodContext {
    pub(super) fn parameter_reference(&self, name: &str, rules: LanguageVersion) -> Context {
        if self.ref_parameter_names.iter().any(|p| &**p == name)
            || (rules < LanguageVersion::CSharp11 && self.out_parameter_names.iter().any(|p| &**p == name))
        {
            Context::unscoped_parameter(rules)
        } else {
            Context::Function
        }
    }
}

impl Binder {
    /// The core library can opt into the C# 11 reference rules by declaring
    /// RuntimeFeature.ByRefFields (C# 11 proposal, Low Level Struct Improvements).
    /// Keep the edition's rules through C# 7.3 (ECMA-334 7th ed 9.7.2.3,
    /// Parameter ref safe context).
    pub(super) fn source_safety_rules(&self) -> LanguageVersion {
        let version = self.language_version;
        if version >= LanguageVersion::CSharp8 && version < LanguageVersion::CSharp11
            && let Some(core) = self.model.get("System", "Object")
            && let Some(features) = self.model.get("System.Runtime.CompilerServices", "RuntimeFeature")
            && features.assembly == core.assembly
            && features.fields.iter().any(|f| &*f.name == "ByRefFields")
        {
            return LanguageVersion::CSharp11;
        }
        version
    }

    pub(super) fn block_context(&self, depth: usize) -> Context {
        let scope = self.canonical_scope(self.scope_ids[depth]);
        if self.language_version >= LanguageVersion::CSharp8
            && (self.is_method_body_scope(scope) || self.scope_is_function(scope))
        {
            return Context::Function;
        }
        Context::Block(2 + self.scope_ids[..depth].iter().position(|id| *id == scope).unwrap_or(depth))
    }

    /// Save the initializer's context so that a later use can name the alias
    /// in its diagnostic (ECMA-334 7th ed 9.7.2.2, Local variable ref safe context).
    pub(super) fn remember_reference(
        &mut self, name: &str, returnable: bool, is_readonly: bool, initializer: Option<&BoundExpr>,
    ) {
        let (reference, value) = match initializer.map(|expr| &expr.kind) {
            Some(BoundExprKind::Ref { operand, .. }) =>
                (self.reference_context(operand), self.referent_value(operand)),
            _ => (self.block_context(self.scope_ids.len() - 1), Context::Caller),
        };
        if let Some(local) = self.declared_here(name) {
            local.contexts = Some(DeclaredContexts { reference, value });
            local.stack_bound = value > Context::ReturnOnly;
            local.reference = Some(RefLocal {
                returnable: returnable && reference.can_reach(Context::ReturnOnly),
                is_readonly,
                depth: reference.depth(),
            });
        }
    }

    /// Return the lifetime and the reason a return would fail, if any.
    /// A struct field uses the storage of its receiver (ECMA-334 7th ed
    /// 9.7.2.4, Field ref safe context).
    pub(super) fn variable_reference<'a>(
        &self, storage: &'a BoundExpr,
    ) -> (Context, Option<RestrictedRefStorage<'a>>) {
        let (root, _) = self.ref_storage_root(storage);
        if matches!(root.kind, BoundExprKind::This) && self.is_value_type(&root.ty) {
            return (Context::Function, Some(RestrictedRefStorage::StructReceiver));
        }
        let BoundExprKind::Local(name) = &root.kind else { return (Context::Caller, None) };
        self.named_reference(name)
    }

    fn named_reference<'a>(&self, name: &'a str) -> (Context, Option<RestrictedRefStorage<'a>>) {
        use RestrictedRefStorage::*;
        let declaration = self.local_declaration(name);
        if let Some((_, local)) = declaration {
            if local.input {
                return (Context::unscoped_parameter(self.language_version), None);
            }
            if let Some(alias) = local.reference {
                // A refused initializer has no context. Avoid a second error at the return.
                let context = local.contexts.map_or(Context::Caller, |limits| limits.reference);
                debug_assert_eq!(context.depth(), alias.depth);
                return (context, (!alias.returnable).then_some(RefLocal(name)));
            }
        }
        if let Some(method) = &self.current_method {
            if method.parameter_has_caller_context(name, self.source_safety_rules()) {
                return (Context::unscoped_parameter(self.language_version), None);
            }
            if method.out_parameter_names.iter().any(|n| &**n == name) {
                return (Context::Function, Some(ScopedParameter(name)));
            }
            if method.parameter_names.iter().any(|n| &**n == name) {
                return (Context::Function, Some(ValueParameter(name)));
            }
        }
        let context = declaration.map_or(Context::Function, |(depth, _)| self.block_context(depth));
        (context, Some(Local(name)))
    }

    /// A temporary supplied for an input survives only in the enclosing
    /// context (ECMA-334 7th ed 9.7.2.7, Values).
    fn reference_temporary(&self, root: &BoundExpr) -> bool {
        !self.readable_ref_source(root)
            || matches!(&root.kind, BoundExprKind::FieldAccess { field: Some(f), .. } if f.constant.is_some())
    }

    pub(super) fn reference_context(&self, source: &BoundExpr) -> Context {
        let (root, _) = self.ref_storage_root(source);
        match &root.kind {
            BoundExprKind::Local(_) => self.variable_reference(root).0,
            BoundExprKind::This if self.is_value_type(&root.ty) => Context::Function,
            BoundExprKind::Dereference { .. } => self.call_reference_context(root),
            BoundExprKind::This => self.block_context(self.scope_ids.len() - 1),
            _ if self.reference_temporary(root) => self.block_context(self.scope_ids.len() - 1),
            _ => Context::Caller,
        }
    }

    pub(super) fn reference_arguments<'a>(
        arguments: &'a [BoundExpr], saved: &'a [BoundExpr],
    ) -> impl Iterator<Item = (usize, usize, &'a BoundExpr)> + 'a {
        arguments.iter().enumerate().filter_map(move |(parameter, argument)| {
            let BoundExprKind::Ref { operand, .. } = &argument.kind else { return None };
            let (position, argument) = Self::ref_call_argument(operand, parameter, saved);
            (!argument.ty.is_error()).then_some((position, parameter, argument))
        })
    }

    pub(super) fn selected_contract(&self, method: &MethodReference) -> MemberContract<'_> {
        let (arity, parameters) = method.instantiation.as_ref().map_or(
            (0, &method.parameters), |open| (open.type_parameters.len(), &open.parameters),
        );
        let parameters = method.declaring_instantiation.as_ref().map_or(parameters, |open| &open.parameters);
        MemberContract::selected(
            &self.model, &method.declaring_type, &method.name, arity, parameters,
            self.source_safety_rules() >= LanguageVersion::CSharp11,
        )
    }

    /// Under the updated rules a reference to a ref struct can only come
    /// from another reference to a ref struct. Neither a value nor a
    /// reference to an ordinary variable limits the result
    /// (C# 11 proposal, Low Level Struct Improvements).
    fn returns_ref_to_ref_struct(&self, root: &BoundExpr, contract: MemberContract<'_>) -> bool {
        contract.updated && self.type_is_by_ref_like(&root.ty)
    }

    /// An output contributes to a returned reference under the original
    /// rule (ECMA-334 7th ed 9.7.2.6, Function invocation). Under the updated
    /// rule its address stays in the method (C# 11 proposal, Low Level Struct Improvements).
    fn call_sources<'a>(
        &self, root: &BoundExpr, method: &MethodReference, arguments: &'a [BoundExpr], saved: &'a [BoundExpr],
    ) -> impl Iterator<Item = (usize, usize, &'a BoundExpr)> {
        let contract = self.selected_contract(method);
        let ref_struct = self.returns_ref_to_ref_struct(root, contract);
        self.ref_call_sources(arguments, saved).filter(move |&(_, slot, argument)| {
            contract.forwards_address(slot, matches!(arguments[slot].kind, BoundExprKind::Ref { out: true, .. }))
                && (!ref_struct || self.type_is_by_ref_like(&argument.ty))
        })
    }

    pub(super) fn call_stack_source(&self, root: &BoundExpr) -> bool {
        self.reference_result(root) > Context::ReturnOnly
    }

    fn call_reference_context(&self, root: &BoundExpr) -> Context {
        self.reference_result(root)
    }

    /// Diagnose the first short argument in source order, even when named
    /// arguments have been reordered to match the selected signature.
    pub(super) fn reference_call_limit<'a>(
        &self, source: &'a BoundExpr, argument: bool,
    ) -> Option<RefCallLimit<'a>> {
        let (root, member) = self.ref_storage_root(source);
        if let Some((yes, no)) = Self::choice_variables(root) {
            return self.reference_call_limit(yes, argument).or_else(|| self.reference_call_limit(no, argument));
        }
        if let Some((_, right)) = Self::reassignment_result(root) {
            return self.reference_call_limit(right, argument);
        }
        if let Some(storage) = self.restricted_ref_storage(root) {
            return Some(RefCallLimit::Variable(storage, member));
        }
        if argument {
            if matches!(root.kind, BoundExprKind::This) {
                return Some(RefCallLimit::Receiver);
            }
            if self.reference_temporary(root) {
                return Some(RefCallLimit::Temporary);
            }
        }
        let (method, arguments, saved) = Self::ref_call_parts(root)?;
        let mut first = usize::MAX;
        let mut limit = None;
        for (position, parameter, argument) in self.call_sources(root, method, arguments, saved) {
            if position < first && let Some(inner) = self.limited_ref_call(argument, true) {
                first = position;
                limit = Some(RefCallLimit::Call {
                    method, parameter, member, inner: Box::new(inner),
                });
            }
        }
        limit
    }

    /// An initializer can refer to long-lived storage but fail the identity
    /// check. Preserve that failure when another local aliases the first.
    pub(super) fn reference_can_return(&self, operand: &BoundExpr) -> bool {
        self.ref_safe_depth(operand) == 0 && self.limited_ref_call(operand, false).is_none()
    }

    pub(super) fn check_reference_return(&mut self, operand: &BoundExpr, syntax: &Expr) {
        if self.check_choice_return(operand, syntax) { return; }
        if let Some(limit) = self.limited_ref_call(operand, false) {
            self.report_reference_limit(limit, syntax);
        } else if self.refers_to_stack_memory(self.ref_storage_root(operand).0) {
            self.report_reference_value(operand, syntax);
        }
    }

    pub(super) fn check_writable_reference_store(
        &mut self, target: &BoundExpr, operand: &BoundExpr, written: &Expr, span: Span, before: usize,
    ) {
        let BoundExprKind::Local(name) = &target.kind else { return };
        if operand.ty == target.ty && !self.errors_since(before) {
            self.check_reference_store(name, operand, written, span, false);
        } else if self.language_version >= LanguageVersion::CSharp8 && operand.ty != target.ty
            && matches!(&self.diagnostics[before..], [Diagnostic { kind: DiagnosticKind::RefAssignTypeMismatch { .. }, .. }])
            && super::can_cast(&self.model, &operand.ty, &target.ty)
        {
            self.check_reference_store(name, operand, written, span, true);
        }
    }

    /// The address must be valid everywhere the destination can be used.
    /// A longer-lived address leaves the declaration's limit unchanged
    /// (ECMA-334 7th ed 9.7.2.9, Limitations on reference variables).
    /// A return-only reference cannot replace one with caller context
    /// (C# 11 proposal, Low Level Struct Improvements).
    pub(super) fn check_reference_store(
        &mut self, name: &str, operand: &BoundExpr, written: &Expr, span: Span, converted: bool,
    ) {
        let destination = self.named_reference(name).0;
        let reference = (!converted).then(|| self.reference_context(operand));
        let allowed = match reference {
            Some(context) => context.can_reach(destination),
            // A conversion produces a temporary in the current block.
            None => self.ref_block_depth(self.scope_ids.len() - 1) <= destination.depth(),
        };
        if allowed {
            self.check_alias_values(name, operand, written, span);
            return;
        }
        let source = Self::ref_source_name(written);
        let target = name.into();
        let kind = if reference == Some(Context::ReturnOnly) {
            DiagnosticKind::ReturnOnlyRefAssignment { source, target }
        } else {
            DiagnosticKind::NarrowerRefAssignment { source, target }
        };
        self.report(Diagnostic::new(kind, span));
    }
}

impl LambdaFrame {
    /// The closure needs one field per variable. Diagnostics need each use,
    /// including assignments that never read the variable.
    pub(super) fn record_reference_use(&mut self, name: &str, span: Span) -> Option<&mut Capture> {
        let (slot, capture) = self.captures.iter_mut().enumerate().find(|(_, c)| &*c.name == name)?;
        if self.anonymous_method.is_none() && self.capture_spans[slot] != span {
            self.repeated_capture_uses.push((slot, span));
        }
        Some(capture)
    }
}

impl Binder {
    /// Report a forbidden capture at each use of the name (C# 3.0 spec,
    /// 7.14.2, Anonymous function bodies, and ECMA-334 7th ed 9.7.2.9,
    /// Limitations on reference variables). Return each rejected name once.
    pub(crate) fn report_reference_captures(
        &mut self, captures: &[Capture], spans: &[Span], repeated: &[(usize, Span)],
    ) -> Vec<Box<str>> {
        if captures.is_empty() {
            return Vec::new();
        }
        // A local function replaces the enclosing parameter list while
        // its body is bound. Let its own frame report captures from outside
        // that function once the enclosing parameters are back in scope.
        let floor = self.lambda_frames.iter().rev().find(|frame| frame.function.is_some())
            .map_or(0, |frame| frame.scope_floor);
        // A nested lambda or anonymous method can already have reported
        // the same use. It also appears in the enclosing capture list.
        let mut reported: alloc::collections::BTreeSet<_> = self.diagnostics.iter()
            .filter(|d| matches!(d.kind,
                DiagnosticKind::LambdaCapturesByRefParameter { .. }
                | DiagnosticKind::LambdaCapturesRefLikeParameter { .. }
                | DiagnosticKind::LambdaCapturesRefLocal { .. }))
            .map(|d| d.span)
            .collect();
        let mut refused = Vec::new();
        for (capture, &span) in captures.iter().zip(spans) {
            if self.scope_ids[..floor].contains(&capture.scope) {
                continue;
            }
            if reported.contains(&span) {
                refused.push(capture.name.clone());
            } else {
                refused.extend(self.report_unhoistable_captures(core::slice::from_ref(capture), span));
            }
        }
        for &(slot, span) in repeated {
            let capture = &captures[slot];
            if refused.contains(&capture.name) && reported.insert(span) {
                self.report_unhoistable_captures(core::slice::from_ref(capture), span);
            }
        }
        refused
    }
}
