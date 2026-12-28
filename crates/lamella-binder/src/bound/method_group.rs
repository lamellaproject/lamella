//! Method-group applicability, target selection and delegate signature validation.

mod imported;

use super::{
    Better, Binder, BoundExpr, BoundExprKind, ClosedFrom, Diagnostic, DiagnosticKind, Judged,
    LanguageVersion, MemberLookupWalk, MethodInstantiation, MethodSymbol, Receiver, Span, TypeKind,
    TypeSymbol, argument_display, argument_type, best_candidate, better_conversion, definition_of,
    map_arguments, qualified_method_with_modes, receiver_category, without_parentheses,
};
use alloc::{boxed::Box, format, string::ToString, vec::Vec};
use lamella_syntax::ast::{Expr, ExprKind};

mod reference_outputs;

#[derive(Default)]
struct DelegateErrors {
    inference: Option<DiagnosticKind>,
    constraint: Option<DiagnosticKind>,
}

/// A positional argument has no corresponding parameter after a misplaced
/// name (ECMA-334 7th ed 12.6.2.2, Corresponding parameters). Check each
/// overload before ranking because the same name can occupy different slots.
pub(super) fn misplaced_name(method: &MethodSymbol, names: &[Option<(&str, Span)>]) -> bool {
    let Some(last) = names.iter().rposition(Option::is_none) else {
        return false;
    };
    names[..last].iter().enumerate().any(|(index, entry)| {
        entry.is_some_and(|(name, _)| method.parameter_name(index) != Some(name))
    })
}

impl Binder {
    pub(crate) fn check_local_initializer_conversion(
        &mut self,
        value: &BoundExpr,
        declared: &TypeSymbol,
        declarator: Span,
        expr: &Expr,
    ) {
        let first = self.diagnostics.len();
        self.with_delegate_conversion_span(declarator, Some(expr), |binder| {
            binder.check_assignable(value, declared, declarator)
        });
        // CS0176 identifies the entire access, including the instance.
        if matches!(value.kind, BoundExprKind::MethodGroup { receiver_is_explicit: true, .. }) {
            for diagnostic in &mut self.diagnostics[first..] {
                if diagnostic.span == declarator
                    && matches!(diagnostic.kind, DiagnosticKind::StaticMemberViaInstance { .. })
                {
                    diagnostic.span = without_parentheses(expr).span;
                }
            }
        }
    }

    // Some conversion checks receive the span of the enclosing operation. CS1618
    // identifies the written delegate conversion (ECMA-334 2nd ed 24.4.2, The
    // Conditional attribute). Nested operations supply their own locations.
    pub(crate) fn with_delegate_conversion_span<T>(
        &mut self,
        context: Span,
        written: Option<&Expr>,
        bind: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let first = self.diagnostics.len();
        let operand = written.map(|expr| {
            let expr = without_parentheses(expr);
            let method = match &expr.kind {
                ExprKind::ConstructedType { name, .. } => name.as_ref(),
                _ => expr,
            };
            let location = match &method.kind {
                ExprKind::MemberAccess { name, .. } => name.span,
                _ => method.span,
            };
            (context, location)
        });
        let enclosing = core::mem::replace(&mut self.delegate_operand_span, operand);
        let result = bind(self);
        self.delegate_operand_span = enclosing;
        if let (Some(written), Some((_, location))) = (written, operand) {
            for diagnostic in &mut self.diagnostics[first..] {
                if diagnostic.span == context
                    && let Some(site) = Self::delegate_target_error_span(
                        written, context, &diagnostic.kind, self.language_version,
                    )
                {
                    diagnostic.span = site;
                    continue;
                }
                let conversion_span = match diagnostic.kind {
                    DiagnosticKind::PartialMethod(crate::program::partial_methods::PartialMethodError::Delegate) => Some(context),
                    DiagnosticKind::ConditionalDelegate(_) => Some(context),
                    DiagnosticKind::MethodGroupToObject(_) => Some(context),
                    // An assignment can also report an abstract event on the
                    // left. Move only the diagnostic on the method group.
                    DiagnosticKind::AbstractBaseMember { .. } => Some(location),
                    _ => None,
                };
                if let Some(span) = conversion_span
                    && (diagnostic.span == span || diagnostic.span == written.span)
                {
                    diagnostic.span = without_parentheses(written).span;
                }
                // From C# 7.3, point CS0236 at the method group inside the cast, as .NET's compilers do.
                if matches!(diagnostic.kind, DiagnosticKind::FieldInitializerReference { .. })
                    && diagnostic.span == written.span
                    && self.language_version >= LanguageVersion::CSharp7_3
                    && let ExprKind::Cast { target, operand } = &written.kind
                    && target.span == context
                {
                    diagnostic.span = without_parentheses(operand).span;
                }
            }
        }
        result
    }

