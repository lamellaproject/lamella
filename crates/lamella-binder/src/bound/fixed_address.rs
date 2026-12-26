use super::{Binder, BoundExpr, BoundExprKind, MemberResolution, ScopeId, without_parentheses};
use crate::conversion::has_implicit_conversion;
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::special::SpecialType;
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::vec::Vec;
use lamella_syntax::ast::{Expr, ExprKind, Parameter, Stmt};
use lamella_syntax::span::Span;
use lamella_syntax::version::{Feature, LanguageVersion};

#[derive(Debug, Clone, Default)]
pub(super) struct LocalAddresses {
    by_reference: bool,
    pub(super) captured: bool,
    pinned: Vec<Span>,
    first_unpinned: Option<Span>,
    initializer_uses: alloc::collections::BTreeSet<Span>,
    buffer_conversions: Vec<(Span, TypeSymbol, TypeSymbol)>,
}

/// An applicable instance method takes precedence even if its return
/// type makes it unusable for pinning (ECMA-334 7th ed 12.8.9.3, Extension
/// method invocations, and 23.7, The fixed statement).
enum PinFailure {
    NoApplicableMethod,
    InvalidCall,
}

impl Binder {
    /// Check the whole method because the address and the anonymous method
    /// can occur in separate blocks.
    pub(super) fn method_contains_unsafe_code(&self, expression: Span) -> bool {
        let body = self.method_body_scopes[1]
            .and_then(|scope| self.scope_span(scope))
            .unwrap_or(expression);
        self.current_method.is_some() && self.unsafe_regions.as_ref().is_none_or(|regions| {
            regions.iter().any(|region| region.start < body.end && body.start < region.end)
        })
    }

    /// An outer variable becomes moveable when an anonymous method captures
    /// it (ECMA-334 4th ed 14.5.15.3.1, Captured outer variables, and 27.5.4,
    /// The address-of operator). Bind the block in its own scope to distinguish
    /// references to outer variables from uses of its parameters and locals.
    pub(super) fn record_anonymous_captures(&mut self, parameters: &[Parameter], body: &Stmt) {
        self.quietly(|binder| {
            binder.enter_scope();
            binder.push_function_frame(None, false);
            for parameter in parameters {
                let ty = binder.resolve_type_ref(&parameter.ty);
                binder.declare_local(&parameter.name, ty);
            }
            let handlers = binder.enter_function_body();
            binder.merge_next_scope_into_current();
            binder.bind_statement(body);
            binder.exit_function_body(handlers);
            binder.pop_function_frame();
            binder.exit_scope();
        });
    }

    pub(super) fn record_fixed_reference_parameters(&mut self) {
        let (Some(scope), Some(method)) = (self.innermost_scope_id(), &self.current_method) else {
            return;
        };
        for name in method
            .ref_parameter_names
            .iter()
            .chain(&method.out_parameter_names)
        {
            self.fixed_addresses
                .entry(scope)
                .or_default()
                .entry(name.clone())
                .or_default()
                .by_reference = true;
        }
    }

    /// Treat an input parameter as moveable even when the caller passes a
    /// fixed variable (ECMA-334 7th ed 23.4, Fixed and moveable variables).
    pub(super) fn record_fixed_input(&mut self, name: alloc::boxed::Box<str>) {
        if let Some(scope) = self.innermost_scope_id() {
            self.fixed_addresses
                .entry(scope)
                .or_default()
                .entry(name)
                .or_default()
                .by_reference = true;
        }
    }

    fn buffer_local(&mut self, name: &str) -> Option<&mut LocalAddresses> {
        let (depth, declaration) = self.local_declaration(name)?;
        if declaration.reference.is_some() {
            return None;
        }
        let local = self.fixed_addresses
            .entry(self.scope_ids[depth])
            .or_default()
            .entry(name.into())
            .or_default();
        (!local.by_reference).then_some(local)
    }

    pub(super) fn buffer_local_is_fixed(&mut self, name: &str) -> bool {
        self.buffer_local(name).is_some()
    }

