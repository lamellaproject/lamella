//! Method-group applicability, target selection and delegate signature validation.

use super::{
    Better, Binder, BoundExpr, BoundExprKind, Diagnostic, DiagnosticKind, Judged,
    LanguageVersion, MemberLookupWalk, MethodSymbol, Receiver, Span, TypeKind, TypeSymbol, argument_display,
    argument_type, best_candidate, better_conversion, map_arguments, qualified_method_with_modes,
    infer_named_type_arguments, receiver_category, without_parentheses,
};
use crate::infer::{add_argument_bounds, involves};
use crate::symbols::substitute;
use crate::types::TypeParameterSymbol;
use alloc::{format, string::ToString, vec::Vec};
use lamella_syntax::ast::{Expr, ExprKind};

struct MethodGroupOutput<'a> {
    argument: &'a BoundExpr,
    delegate: &'a TypeSymbol,
    return_type: TypeSymbol,
    inputs: Vec<usize>,
    outputs: Vec<usize>,
}

impl Binder {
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
            let location = match &expr.kind {
                ExprKind::MemberAccess { name, .. } => name.span,
                _ => expr.span,
            };
            (context, location)
        });
        let enclosing = core::mem::replace(&mut self.delegate_operand_span, operand);
        let result = bind(self);
        self.delegate_operand_span = enclosing;
        if let (Some(written), Some((_, location))) = (written, operand) {
            for diagnostic in &mut self.diagnostics[first..] {
                let conversion_span = match diagnostic.kind {
                    DiagnosticKind::ConditionalDelegate(_) => Some(context),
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

    /// Delegate parameters act as variable arguments in normal form. Optional parameters
    /// cannot be omitted and a parameter array cannot be expanded. The seventh edition
    /// also excludes incompatible return types before selecting the best method.
    fn select_delegate_target(
        &self,
        argument: &BoundExpr,
        delegate: &TypeSymbol,
        filter_return: bool,
    ) -> Result<(TypeSymbol, MethodSymbol), DiagnosticKind> {
        let no_match = || Self::no_delegate_target(argument, delegate);
        let Some(invoke) = self.delegate_invoke_signature(delegate) else {
            return Err(no_match());
        };
        let BoundExprKind::MethodGroup { receiver, name, .. } = &argument.kind else {
            return Err(no_match());
        };
        let walk = self.receiver_member_walk(&receiver.ty);
        let interface_lookup = !matches!(walk, MemberLookupWalk::Classes(_));
        let mut interfaces = Vec::new();
        let mut candidates = Vec::new();
        let needs_static = self.initializer_needs_static_method(argument);
        let mut instance_fallback = None;
        for (owner, tier) in self.invocable_method_tiers(&receiver.ty, name, walk) {
            let mut applicable: Vec<_> = tier
                .into_iter()
                .filter(|candidate| {
                    candidate.parameters.len() == invoke.parameters.len()
                        && candidate.signature_parameter_modes().eq(invoke.signature_parameter_modes())
                        && candidate.parameters.iter().zip(&invoke.parameters).all(
                            |(parameter, argument)| {
                                if self.language_version == LanguageVersion::CSharp1
                                    || matches!(parameter, TypeSymbol::ByRef(_))
                                    || matches!(argument, TypeSymbol::ByRef(_))
                                {
                                    parameter == argument
                                } else {
                                    self.converts(argument, parameter)
                                }
                            },
                        )
                        && (!filter_return
                            || self.delegate_signature_conversion(
                                &candidate.return_type,
                                &invoke.return_type,
                            ))
                })
                .collect();
            if applicable.is_empty() {
                continue;
            }
            // In C# 7.3 the receiver must be available before a method can
            // exclude base methods (ECMA-334 7th ed 12.6.4.2, Applicable
            // function member, and 10.8, Method group conversions). Keep the
            // nearest instance overloads for CS0120 if no static method applies.
            if needs_static {
                if applicable.iter().any(|m| m.is_static) {
                    applicable.retain(|m| m.is_static);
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
        if candidates.is_empty() {
            let Some((owner, methods)) = instance_fallback else {
                return Err(no_match());
            };
            candidates.extend(methods.into_iter().map(|method| (owner.clone(), method)));
        }
        let methods: Vec<_> = candidates.iter().map(|(_, method)| method).collect();
        let chosen = best_candidate(self, &methods, &invoke.parameters, &[], self.language_version)
            .ok_or_else(|| DiagnosticKind::AmbiguousCall { method: name.clone() })?;
        let (owner, _) = candidates.iter().find(|(_, method)| core::ptr::eq(method, chosen)).unwrap();
        let declaring = if interface_lookup && self.declared_kind(owner) == Some(TypeKind::Interface) {
            owner.clone()
        } else {
            self.declaring_type_in_chain(&receiver.ty, name, &chosen.parameters)
        };
        Ok((declaring, chosen.clone()))
    }

    pub(super) fn infer_method_group_call(
        &self,
        method: &MethodSymbol,
        arguments: &[BoundExpr],
        argument_types: &[TypeSymbol],
        filled: &[Option<usize>],
    ) -> Option<Vec<TypeSymbol>> {
        let variables = &method.type_parameters;
        let mut has_output = false;
        for normal in [true, false] {
            if (normal && filled.len() > method.parameters.len()) || (!normal && !method.is_params) {
                continue;
            }
            let parameters = Judged::mapped(method, filled, arguments.len(), normal).types;
            let groups: Vec<_> = arguments
                .iter()
                .zip(&parameters)
                .filter_map(|(argument, delegate)| {
                    if !matches!(argument.kind, BoundExprKind::MethodGroup { .. }) {
                        return None;
                    }
                    let signature = self.delegate_invoke_signature(delegate)?;
                    let occurs = |ty: &TypeSymbol, var| involves(ty, core::slice::from_ref(var));
                    let outputs: Vec<_> = (0..variables.len())
                        .filter(|&i| occurs(&signature.return_type, &variables[i]))
                        .collect();
                    if outputs.is_empty() {
                        return None;
                    }
                    let inputs = (0..variables.len())
                        .filter(|&i| signature.parameters.iter().any(|ty| occurs(ty, &variables[i])))
                        .collect();
                    Some(MethodGroupOutput {
                        argument,
                        delegate,
                        return_type: signature.return_type,
                        inputs,
                        outputs,
                    })
                })
                .collect();
            if groups.is_empty() {
                continue;
            }
            has_output = true;
            if let Some(inferred) = self.infer_method_group_outputs(variables, argument_types, &parameters, groups) {
                return Some(inferred);
            }
        }
        if has_output {
            None
        } else {
            infer_named_type_arguments(self, method, argument_types, filled)
        }
    }

    // A delegate's output depends on its input types. Once those are fixed, overload resolution
    // supplies a return type for lower-bound inference (C# 3.0 spec, 7.4.2.2, The second phase,
    // and 7.4.2.6, Output type inferences).
    fn infer_method_group_outputs(
        &self,
        variables: &[TypeParameterSymbol],
        argument_types: &[TypeSymbol],
        parameters: &[TypeSymbol],
        mut groups: Vec<MethodGroupOutput<'_>>,
    ) -> Option<Vec<TypeSymbol>> {
        let mut bounds = alloc::vec![Vec::new(); variables.len()];
        for (argument, parameter) in argument_types.iter().zip(parameters) {
            add_argument_bounds(self, variables, &mut bounds, argument, parameter)?;
        }
        let mut fixed = alloc::vec![false; variables.len()];
        let mut types: Vec<_> = variables.iter().cloned()
            .map(|variable| TypeSymbol::Parameter(variable.into()))
            .collect();
        while fixed.contains(&false) {
            let mut ready: Vec<_> = (0..variables.len())
                .filter(|i| !fixed[*i] && !groups.iter().any(|group| {
                    group.outputs.contains(i) && group.inputs.iter().any(|&input| !fixed[input])
                }))
                .collect();
            if ready.is_empty() {
                ready.extend((0..variables.len()).filter(|i| {
                    !fixed[*i] && !bounds[*i].is_empty() && groups.iter().any(|group| group.inputs.contains(i))
                }));
            }
            if ready.is_empty() {
                return None;
            }
            for i in ready {
                let mut candidates = bounds[i].iter().filter(|ty| {
                    bounds[i].iter().all(|bound| self.builtin_implicit_conversion(bound, ty))
                });
                types[i] = candidates.next()?.clone();
                if candidates.next().is_some() {
                    return None;
                }
                fixed[i] = true;
            }
            groups.retain(|group| group.outputs.iter().any(|&i| !fixed[i]));
            for group in groups.extract_if(.., |group| group.inputs.iter().all(|&i| fixed[i])) {
                let delegate = substitute(group.delegate, variables, &types);
                if let Ok((_, target)) = self.select_delegate_target(group.argument, &delegate, false)
                    && target.type_parameters.is_empty()
                    && !target.return_type.is_void()
                {
                    let output = substitute(&group.return_type, variables, &types);
                    add_argument_bounds(self, variables, &mut bounds, &target.return_type, &output)?;
                }
            }
        }
        Some(types)
    }

    /// The selected method and its delegate must agree by identity or reference conversion.
    /// A failed return filter is retried only to describe the error, never to admit a method.
    pub(super) fn method_group_target(
        &self,
        argument: &BoundExpr,
        delegate: &TypeSymbol,
    ) -> Result<(TypeSymbol, MethodSymbol), DiagnosticKind> {
        // ISO-1 requires exactly one compatible method, including its return type
        // (ECMA-334 2nd ed 14.5.10.3, Delegate creation expressions, and 22.1,
        // Delegate declarations). From C# 7.3 a method whose return type is incompatible
        // is not applicable (ECMA-334 7th ed 12.6.4.2, Applicable function member).
        // C# 7.0 to 7.2 select as C# 6 does, because the seventh edition describes C# 7.3.
        let filter_return = self.language_version == LanguageVersion::CSharp1
            || self.language_version >= LanguageVersion::CSharp7_3;
        let (declaring, target) = match self.select_delegate_target(argument, delegate, filter_return) {
            Ok(target) => target,
            Err(DiagnosticKind::NoOverloadMatchesDelegate { .. })
                if filter_return =>
            {
                self.select_delegate_target(argument, delegate, false)?
            }
            Err(error) => return Err(error),
        };
        // A delegate cannot capture a ref struct as its receiver
        // (ECMA-334 7th ed 16.2.3, Ref modifier).
        if !target.is_static && self.method_group_on_ref_struct(argument) {
            return Err(Self::no_delegate_target(argument, delegate));
        }
        let invoke = self
            .delegate_invoke_signature(delegate)
            .ok_or_else(|| Self::no_delegate_target(argument, delegate))?;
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
        if !invoke
            .parameters
            .iter()
            .zip(&target.parameters)
            .all(|(from, to)| self.delegate_signature_conversion(from, to))
        {
            return Err(Self::no_delegate_target(argument, delegate));
        }
        Ok((declaring, target))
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
            Receiver::Instance if target.is_static => {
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
            self.method_group_target(argument, parameter).is_ok()
        } else {
            match self.select_delegate_target(argument, parameter, false) {
                Ok((_, target)) => target.is_static || !self.method_group_on_ref_struct(argument),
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
        self.judge_method_group_arguments(method, arguments, names, inferred, false)
    }

    pub(super) fn judge_method_group_arguments<'a>(
        &self,
        method: &'a MethodSymbol,
        arguments: &[BoundExpr],
        names: &[Option<(&str, Span)>],
        inferred: &[usize],
        allow_missing_receiver: bool,
    ) -> Option<Judged<'a>> {
        if !self.accepts_argument_count_at_version(method, arguments.len()) {
            return None;
        }
        let filled = map_arguments(method, names)?;
        for normal in [true, false] {
            if normal {
                if filled.len() > method.parameters.len()
                    || (method.is_params && filled.last().is_some_and(Option::is_none))
                {
                    continue;
                }
            } else if !method.is_params || !self.expansion_available(method, arguments.len(), |other| {
                self.judge_method_group_call(other, arguments, names, inferred).is_some()
            }) {
                continue;
            }
            let judged = Judged::mapped(method, &filled, arguments.len(), normal);
            if judged.types.len() == arguments.len()
                && arguments.iter().zip(&judged.types).enumerate().all(
                    |(index, (argument, parameter))| {
                        if inferred.contains(&index) {
                            matches!(parameter, TypeSymbol::ByRef(_))
                        } else if matches!(argument.kind, BoundExprKind::Ref { .. })
                            || matches!(parameter, TypeSymbol::ByRef(_))
                        {
                            argument_type(argument) == *parameter
                        } else if !allow_missing_receiver && self.initializer_needs_static_method(argument) {
                            self.method_group_target(argument, parameter)
                                .is_ok_and(|(_, target)| target.is_static)
                        } else {
                            self.assignable(argument, parameter)
                        }
                    },
                )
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
            |index, p, q| {
                let argument = &arguments[index];
                let mut relation = better_conversion(
                    &self.model,
                    &argument_type(argument),
                    p,
                    q,
                    self.language_version,
                );
                if matches!(argument.kind, BoundExprKind::MethodGroup { .. })
                    && self.language_version >= LanguageVersion::CSharp6
                {
                    relation = match (
                        self.method_group_target(argument, p).is_ok(),
                        self.method_group_target(argument, q).is_ok(),
                    ) {
                        (true, false) => Better::First,
                        (false, true) => Better::Second,
                        _ => relation,
                    };
                }
                relation
            },
        )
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
        span: Span,
    ) {
        for candidate in candidates
            .iter()
            .filter(|c| c.accepts_argument_count(arguments.len()))
        {
            let Some(filled) = map_arguments(candidate, names) else {
                continue;
            };
            for (index, argument) in arguments.iter().enumerate() {
                let Some(parameter_index) = filled.iter().position(|slot| *slot == Some(index))
                else {
                    continue;
                };
                let Some(parameter) = candidate.parameters.get(parameter_index) else {
                    continue;
                };
                if inferred.contains(&index) && matches!(parameter, TypeSymbol::ByRef(_)) {
                    continue;
                }
                let kind = if matches!(argument.kind, BoundExprKind::MethodGroup { .. }) {
                    match self.method_group_target(argument, parameter) {
                        Ok(_) => continue,
                        Err(error @ DiagnosticKind::WrongDelegateReturnType { .. })
                        | Err(error @ DiagnosticKind::AmbiguousCall { .. }) => error,
                        Err(_) => DiagnosticKind::ArgumentConversion {
                            index: index as u32 + 1,
                            from: "method group".into(),
                            to: parameter.to_string().into(),
                        },
                    }
                } else if self.assignable(argument, parameter) {
                    continue;
                } else {
                    DiagnosticKind::ArgumentConversion {
                        index: index as u32 + 1,
                        from: argument_display(&argument.ty),
                        to: parameter.to_string().into(),
                    }
                };
                let location = if matches!(kind, DiagnosticKind::ArgumentConversion { .. })
                    && self.method_group_on_ref_struct(argument)
                {
                    names.syntax[index].value.span
                } else {
                    span
                };
                self.report(Diagnostic::new(kind, location));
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
                count: arguments.len() as u32,
            },
            span,
        ));
    }
}