    /// Inference uses the delegate parameters (ECMA-334 4th ed 25.6.5,
    /// Using a generic method with a delegate). Point to the whole group.
    /// From C# 7.3, constraints and return types also affect applicability
    /// (ECMA-334 7th ed 12.6.4.2, Applicable function member). Earlier casts
    /// report those failures on the conversion itself.
    fn delegate_target_error_span(
        written: &Expr,
        context: Span,
        kind: &DiagnosticKind,
        version: LanguageVersion,
    ) -> Option<Span> {
        let group = match &written.kind {
            ExprKind::Cast { target, operand } if target.span == context => without_parentheses(operand),
            _ => without_parentheses(written),
        };
        if !matches!(
            group.kind,
            ExprKind::Name { .. } | ExprKind::MemberAccess { .. } | ExprKind::ConstructedType { .. }
        ) {
            return None;
        }
        match kind {
            DiagnosticKind::TypeArgumentsCannotBeInferred { .. } => Some(group.span),
            DiagnosticKind::WrongDelegateReturnType { .. }
            | DiagnosticKind::DelegateRefMismatch { .. }
            | DiagnosticKind::TypeArgumentMustBeReferenceType { .. }
            | DiagnosticKind::TypeArgumentMustBeValueType { .. }
            | DiagnosticKind::TypeArgumentMustBeUnmanaged { .. }
            | DiagnosticKind::TypeArgumentNeedsDefaultConstructor { .. }
            | DiagnosticKind::TypeArgumentNoConversionToConstraint { .. }
            | DiagnosticKind::ByRefLikeTypeArgument { .. }
            | DiagnosticKind::PointerTypeArgument(_)
            | DiagnosticKind::StaticTypeArgument(_) => {
                if version < LanguageVersion::CSharp7_3 && matches!(written.kind, ExprKind::Cast { .. }) {
                    Some(written.span)
                } else {
                    Some(group.span)
                }
            }
            _ => None,
        }
    }

    pub(super) fn delegate_invoke_signature(&self, ty: &TypeSymbol) -> Option<MethodSymbol> {
        self.type_info_of(ty)
            .filter(|info| info.kind == TypeKind::Delegate)
            .and_then(|info| {
                info.methods
                    .iter()
                    .find(|method| &*method.name == "Invoke")
                    .cloned()
            })
    }

    pub(super) fn method_group_on_ref_struct(&self, group: &BoundExpr) -> bool {
        self.language_version >= LanguageVersion::CSharp7_2
            && matches!(&group.kind, BoundExprKind::MethodGroup { receiver, .. }
                if self.type_is_by_ref_like(&receiver.ty))
    }

    fn no_delegate_target(argument: &BoundExpr, delegate: &TypeSymbol) -> DiagnosticKind {
        let method = match &argument.kind {
            BoundExprKind::MethodGroup { name, .. } => name.clone(),
            _ => "method group".into(),
        };
        DiagnosticKind::NoOverloadMatchesDelegate {
            method,
            delegate: delegate.to_string().into(),
        }
    }

    fn delegate_constraint_error(&self, owner: &TypeSymbol, origin: &ClosedFrom) -> Option<DiagnosticKind> {
        let method = &origin.definition;
        for (index, argument) in origin.arguments.iter().enumerate() {
            let Some(bounds) = method.constraints_on(index) else { continue };
            if bounds.is_empty() && !self.type_is_by_ref_like(argument) && !self.is_static_class(argument) {
                continue;
            }
            let bounds = bounds.substituted(&method.type_parameters, &origin.arguments);
            let errors = self.type_argument_errors(
                argument,
                &bounds,
                &method.type_parameters[index].name,
                &Self::quote_method_candidate(owner, method),
            );
            if let Some(error) = errors.into_iter().next() {
                return Some(error);
            }
        }
        None
    }

    /// The delegate supplies one input for each parameter after the
    /// receiver. Keep the receiver in the inference and ranking inputs
    /// (C# 3.0 spec, 6.6, Method group conversions).
    fn delegate_candidate(
        &self,
        owner: &TypeSymbol,
        method: MethodSymbol,
        invoke: &MethodSymbol,
        receiver: Option<&BoundExpr>,
        inputs: &[TypeSymbol],
        explicit: Option<&[TypeSymbol]>,
        filter_return: bool,
        errors: &mut DelegateErrors,
    ) -> Option<(MethodSymbol, Option<Box<ClosedFrom>>)> {
        let skip = usize::from(receiver.is_some());
        if method.parameters.len() != inputs.len()
            || (receiver.is_some() && Self::has_input_receiver(&method))
        {
            return None;
        }
        let (candidate, origin) = if let Some(arguments) = explicit {
            // Substitution checks the written arity before testing the
            // candidate against the delegate (ECMA-334 4th ed 14.3,
            // Member lookup, and 25.6.5, Using a generic method with a delegate).
            let closed = method.instantiate(arguments)?;
            if self.invalid_parameter_type(&closed).is_some() {
                return None;
            }
            (closed, Some(Box::new(ClosedFrom {
                definition: method, arguments: arguments.to_vec(), inferred: false,
            })))
        } else if method.type_parameters.is_empty()
            || self.language_version == LanguageVersion::CSharp1
        {
            (method, None)
        } else {
            // The delegate's return type supplies no inference
            // (ECMA-334 4th ed 25.6.5, Using a generic method with a delegate).
            let inferred = if self.language_version == LanguageVersion::CSharp2 {
                crate::infer::infer_method_type_arguments(self, &method, inputs)
            } else if receiver.is_some() && matches!(method.parameters[0], TypeSymbol::ByRef(_)) {
                let mut by_ref = inputs.to_vec();
                by_ref[0] = TypeSymbol::ByRef(Box::new(inputs[0].clone()));
                super::infer3::infer_delegate_inputs(self, &method, &by_ref)
            } else {
                super::infer3::infer_delegate_inputs(self, &method, inputs)
            };
            let Some(arguments) = inferred else {
                errors.inference.get_or_insert_with(|| DiagnosticKind::TypeArgumentsCannotBeInferred {
                    candidate: Self::quote_method_candidate(owner, &method),
                });
                return None;
            };
            let closed = method.instantiate(&arguments)?;
            if self.invalid_parameter_type(&closed).is_some() {
                return None;
            }
            (closed, Some(Box::new(ClosedFrom { definition: method, arguments, inferred: true })))
        };
        if let Some(value) = receiver {
            self.extension_receiver_conversion(value, &candidate.parameters[0])?;
        }
        if !candidate.parameters[skip..].iter().zip(&invoke.parameters).all(|(parameter, input)| {
            if self.language_version == LanguageVersion::CSharp1
                || matches!(parameter, TypeSymbol::ByRef(_))
                || matches!(input, TypeSymbol::ByRef(_))
            {
                parameter == input
            } else {
                self.converts(input, parameter)
            }
        }) || (filter_return
            && !self.delegate_return_matches(owner, &candidate, origin.as_deref(), invoke))
        {
            return None;
        }
        if self.language_version >= LanguageVersion::CSharp4
            && let Some(pointer) = origin.as_deref().and_then(ClosedFrom::pointer_error)
        {
            errors.inference.get_or_insert(DiagnosticKind::PointerTypeArgument(pointer));
            return None;
        }
        // From C# 7.3, a failed constraint excludes this method
        // (ECMA-334 7th ed 12.6.4.2, Applicable function member).
        if self.language_version >= LanguageVersion::CSharp7_3
            && let Some(open) = &origin
            && let Some(error) = self.delegate_constraint_error(owner, open)
        {
            errors.constraint.get_or_insert(error);
            return None;
        }
        Some((candidate, origin))
    }