    /// A buffer in a local or value parameter is fixed unless the variable is
    /// captured (C# 3.0 spec, 18.3, Fixed and moveable variables). Remember the
    /// pointer use so a capture later in the scope can still invalidate it.
    pub(super) fn remember_buffer_use(&mut self, name: &str, span: Span, indexed: bool) -> bool {
        // Direct indexing also works if the local moves into a closure
        // (ECMA-334 7th ed 23.8.3, Fixed-size buffers in expressions).
        let can_capture = indexed && self.language_version() == LanguageVersion::CSharp7_3;
        let Some(local) = self.buffer_local(name) else {
            return false;
        };
        if !can_capture && local.first_unpinned.is_none_or(|first| span.start < first.start) {
            local.first_unpinned = Some(span);
        }
        true
    }

    /// A local can become moveable after the initializer has been bound.
    /// In C# 3 and 4 only a capture makes the pin legal, so only then can a
    /// conversion error matter (C# 3.0 spec, 7.14.4.1, Captured outer variables).
    pub(super) fn record_buffer_pin(
        &mut self, name: &str, span: Span, mismatch: Option<(&TypeSymbol, &TypeSymbol)>,
    ) -> bool {
        let version = self.language_version();
        let Some(local) = self.buffer_local(name) else {
            return false;
        };
        if version >= LanguageVersion::CSharp8 {
            self.report(Diagnostic::new(DiagnosticKind::AlreadyFixedAddress, span));
        } else {
            local.pinned.push(span);
            if version <= LanguageVersion::CSharp4 && let Some((from, to)) = mismatch {
                local.buffer_conversions.push((span, from.clone(), to.clone()));
            }
        }
        true
    }

    fn finish_buffer_uses(&mut self, local: &LocalAddresses) {
        if local.captured {
            for (span, from, to) in &local.buffer_conversions {
                self.report_no_implicit_conversion(from, to, *span);
            }
        }
    }

    /// A fixed initializer can pin the variable that follows its leading
    /// ampersand (ECMA-334 2nd ed 25.6, The fixed statement).
    pub(crate) fn check_fixed_address(&mut self, syntax: &Expr, init: &BoundExpr) {
        let address = without_parentheses(syntax);
        let (ExprKind::AddressOf(_), BoundExprKind::AddressOf { operand }) =
            (&address.kind, &init.kind)
        else {
            return;
        };
        self.check_address_storage(operand, address.span, true);
    }

    /// A struct field shares the storage of its receiver. Follow the receiver
    /// to decide whether the variable needs pinning (ECMA-334 2nd ed 25.3,
    /// Fixed and moveable variables, and 25.6, The fixed statement).
    pub(super) fn check_address_storage(&mut self, mut variable: &BoundExpr, span: Span, pinning: bool) {
        loop {
            match &variable.kind {
                BoundExprKind::Checked(inner) | BoundExprKind::Unchecked(inner) => variable = inner,
                BoundExprKind::FieldAccess { receiver, field: Some(field), .. }
                    if !field.is_static && self.is_value_type(&receiver.ty) =>
                {
                    variable = receiver;
                }
                _ => break,
            }
        }
        if variable.ty.is_error() {
            return;
        }
        let moveable = match &variable.kind {
            BoundExprKind::Local(name) => {
                let Some((depth, declaration)) = self.local_declaration(name) else {
                    return;
                };
                if declaration.constant.is_some() {
                    return;
                }
                if declaration.reference.is_some() {
                    true
                } else {
                    let local = self
                        .fixed_addresses
                        .entry(self.scope_ids[depth])
                        .or_default()
                        .entry(name.clone())
                        .or_default();
                    if pinning {
                        local.pinned.push(span);
                        return;
                    }
                    if local.first_unpinned.is_none_or(|first| span.start < first.start) {
                        local.first_unpinned = Some(span);
                    }
                    local.by_reference
                }
            }
            BoundExprKind::Dereference { operand }
            | BoundExprKind::ElementAccess { receiver: operand, .. } => {
                !matches!(operand.ty, TypeSymbol::Pointer(_))
            }
            BoundExprKind::FieldAccess { .. } | BoundExprKind::This | BoundExprKind::RefValue { .. } => true,
            _ => return,
        };
        if moveable && !pinning {
            self.report(Diagnostic::new(DiagnosticKind::MoveableVariableAddress, span));
        } else if !moveable && pinning {
            self.report(Diagnostic::new(DiagnosticKind::AlreadyFixedAddress, span));
        }
    }

    /// A variable's address, an array or a string supplies a pointer that must
    /// convert implicitly to the declared type (ECMA-334 2nd ed 25.6, The fixed
    /// statement). The binder checks a buffer conversion before pinning its first
    /// element. Arrays and strings keep their own rules even when the library
    /// provides the pinnable pattern (ECMA-334 7th ed 23.7, The fixed statement).
    ///
    pub(crate) fn check_fixed_initializer(
        &mut self, syntax: &Expr, init: BoundExpr, target: &TypeSymbol,
    ) -> BoundExpr {
        let mut error_span = syntax.span;
        // A wrapped address first binds as an ordinary expression. Remove only
        // its own error so that an address inside an index keeps its diagnostic.
        if self.language_version >= LanguageVersion::CSharp8
            && matches!(syntax.kind, ExprKind::Parenthesized(_) | ExprKind::Cast { .. })
        {
            let outer = without_parentheses(syntax);
            let mut address = outer;
            while let ExprKind::Cast { operand, .. } = &address.kind {
                address = without_parentheses(operand);
            }
            if matches!(address.kind, ExprKind::AddressOf(_))
                && let Some(index) = self.diagnostics.iter().rposition(|d| {
                    d.span == address.span && matches!(d.kind, DiagnosticKind::MoveableVariableAddress)
                })
            {
                self.diagnostics.remove(index);
                error_span = outer.span;
            }
        }
        let pointer = match &init.ty {
            TypeSymbol::Error => return init,
            TypeSymbol::ByRef(_) if self.buffer_address_member(&init).is_some() => return init,
            TypeSymbol::Pointer(_) if matches!(init.kind, BoundExprKind::AddressOf { .. }) => {
                Some(init.ty.clone())
            }
            TypeSymbol::Array { element, .. } => {
                if element.is_error() {
                    return init;
                }
                self.gate_pinned_element(element, without_parentheses(syntax).span);
                Some(TypeSymbol::Pointer(element.clone()))
            }
            TypeSymbol::Special(SpecialType::String) => {
                Some(TypeSymbol::Pointer(Box::new(TypeSymbol::Special(SpecialType::Char))))
            }
            _ => None,
        };
        if let Some(pointer) = pointer {
            let span = without_parentheses(syntax).span;
            if matches!(target, TypeSymbol::Pointer(element) if !element.is_error())
                && !has_implicit_conversion(&pointer, target)
                && !self.diagnostics.iter().any(|d| {
                    d.span == span && matches!(
                        d.kind,
                        DiagnosticKind::MoveableVariableAddress | DiagnosticKind::AlreadyFixedAddress
                    )
                })
            {
                self.report_no_implicit_conversion(&pointer, target, span);
            }
            return init;
        }
        self.lower_pattern_pin(init, target, syntax.span, error_span)
    }

    /// A pinned element has to be unmanaged, which a constructed struct is from C# 8.0 on (C# 8.0 proposal,
    /// Unmanaged constructed types).
    fn gate_pinned_element(&mut self, element: &TypeSymbol, span: Span) {
        if self.managed_kind(element) == super::ManagedKind::UnmanagedWithGenerics {
            self.gate_feature(Feature::UnmanagedConstructedTypes, span);
        }
    }