    /// A delegate supplies its parameters as arguments in normal form
    /// (ECMA-334 4th ed 14.5.10.3, Delegate creation expressions). Keep the
    /// generic definition with its candidate so the emitter can name it
    /// even when multiple overloads close to the same signature.
    fn select_delegate_target(
        &self,
        argument: &BoundExpr,
        delegate: &TypeSymbol,
        filter_return: bool,
    ) -> Result<(TypeSymbol, MethodSymbol, Option<Box<ClosedFrom>>), DiagnosticKind> {
        let no_match = || Self::no_delegate_target(argument, delegate);
        let Some(invoke) = self.delegate_invoke_signature(delegate) else {
            return Err(no_match());
        };
        let BoundExprKind::MethodGroup { receiver, name, receiver_is_explicit } = &argument.kind else {
            return Err(no_match());
        };
        let explicit = super::explicit_group_arguments(&argument.ty);
        let imported = self.is_imported_group(argument);
        let search_extensions = self.extension_group_receiver(receiver, *receiver_is_explicit);
        let walk = self.receiver_member_walk(&receiver.ty);
        let interface_lookup = !matches!(walk, MemberLookupWalk::Classes(_));
        let mut interfaces = Vec::new();
        let mut candidates = Vec::new();
        let needs_static = self.initializer_needs_static_method(argument);
        let mut instance_fallback = None;
        let mut errors = DelegateErrors::default();
        for (owner, tier) in self.invocable_method_tiers(&receiver.ty, name, walk) {
            let mut applicable = Vec::new();
            for method in tier {
                if (imported && Self::is_extension_method(&method))
                    || method.parameters.len() != invoke.parameters.len()
                {
                    continue;
                }
                if method.signature_parameter_modes().ne(invoke.signature_parameter_modes()) {
                    continue;
                }
                if let Some(candidate) = self.delegate_candidate(
                    &owner, method, &invoke, None, &invoke.parameters, explicit, filter_return, &mut errors,
                ) {
                    applicable.push(candidate);
                }
            }
            if applicable.is_empty() {
                continue;
            }
            // In C# 7.3 the receiver must be available before a method can
            // exclude base methods (ECMA-334 7th ed 12.6.4.2, Applicable
            // function member, and 10.8, Method group conversions). Keep the
            // nearest instance overloads for CS0120 if no static method applies.
            if needs_static {
                if applicable.iter().any(|(m, _)| m.is_static) {
                    applicable.retain(|(m, _)| m.is_static);
                } else if self.language_version == LanguageVersion::CSharp7_3 {
                    instance_fallback.get_or_insert((owner, applicable));
                    continue;
                }
            }
            if interface_lookup && self.declared_kind(&owner) == Some(TypeKind::Interface) {
                interfaces.push((owner, applicable));
                continue;
            }
            candidates.extend(applicable.into_iter().map(|method| (owner.clone(), method)));
            break;
        }
        if !interfaces.is_empty() {
            candidates = self.most_derived_interface_methods(interfaces);
            if self.invocation_requires_one_declaring_type()
                && candidates.windows(2).any(|pair| pair[0].0 != pair[1].0)
            {
                return Err(DiagnosticKind::AmbiguousCall { method: name.clone() });
            }
        }
        // Only an applicable ordinary method stops extension lookup
        // (C# 3.0 spec, 7.5.5.2, Extension method invocations). From
        // C# 7.3 that test also checks the kind of receiver (ECMA-334
        // 7th ed 12.6.4.2, Applicable function member).
        let mut extended = Vec::new();
        let mut inputs = &invoke.parameters;
        if search_extensions
            && candidates.iter().all(|(owner, (method, _))| {
                (self.language_version >= LanguageVersion::CSharp7_3 && method.is_static)
                    || !self.ordinary_method_accessible(receiver, owner, method)
            })
        {
            extended.push(receiver.ty.clone());
            extended.extend_from_slice(&invoke.parameters);
            for tier in self.extension_scopes(name) {
                let mut applicable = Vec::new();
                for (owner, methods) in tier {
                    for method in methods {
                        if method.signature_parameter_modes().skip(1).ne(invoke.signature_parameter_modes()) {
                            continue;
                        }
                        if let Some(candidate) = self.delegate_candidate(
                            &owner, method, &invoke, Some(receiver), &extended, explicit, filter_return, &mut errors,
                        ) {
                            applicable.push((owner.clone(), candidate));
                        }
                    }
                }
                if !applicable.is_empty() {
                    candidates = applicable;
                    inputs = &extended;
                    break;
                }
            }
        }
        if candidates.is_empty()
            && let Some((owner, methods)) = instance_fallback
        {
            candidates.extend(methods.into_iter().map(|method| (owner.clone(), method)));
        }
        if candidates.is_empty() {
            return Err(errors.constraint.or(errors.inference).unwrap_or_else(no_match));
        }
        let methods: Vec<_> = candidates.iter().map(|(_, (method, _))| method).collect();
        let chosen = best_candidate(self, &methods, inputs, &[], self.language_version)
            .ok_or_else(|| DiagnosticKind::AmbiguousCall { method: name.clone() })?;
        let index = methods.iter().position(|&m| core::ptr::eq(m, chosen)).unwrap();
        let (owner, (chosen, origin)) = candidates.swap_remove(index);
        let declaring = if self.is_reduced_extension(argument, &chosen)
            || (interface_lookup && self.declared_kind(&owner) == Some(TypeKind::Interface))
        {
            owner
        } else if origin.is_some() || chosen.parameters.iter().any(|ty| matches!(ty, TypeSymbol::ByRef(_))) {
            self.method_declaring_type(&receiver.ty, &chosen)
        } else {
            self.declaring_type_in_chain(&receiver.ty, name, &chosen.parameters)
        };
        Ok((declaring, chosen, origin))
    }