    fn lower_pattern_pin(
        &mut self, init: BoundExpr, target: &TypeSymbol, span: Span, error_span: Span,
    ) -> BoundExpr {
        let before = self.diagnostics.len();
        let method = self.pinnable_method(&init.ty, span);
        let extension = matches!(method, Err(PinFailure::NoApplicableMethod))
            && self.extension_answers(&init, "GetPinnableReference", span);
        if self.language_version < LanguageVersion::CSharp7_3 || extension {
            self.diagnostics.truncate(before);
        }
        if let Ok(method) = method {
            self.gate_feature(Feature::ExtensibleFixedStatement, span);
            let TypeSymbol::ByRef(element) = &method.return_type else { unreachable!() };
            if self.managed_kind(element) == super::ManagedKind::Managed {
                // The referent must be unmanaged (ECMA-334 7th ed 23.7, The fixed statement).
                let kind = if self.language_version == LanguageVersion::CSharp7_3 {
                    DiagnosticKind::ManagedTypeAddress { type_name: self.short_type_display(element) }
                } else {
                    DiagnosticKind::ManagedPinnableElement(self.short_type_display(element))
                };
                self.report(Diagnostic::new(kind, span));
            }
            self.gate_pinned_element(element, span);
            let pointer = TypeSymbol::Pointer(element.clone());
            if !self.builtin_implicit_conversion(&pointer, target) {
                self.report_no_implicit_conversion(&pointer, target, span);
            }
            return self.pinnable_address(init, method, pointer, span);
        }
        if extension {
            if self.language_version < LanguageVersion::CSharp7_3 {
                self.gate_feature(Feature::ExtensibleFixedStatement, span);
            } else {
                self.gate_feature(Feature::ExtensionGetPinnableReference, span);
            }
        } else if self.language_version < LanguageVersion::CSharp8
            || !self.diagnostics.iter().any(|d| {
                span.start <= d.span.start && d.span.end <= span.end
                    && matches!(d.kind, DiagnosticKind::MoveableVariableAddress)
            })
        {
            // The call of an extension method that does not suit fails with its own error as well.
            if self.language_version >= LanguageVersion::CSharp7_3 {
                self.report_unsuitable_extension(&init, "GetPinnableReference", span, span);
            }
            self.report(Diagnostic::new(DiagnosticKind::NotFixable, error_span));
        }
        init
    }

    /// Resolve the empty call before testing the selected signature. An
    /// optional parameter can make a candidate applicable without giving
    /// it the required signature (ECMA-334 7th ed 23.7, The fixed statement).
    fn pinnable_method(&mut self, ty: &TypeSymbol, span: Span) -> Result<super::MethodReference, PinFailure> {
        const NAME: &str = "GetPinnableReference";
        match self.resolve_member(ty, NAME) {
            MemberResolution::MethodGroup => {}
            MemberResolution::Field(_) | MemberResolution::Property { .. } => {
                self.report(Diagnostic::new(DiagnosticKind::NonInvocableMember {
                    member: super::qualified_member(ty, NAME),
                }, span));
                return Err(PinFailure::NoApplicableMethod);
            }
            _ => return Err(PinFailure::NoApplicableMethod),
        }
        // The empty call has no argument to infer from or to wait for.
        let names = super::argument_names(&[]);
        let trials = super::arguments::CallTrials::default();
        let inference = super::InferenceArguments {
            types: &[],
            names: &names,
            arguments: &[],
            group_output: false,
            static_import: false,
            inferred_out: &[],
            trials: &trials,
        };
        let applicable = |binder: &Binder, method: &crate::symbols::MethodSymbol| {
            super::is_applicable_at(binder, method, &[], &[], binder.language_version)
        };
        let set = match self.invocation_candidates(ty, NAME, &[], &inference, span, |_| Some(false), applicable) {
            Ok(set) => set,
            Err(kind) => {
                self.report(Diagnostic::new(kind, span));
                return Err(PinFailure::NoApplicableMethod);
            }
        };
        let before = self.diagnostics.len();
        let method = self.resolve_call_or_uninferable(NAME, ty, &set, true, &[], &[], &names, &[], span);
        let Some(method) = method.filter(|_| self.diagnostics.len() == before) else {
            return Err(if set.candidates.iter().any(|m| applicable(self, m)) {
                PinFailure::InvalidCall
            } else {
                PinFailure::NoApplicableMethod
            });
        };
        let declaring_type = set.interface_owners.iter().enumerate()
            .find(|(i, _)| set.candidates[*i] == method)
            .map(|(_, owner)| owner.clone())
            .unwrap_or_else(|| self.invocation_declaring_type(ty, &method));
        if method.is_static {
            self.report(Diagnostic::new(DiagnosticKind::StaticMemberViaInstance {
                member: super::qualified_method_with_modes(&declaring_type, NAME, &method),
            }, span));
            return Err(PinFailure::InvalidCall);
        }
        if let Some(kind) = self.protected_qualifier_error(
            &declaring_type, method.accessibility, false, super::Receiver::Instance,
            ty, NAME, Some(&method.parameters),
        ) {
            self.report(Diagnostic::new(kind, span));
            return Err(PinFailure::InvalidCall);
        }
        if method.is_vararg || !method.parameters.is_empty()
            || !matches!(method.return_type, TypeSymbol::ByRef(_))
        {
            self.report(Diagnostic::new(DiagnosticKind::InvalidPinnableSignature {
                receiver: self.short_type_display(ty),
                method: super::qualified_method_with_modes(&declaring_type, NAME, &method),
            }, span));
            return Err(PinFailure::InvalidCall);
        }
        self.check_obsolete_call(&declaring_type, &method, None, span, &applicable);
        let declaring_instantiation = self.declaring_instantiation_of(&declaring_type, NAME, &[]);
        Ok(super::MethodReference {
            declaring_type,
            is_vararg: false,
            name: method.name,
            parameters: method.parameters,
            return_type: method.return_type,
            is_static: false,
            instantiation: None,
            declaring_instantiation,
        })
    }