    pub(super) fn delegate_target_instantiation(
        &self,
        argument: &BoundExpr,
        delegate: &TypeSymbol,
    ) -> Option<Box<MethodInstantiation>> {
        let filter_return = self.language_version >= LanguageVersion::CSharp7_3;
        let (_, _, origin) = self.select_group_target(argument, delegate, filter_return).ok()?;
        let ClosedFrom { definition, arguments, .. } = *origin?;
        Some(Box::new(MethodInstantiation {
            arguments,
            type_parameters: definition.type_parameters,
            parameters: definition.parameters,
            return_type: definition.return_type,
        }))
    }

    pub(super) fn method_group_output(
        &self,
        argument: &BoundExpr,
        delegate: &TypeSymbol,
    ) -> Option<TypeSymbol> {
        let (_, target, _) = self.select_group_target(argument, delegate, false).ok()?;
        (target.type_parameters.is_empty() && !target.return_type.is_void()).then_some(target.return_type)
    }

    pub(super) fn method_group_target(
        &self,
        argument: &BoundExpr,
        delegate: &TypeSymbol,
    ) -> Result<(TypeSymbol, MethodSymbol), DiagnosticKind> {
        let (declaring, target, origin) = self.compatible_delegate_target(argument, delegate)?;
        self.check_partial_delegate(&declaring, origin.as_ref().map_or(&target, |open| &open.definition))?;
        if self.is_reduced_extension(argument, &target)
            && !self.satisfies_reference_type_constraint(&target.parameters[0])
        {
            let ty = match &target.parameters[0] {
                TypeSymbol::ByRef(inner) => inner,
                ty => ty,
            };
            let mut method = self.conditional_method_display(&declaring, &target);
            if let Some(open) = &origin {
                let types: Vec<_> = open.arguments.iter().map(|ty| self.short_type_display(ty)).collect();
                method = method.replacen('(', &format!("<{}>(", types.join(", ")), 1).into();
            }
            return Err(DiagnosticKind::ExtensionDelegateOnValue {
                method,
                receiver: self.short_type_display(ty),
            });
        }
        // The attribute belongs to the definition. Its substituted signature
        // can differ, but a conditional method still cannot be a delegate
        // target (ECMA-334 2nd ed 24.4.2, The Conditional attribute).
        if let Some(open) = origin
            && let Some(info) = self.type_info_of(&declaring)
            && let Some(index) = info.methods.iter().position(|m| m == &open.definition)
            && self.is_conditional_provider(&declaring, &info, index)
        {
            return Err(DiagnosticKind::ConditionalDelegate(
                self.conditional_method_display(&declaring, &open.definition),
            ));
        }
        Ok((declaring, target))
    }

    /// A member access takes a namespace, a type or a value before its dot, and a method group is
    /// none of them (ECMA-334 2nd ed 14.1, Expression classifications, and 14.5.4, Member access).
    /// A null-conditional access takes a value (6th ed 11.7.7, Null Conditional Member Access).
    /// The error stands at the group's name and names its first method; where none is accessible it
    /// says so. A group that already has an error draws no second one.
    pub(super) fn refuse_member_of_group(&mut self, written: &Expr, group: &BoundExpr, mark: usize) -> bool {
        let BoundExprKind::MethodGroup { receiver, name, .. } = &group.kind else {
            return false;
        };
        if self.errors_since(mark) {
            return true;
        }
        let arity = match &group.ty {
            TypeSymbol::Instantiation { arguments, .. } => arguments.len(),
            _ => 0,
        };
        let (method, accessible) = self.first_of_group(receiver, name, arity).unwrap_or_else(|| (name.clone(), true));
        let mut place = without_parentheses(written);
        if let ExprKind::ConstructedType { name, .. } = &place.kind {
            place = name;
        }
        let span = match &place.kind {
            ExprKind::MemberAccess { name, .. } => name.span,
            _ => place.span,
        };
        let kind = if accessible {
            DiagnosticKind::MethodUsedAsValue { method }
        } else {
            DiagnosticKind::Inaccessible { member: method }
        };
        self.report(Diagnostic::new(kind, span));
        true
    }

    /// The first method of the group `name` on `receiver`, as an error shows it, and whether it is
    /// accessible: a local function, a member with `arity` type parameters where the group has type
    /// arguments, or an extension method.
    fn first_of_group(&self, receiver: &BoundExpr, name: &str, arity: usize) -> Option<(Box<str>, bool)> {
        if let Some(id) = crate::local_function::LocalFunctionId::from_reference_name(name) {
            return self.local_functions.iter().find(|f| f.id == id).map(|f| (self.local_function_signature(f), true));
        }
        let first = |tiers: &[(TypeSymbol, Vec<MethodSymbol>)], extension: bool| {
            tiers.iter().find_map(|(owner, methods)| {
                let method = methods.iter().find(|method| {
                    (arity == 0 || method.type_parameters.len() == arity)
                        && (!extension || self.extension_group_match(receiver, method))
                })?;
                let accessible = self.is_accessible(&definition_of(owner), method.accessibility);
                Some((self.conditional_method_display(owner, method), accessible))
            })
        };
        let ty = match &receiver.kind {
            BoundExprKind::TypeReference(ty) => ty,
            _ => &receiver.ty,
        };
        first(&self.invocable_method_tiers(ty, name, self.receiver_member_walk(ty)), false)
            .or_else(|| self.extension_scopes(name).iter().find_map(|tier| first(tier, true)))
    }

    /// A method group conversion can exist even when applying it fails
    /// (ECMA-334 4th ed 13.6, Method group conversions). Rank overloads
    /// using the signature, then check the selected method in context.
    /// Retry a failed return filter only to explain the error.
    fn compatible_delegate_target(
        &self,
        argument: &BoundExpr,
        delegate: &TypeSymbol,
    ) -> Result<(TypeSymbol, MethodSymbol, Option<Box<ClosedFrom>>), DiagnosticKind> {
        // ISO-1 requires exactly one compatible method, including its return type
        // (ECMA-334 2nd ed 14.5.10.3, Delegate creation expressions, and 22.1,
        // Delegate declarations). From C# 7.3 a method whose return type is incompatible
        // is not applicable (ECMA-334 7th ed 12.6.4.2, Applicable function member).
        // C# 7.0 to 7.2 select as C# 6 does, because the seventh edition describes C# 7.3.
        let filter_return = self.language_version == LanguageVersion::CSharp1
            || self.language_version >= LanguageVersion::CSharp7_3;
        let (declaring, target, origin) = match self.select_group_target(argument, delegate, filter_return) {
            Ok(target) => target,
            Err(DiagnosticKind::NoOverloadMatchesDelegate { .. })
                if filter_return =>
            {
                self.select_group_target(argument, delegate, false)?
            }
            Err(error) => return Err(error),
        };
        if let Some(pointer) = origin.as_deref().and_then(ClosedFrom::pointer_error) {
            return Err(DiagnosticKind::PointerTypeArgument(pointer));
        }
        // Earlier versions check the selected method's constraints
        // (ECMA-334 4th ed 14.5.5.1, Method invocations).
        if self.language_version < LanguageVersion::CSharp7_3
            && let Some(open) = &origin
            && let Some(error) = self.delegate_constraint_error(&declaring, open)
        {
            return Err(error);
        }
        // A delegate cannot capture a ref struct as its receiver
        // (ECMA-334 7th ed 16.2.3, Ref modifier).
        if !target.is_static && self.method_group_on_ref_struct(argument) {
            return Err(Self::no_delegate_target(argument, delegate));
        }
        let invoke = self
            .delegate_invoke_signature(delegate)
            .ok_or_else(|| Self::no_delegate_target(argument, delegate))?;
        self.check_delegate_result_kind(&declaring, &target, origin.as_deref(), delegate, &invoke)?;
        if !self.delegate_signature_conversion(&target.return_type, &invoke.return_type) {
            let BoundExprKind::MethodGroup { receiver, name, .. } = &argument.kind else {
                return Err(Self::no_delegate_target(argument, delegate));
            };
            return Err(DiagnosticKind::WrongDelegateReturnType {
                method: format!(
                    "{} {}",
                    target.return_type,
                    qualified_method_with_modes(&receiver.ty, name, &target)
                )
                .into(),
            });
        }
        let skip = usize::from(self.is_reduced_extension(argument, &target));
        if !invoke
            .parameters
            .iter()
            .zip(&target.parameters[skip..])
            .all(|(from, to)| self.delegate_signature_conversion(from, to))
        {
            return Err(Self::no_delegate_target(argument, delegate));
        }
        Ok((declaring, target, origin))
    }