    // A captured variable can supply an array, an index or another part
    // of the initializer without having its own address taken (ECMA-334
    // 4th ed 27.6, The fixed statement). C# 3 and 4 allow these uses
    // (C# 3.0 spec, 18.6, and C# 4.0 spec, 18.6, The fixed statement).
    // The restriction returns in ECMA-334 5th ed 23.7, The fixed statement.
    pub(super) fn record_fixed_initializer_uses(&mut self, name: &str, depth: usize, span: Span) {
        let Some((initializer, outer_scopes)) = self.fixed_initializer else {
            return;
        };
        if self.in_nameof || depth >= outer_scopes || span.start < initializer.start || span.end > initializer.end {
            return;
        }
        let version = self.language_version();
        if version == LanguageVersion::CSharp2
            || (LanguageVersion::CSharp5..LanguageVersion::CSharp8).contains(&version)
        {
            self.fixed_addresses.entry(self.scope_ids[depth]).or_default()
                .entry(name.into()).or_default().initializer_uses.insert(span);
        }
    }

    pub(crate) fn captured_in_scope(&self, name: &str) -> bool {
        self.innermost_scope_id()
            .and_then(|scope| self.fixed_addresses.get(&scope))
            .and_then(|locals| locals.get(name))
            .is_some_and(|local| local.captured)
    }

    fn check_captured_initializer(&mut self, name: &str, local: &LocalAddresses) {
        if !local.captured {
            return;
        }
        for &span in &local.initializer_uses {
            // The address check already covers a pin of this variable or
            // one of its struct fields. Other variables in an address
            // expression have separate entries.
            if local.pinned.iter().chain(&local.first_unpinned)
                .any(|address| address.start <= span.start && span.end <= address.end)
            {
                continue;
            }
            self.report(Diagnostic::new(DiagnosticKind::CapturedFixedInitializer(name.into()), span));
        }
    }