    /// Validates the selected method's access and receiver when applying a conversion.
    /// Applicability queries use signature selection without these context checks.
    /// ECMA-334 2nd ed 14.5.10.3 and 4th ed 14.5.10.3 require a valid target context;
    /// 4th ed 13.6 distinguishes conversion existence from its successful application.
    /// C# 3-6 validate after selection (C# 3.0 spec, 6.6 and 7.5.5.1; C# 4.0 spec,
    /// 6.6 and 7.6.5.1; ECMA-334 5th ed 11.8 and 12.7.6.2; 6th ed 10.8 and 11.7.8.2).
    pub(super) fn method_group_conversion_target(
        &self,
        argument: &BoundExpr,
        delegate: &TypeSymbol,
    ) -> Result<(TypeSymbol, MethodSymbol), DiagnosticKind> {
        let (declaring, target) = self.method_group_target(argument, delegate)?;
        let BoundExprKind::MethodGroup {
            receiver,
            name,
            receiver_is_explicit,
        } = &argument.kind
        else {
            return Err(Self::no_delegate_target(argument, delegate));
        };
        let member = || qualified_method_with_modes(&declaring, name, &target);
        if !self.is_accessible(&declaring, target.accessibility) {
            return Err(DiagnosticKind::Inaccessible { member: member() });
        }
        let written_receiver = if *receiver_is_explicit
            || matches!(receiver.kind, BoundExprKind::TypeReference(_))
        {
            receiver_category(receiver)
        } else {
            Receiver::ImplicitThis
        };
        let receiver_kind = match written_receiver {
            Receiver::ImplicitThis if *receiver_is_explicit => Receiver::Instance,
            Receiver::ViaType if self.in_field_initializer && !*receiver_is_explicit => {
                Receiver::ImplicitThis
            }
            other => other,
        };
        let error = match receiver_kind {
            Receiver::ImplicitThis if !target.is_static && !self.in_nameof => {
                if self.in_static_method() {
                    Some(DiagnosticKind::ObjectReferenceRequired { member: member() })
                } else if self.in_field_initializer {
                    Some(DiagnosticKind::FieldInitializerReference { member: member() })
                } else {
                    None
                }
            }
            Receiver::ViaType if !target.is_static => {
                Some(DiagnosticKind::ObjectReferenceRequired { member: member() })
            }
            Receiver::Instance if target.is_static && !self.is_reduced_extension(argument, &target) => {
                Some(DiagnosticKind::StaticMemberViaInstance { member: member() })
            }
            _ => None,
        };
        if let Some(error) = error.or_else(|| {
            self.protected_qualifier_error(
                &declaring,
                target.accessibility,
                target.is_static,
                written_receiver,
                &receiver.ty,
                name,
                Some(&target.parameters),
            )
        }) {
            return Err(error);
        }
        // Only the selected overload needs an implementation when the
        // receiver is base (ECMA-334 2nd ed 14.5.8, Base access, and
        // 14.5.10.3, Delegate creation expressions).
        if target.is_abstract && matches!(receiver.kind, BoundExprKind::Base) {
            return Err(DiagnosticKind::AbstractBaseMember { member: member() });
        }
        // A conditional method and its overrides cannot be delegate targets
        // (ECMA-334 2nd ed 24.4.2, The Conditional attribute).
        if let Some(info) = self.type_info_of(&declaring)
            && let Some(index) = info.methods.iter().position(|method| method == &target)
            && self.is_conditional_provider(&declaring, &info, index)
        {
            return Err(DiagnosticKind::ConditionalDelegate(
                self.conditional_method_display(&declaring, &target),
            ));
        }
        Ok((declaring, target))
    }

    /// Before C# 7.3, an applicable target can still fail compatibility when the
    /// conversion is applied (ECMA-334 6th ed 10.8). Its existence is what call
    /// applicability asks. From C# 7.3 the conversion exists only for a compatible
    /// method (ECMA-334 7th ed 10.8). An instance method of a ref struct never has a
    /// conversion, from C# 7.2, where ref structs begin, because a delegate cannot
    /// capture a ref struct as its receiver (ECMA-334 7th ed 16.2.3, Ref modifier).
    pub(super) fn method_group_matches_delegate(
        &self,
        argument: &BoundExpr,
        parameter: &TypeSymbol,
    ) -> bool {
        if self.language_version >= LanguageVersion::CSharp7_3 {
            self.compatible_delegate_target(argument, parameter).is_ok()
        } else {
            match self.select_delegate_target(argument, parameter, false) {
                Ok((_, target, _)) => target.is_static || !self.method_group_on_ref_struct(argument),
                Err(DiagnosticKind::AmbiguousCall { .. }) => {
                    self.language_version == LanguageVersion::CSharp2
                }
                Err(_) => false,
            }
        }
    }