    /// Keep the managed address of the returned variable until the pinned
    /// local receives it (ECMA-334 7th ed 23.7, The fixed statement).
    fn pinnable_address(
        &mut self, receiver: BoundExpr, method: super::MethodReference, pointer: TypeSymbol, span: Span,
    ) -> BoundExpr {
        use alloc::boxed::Box;
        use lamella_syntax::ast::Literal;

        let mut spilled = Vec::new();
        let mut receiver = receiver;
        let usage = self.receiver_use(&receiver, || self.readonly_method(&method).receiver);
        self.warn_this_copy(&receiver, &usage, span, |binder| binder.ref_call_display(&method, 0, false).0);
        self.spill_call_receiver(&mut receiver, usage, false, &mut spilled);
        let condition = if self.satisfies_value_type_constraint(&receiver.ty) {
            None
        } else {
            // Guard the GetPinnableReference call (ECMA-334 7th ed 23.7,
            // The fixed statement) with a null test on the saved receiver.
            // This yields a null address for a null receiver without calling
            // an overloaded equality operator.
            if spilled.is_empty() {
                receiver = self.spill_named_receiver(receiver, &mut spilled);
            }
            let test = if self.is_bare_type_parameter(&receiver.ty) {
                self.convert(receiver.clone(), &TypeSymbol::Special(SpecialType::Object))
            } else {
                receiver.clone()
            };
            Some(self.bind_null_pattern(test, span))
        };
        let call = BoundExpr {
            ty: method.return_type.clone(),
            kind: BoundExprKind::Call {
                callee: Box::new(BoundExpr {
                    kind: BoundExprKind::MethodGroup {
                        receiver_is_explicit: true,
                        receiver: Box::new(receiver),
                        name: method.name.clone(),
                    },
                    ty: TypeSymbol::Error,
                }),
                arguments: Vec::new(),
                method: Some(method),
            },
        };
        let Some(condition) = condition else { return Self::spilling(call, spilled) };
        let address = BoundExpr {
            ty: call.ty.clone(),
            kind: BoundExprKind::Conditional {
                condition: Box::new(condition),
                when_true: Box::new(BoundExpr {
                    ty: pointer,
                    kind: BoundExprKind::Literal(Literal::Null),
                }),
                when_false: Box::new(call),
            },
        };
        Self::spilling(address, spilled)
    }

    /// The binder can encounter an address before it sees the capture that
    /// makes the variable moveable (ECMA-334 4th ed 27.5.4, The address-of
    /// operator). C# 3 and 4 allow pinning the captured variable
    /// (C# 3.0 spec, 7.14.4.1, Captured outer variables).
    /// C# 5 forbids it again (ECMA-334 5th ed 12.16.6.2, Captured outer variables).
    pub(super) fn finish_fixed_addresses(&mut self, scope: ScopeId) {
        let Some(locals) = self.fixed_addresses.remove(&scope) else {
            return;
        };
        let version = self.language_version();
        for (name, local) in locals {
            self.finish_buffer_uses(&local);
            if local.by_reference {
                continue;
            }
            self.check_captured_initializer(&name, &local);
            if !local.captured || version >= LanguageVersion::CSharp8 {
                for &span in &local.pinned {
                    // Only now do we know the local needs no pinning. Its address
                    // cannot serve as an initializer, so keep just the storage
                    // error at that address (ECMA-334 2nd ed 25.6, The fixed statement).
                    if let Some(error) = self.diagnostics.iter_mut().rev().find(|d| {
                        d.span == span && matches!(d.kind, DiagnosticKind::ExplicitConversionExists { .. })
                    }) {
                        error.kind = DiagnosticKind::AlreadyFixedAddress;
                    } else {
                        self.report(Diagnostic::new(DiagnosticKind::AlreadyFixedAddress, span));
                    }
                }
            }
            if !local.captured {
                continue;
            }
            let can_pin = matches!(version, LanguageVersion::CSharp3 | LanguageVersion::CSharp4);
            let forbidden = local.pinned.iter().copied().filter(|_| !can_pin);
            if let Some(first) = forbidden.chain(local.first_unpinned).min_by_key(|span| span.start) {
                self.report(Diagnostic::new(
                    DiagnosticKind::AddressOfCapturedLocal(name),
                    first,
                ));
            }
        }
    }
}