    /// Tries the normal form first, then the expanded form, using delegate applicability for
    /// method groups and the ordinary expression conversion relation for other arguments.
    pub(super) fn judge_method_group_call<'a>(
        &self,
        method: &'a MethodSymbol,
        arguments: &[BoundExpr],
        names: &[Option<(&str, Span)>],
        inferred: &[usize],
    ) -> Option<Judged<'a>> {
        self.judge_call(method, arguments, names, inferred, &super::arguments::CallTrials::default())
    }

    /// Try each permitted form with the argument types in source order. A lambda
    /// can fit the element of a parameter array when it cannot fit the array
    /// (C# 3.0 spec, 7.4.3.1, Applicable function member).
    pub(super) fn judge_call<'a>(
        &self,
        method: &'a MethodSymbol,
        arguments: &[BoundExpr],
        names: &[Option<(&str, Span)>],
        inferred: &[usize],
        trials: &super::arguments::CallTrials<'_>,
    ) -> Option<Judged<'a>> {
        self.judge_method_group_arguments(method, arguments, names, inferred, trials, false)
    }

    pub(super) fn judge_method_group_arguments<'a>(
        &self,
        method: &'a MethodSymbol,
        arguments: &[BoundExpr],
        names: &[Option<(&str, Span)>],
        inferred: &[usize],
        trials: &super::arguments::CallTrials<'_>,
        allow_missing_receiver: bool,
    ) -> Option<Judged<'a>> {
        if !self.accepts_argument_count_at_version(method, arguments.len()) {
            return None;
        }
        let filled = map_arguments(method, names)?;
        let named_constructor = &*method.name == ".ctor" && names.iter().any(Option::is_some);
        if (named_constructor || !inferred.is_empty()) && misplaced_name(method, names) {
            return None;
        }
        for normal in [true, false] {
            if normal {
                if filled.len() > method.parameters.len()
                    || (method.is_params && filled.last().is_some_and(Option::is_none))
                {
                    continue;
                }
            } else if !method.is_params || !self.expansion_available(method, arguments.len(), |other| {
                self.judge_call(other, arguments, names, inferred, trials).is_some()
            }) {
                continue;
            }
            let judged = super::input_calls::input_call_map(trials.mapped_call(method, &filled, arguments.len(), normal), arguments);
            if judged.types.len() == arguments.len()
                && arguments.iter().zip(&judged.types).enumerate().all(
                    |(index, (argument, parameter))| {
                        if index == 0 && trials.is_extension() {
                            return self.extension_receiver_conversion(argument, parameter).is_some();
                        }
                        if trials.pending(index) {
                            return true;
                        }
                        if let Some(applies) = self.input_peer_applicable(&judged, index, argument) {
                            return applies;
                        }
                        let parameter = judged.input_comparison_type(index);
                        if (named_constructor || trials.has_deferred() || !inferred.is_empty())
                            && let BoundExprKind::Ref { out, .. } = &argument.kind
                        {
                            let slot = judged.parameter_order[index];
                            matches!(parameter, TypeSymbol::ByRef(_))
                                && method.parameter_mode(slot).is_none_or(|mode| {
                                    mode == if *out { super::ParameterMode::Out } else { super::ParameterMode::Ref }
                                })
                                && (inferred.contains(&index) || argument_type(argument) == *parameter)
                        } else if matches!(argument.kind, BoundExprKind::Ref { .. })
                            || matches!(parameter, TypeSymbol::ByRef(_))
                        {
                            argument_type(argument) == *parameter
                        } else if !allow_missing_receiver && self.initializer_needs_static_method(argument) {
                            self.method_group_target(argument, parameter)
                                .is_ok_and(|(_, target)| target.is_static)
                        } else {
                            self.assignable(argument, parameter)
                                || trials.uses_function_type(index, parameter)
                        }
                    },
                )
                && trials.applicable(&judged.types)
            {
                return Some(judged);
            }
        }
        None
    }

    /// Compare conversions in source argument order, including the sixth edition's
    /// preference for a delegate compatible with the selected method-group target.
    pub(super) fn better_method_group_call(
        &self,
        first: &Judged<'_>,
        second: &Judged<'_>,
        arguments: &[BoundExpr],
    ) -> bool {
        first.is_better_by(
            second,
            arguments.len(),
            self.language_version,
            |index, p, q| self.compare_group_argument(&arguments[index], p, q),
        )
    }

    pub(super) fn compare_group_argument(
        &self,
        argument: &BoundExpr,
        p: &TypeSymbol,
        q: &TypeSymbol,
    ) -> Better {
        if matches!(argument.kind, BoundExprKind::MethodGroup { .. })
            && self.language_version >= LanguageVersion::CSharp6
        {
            match (
                self.compatible_delegate_target(argument, p).is_ok(),
                self.compatible_delegate_target(argument, q).is_ok(),
            ) {
                (true, false) => return Better::First,
                (false, true) => return Better::Second,
                _ => {}
            }
        }
        better_conversion(self, &argument_type(argument), p, q, self.language_version)
    }

    pub(super) fn method_group_mismatch(
        &self,
        index: u32,
        argument: &BoundExpr,
        parameter: &TypeSymbol,
    ) -> Option<DiagnosticKind> {
        let error = self.method_group_target(argument, parameter).err()?;
        Some(match error {
            DiagnosticKind::DelegateRefMismatch { .. } => error,
            DiagnosticKind::WrongDelegateReturnType { .. } | DiagnosticKind::AmbiguousCall { .. } => error,
            _ => DiagnosticKind::ArgumentConversion {
                index,
                from: "method group".into(),
                to: parameter.to_string().into(),
            },
        })
    }

    /// Failed calls first explain an incompatible supplied argument. A metadata default
    /// unavailable in the selected edition cannot hide an earlier type error.
    pub(super) fn report_method_group_call_failure(
        &mut self,
        name: &str,
        declaring: &TypeSymbol,
        candidates: &[MethodSymbol],
        arguments: &[BoundExpr],
        names: &super::WrittenArguments<'_>,
        inferred: &[usize],
        trials: &super::arguments::CallTrials<'_>,
        span: Span,
    ) {
        for candidate in candidates
            .iter()
            .filter(|c| c.accepts_argument_count(arguments.len()))
        {
            let Some(filled) = map_arguments(candidate, names) else {
                continue;
            };
            if !inferred.is_empty() && misplaced_name(candidate, names) {
                continue;
            }
            // A failed conversion can rule out a candidate before the binder
            // tries its lambdas. Their placeholders have no type to report.
            let normal = (!trials.has_deferred() && !trials.is_element() && inferred.is_empty())
                || !candidate.is_params
                || (filled.len() == candidate.parameters.len()
                    && filled.last().copied().flatten().zip(candidate.parameters.last())
                        .is_some_and(|(i, array)| self.assignable(&arguments[i], array)));
            let mapped = trials.mapped_call(candidate, &filled, arguments.len(), normal);
            let input = mapped.input_receiver_argument().filter(|_| !trials.is_extension());
            for (index, (argument, parameter)) in arguments.iter().zip(&mapped.types).enumerate() {
                if trials.pending(index) || (index == 0 && trials.is_extension()) {
                    continue;
                }
                let kind = if input == Some(index) {
                    if super::input_calls::implicit_receiver_index(&mapped, arguments).is_none() { continue; }
                    let number = index as u32 + 1;
                    match &argument.kind {
                        BoundExprKind::Ref { out: false, .. } => DiagnosticKind::RefArgumentForInput {
                            index: number,
                            current: self.language_version,
                        },
                        BoundExprKind::Ref { out: true, .. } => DiagnosticKind::ArgumentModeForbidden {
                            index: number,
                            keyword: "out".into(),
                        },
                        _ if self.assignable(argument, parameter) => continue,
                        _ => DiagnosticKind::ArgumentConversion {
                            index: number,
                            from: argument_display(&argument.ty),
                            to: format!("in {parameter}").into(),
                        },
                    }
                } else if !inferred.is_empty() || input.is_some() {
                    let slot = mapped.parameter_order[index];
                    let Some(kind) = self.argument_mismatch(
                        index,
                        argument,
                        parameter,
                        candidate.parameter_mode(slot),
                        inferred.contains(&index),
                    ) else {
                        continue;
                    };
                    kind
                } else if trials.has_deferred() && matches!(parameter, TypeSymbol::ByRef(_))
                    && argument_type(argument) == *parameter
                {
                    continue;
                } else if matches!(argument.kind, BoundExprKind::MethodGroup { .. }) {
                    let Some(kind) = self.method_group_mismatch(index as u32 + 1, argument, parameter) else {
                        continue;
                    };
                    kind
                } else if self.assignable(argument, parameter) {
                    continue;
                } else {
                    DiagnosticKind::ArgumentConversion {
                        index: index as u32 + 1,
                        from: argument_display(&argument.ty),
                        to: parameter.to_string().into(),
                    }
                };
                let location = if !inferred.is_empty() || input.is_some() {
                    let value = &names.syntax[index].value;
                    match &value.kind {
                        ExprKind::RefArgument { operand, .. } => operand.span,
                        _ => value.span,
                    }
                } else if trials.is_element() || trials.is_extension()
                    || (index < names.syntax.len() && self.is_imported_overload_group(argument))
                    || self.failed_group_argument(argument, parameter)
                    || matches!(kind, DiagnosticKind::DelegateRefMismatch { .. })
                    || (matches!(kind, DiagnosticKind::ArgumentConversion { .. })
                        && (trials.has_deferred() || self.method_group_on_ref_struct(argument)))
                {
                    names.syntax[index].value.span
                } else {
                    span
                };
                trials.report_argument_error(
                    self, candidates, &mapped, names, index, Diagnostic::new(kind, location),
                );
                return;
            }
            if !self.accepts_argument_count_at_version(candidate, arguments.len()) {
                if let Some(parameter) = filled.iter().position(Option::is_none) {
                    self.report(Diagnostic::new(
                        DiagnosticKind::MissingArgumentForParameter {
                            parameter: candidate
                                .parameter_name(parameter)
                                .unwrap_or("value")
                                .into(),
                            method: qualified_method_with_modes(declaring, name, candidate),
                        },
                        span,
                    ));
                    return;
                }
            }
        }
        if let [only] = candidates {
            if names.iter().any(Option::is_some)
                && self.check_named_arguments(name, only, names, names.len())
            {
                return;
            }
            if arguments.len() < only.parameters.len() {
                self.report(Diagnostic::new(
                    DiagnosticKind::MissingArgumentForParameter {
                        parameter: only
                            .parameter_name(arguments.len())
                            .unwrap_or("value")
                            .into(),
                        method: qualified_method_with_modes(declaring, name, only),
                    },
                    span,
                ));
                return;
            }
        }
        self.report(Diagnostic::new(
            DiagnosticKind::NoOverloadForArgumentCount {
                method: name.into(),
                count: arguments.len() as u32 - u32::from(trials.is_extension()),
            },
            span,
        ));
    }
}
