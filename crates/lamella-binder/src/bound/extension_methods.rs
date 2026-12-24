//! Search for extension methods and bind the receiver as the first argument
//! of a static call (C# 3.0 spec, 7.5.5.2, Extension method invocations).

use super::*;

pub(super) type ExtensionTier = Vec<(TypeSymbol, Vec<MethodSymbol>)>;

pub(super) struct ExtensionSelection {
    pub(super) owner: TypeSymbol,
    pub(super) method: MethodSymbol,
    pub(super) set: CandidateSet,
    pub(super) syntax: Vec<Argument>,
}

/// Keep the source value intact until overload resolution chooses a
/// parameter. Only the chosen method needs the converted receiver.
pub(super) enum ReceiverConversion {
    Ordinary,
    ByReference,
    Nullable,
    Lifted(Box<UserConversion>),
    Ambiguous,
    Tuple,
}

impl Judged<'_> {
    /// In a static call a named argument can supply the receiver in any
    /// position (ECMA-334 7th ed 12.6.2.2, Corresponding parameters).
    pub(super) fn input_receiver_argument(&self) -> Option<usize> {
        if !Binder::has_input_receiver(self.method) {
            return None;
        }
        self.parameter_order.iter().position(|&slot| slot == 0)
    }
}

impl Binder {
    pub(super) fn has_input_receiver(method: &MethodSymbol) -> bool {
        method.parameter_mode(0) == Some(ParameterMode::In) && Self::is_extension_method(method)
    }

    pub(super) fn is_extension_method(method: &MethodSymbol) -> bool {
        method.is_static && method.parameter_info.first().is_some_and(|p| p.is_receiver)
    }

    /// A static import makes an extension available only on a receiver
    /// (ECMA-334 6th ed 13.5.4, Using static directives). In a mixed
    /// group, the extension cannot make an inaccessible overload visible.
    pub(super) fn imports_static_method(&self, ty: &TypeSymbol, info: &TypeInfo, name: &str) -> bool {
        if !info.methods_named(name).any(Self::is_extension_method) {
            return info.methods_named(name).any(|method| method.is_static);
        }
        info.methods_named(name).any(|method| {
            method.is_static && !Self::is_extension_method(method)
                && self.is_accessible(ty, method.accessibility)
        })
    }

    /// The binder gives an imported simple name an implicit type receiver.
    /// It gives a member of the current type an implicit `this` receiver.
    pub(super) fn is_imported_group(&self, group: &BoundExpr) -> bool {
        matches!(&group.kind,
            BoundExprKind::MethodGroup { receiver, receiver_is_explicit: false, .. }
                if matches!(receiver.kind, BoundExprKind::TypeReference(_))
                    && self.imported_static_types.contains(&receiver.ty))
    }

    pub(super) fn extension_call_target(&self, receiver: &BoundExpr) -> bool {
        self.language_version >= LanguageVersion::CSharp3
            && !(self.in_nameof && matches!(receiver.kind, BoundExprKind::TypeReference(_)))
            && !matches!(
                receiver.kind,
                BoundExprKind::Base | BoundExprKind::BaseOf(_) | BoundExprKind::NamespaceReference(_)
                    | BoundExprKind::MethodGroup { .. }
            )
            && !receiver.ty.is_error()
            && !receiver.ty.is_void()
            && receiver.ty != TypeSymbol::Special(SpecialType::Null)
            && !is_default_literal_marker(&receiver.ty)
            && typeless_kind(&receiver.ty).is_none()
    }

    pub(super) fn extension_group_receiver(&self, receiver: &BoundExpr, explicit: bool) -> bool {
        explicit && !self.in_nameof && !matches!(receiver.kind, BoundExprKind::TypeReference(_))
            && self.extension_call_target(receiver)
    }

    /// A static reference such as Extensions.M includes its first parameter.
    /// In value.M the receiver supplies that parameter (C# 3.0 spec, 6.6,
    /// Method group conversions).
    pub(super) fn is_reduced_extension(&self, group: &BoundExpr, method: &MethodSymbol) -> bool {
        Self::is_extension_method(method)
            && matches!(&group.kind,
                BoundExprKind::MethodGroup { receiver, receiver_is_explicit, .. }
                    if self.extension_group_receiver(receiver, *receiver_is_explicit))
    }

    pub(super) fn extension_group_match(&self, receiver: &BoundExpr, method: &MethodSymbol) -> bool {
        super::infer3::inferred_receiver_parameter(self, method, &receiver.ty)
            .is_some_and(|ty| self.extension_receiver_conversion(receiver, &ty).is_some())
    }

    /// Keep a missing name as a method group only if an accessible extension
    /// accepts this receiver. Preserve ordinary member access, including
    /// field names supplied by the tuple binder.
    pub(super) fn has_extension_group(&mut self, receiver: &BoundExpr, name: &str) -> bool {
        if !self.extension_group_receiver(receiver, true)
            || !matches!(self.lookup_member(&receiver.ty, name, None),
                Ok(MemberResolution::NoSuchMember(_) | MemberResolution::Unknown))
            || self.event_declaration(&receiver.ty, name).is_some()
        {
            return false;
        }
        if is_value_tuple(&receiver.ty)
            && (tuple_item_index(name, self.language_version).is_some()
                || self.tuple_names_of(receiver).iter().any(|n| n.as_deref() == Some(name))
                || self.unavailable_tuple_names_of(receiver).iter().any(|n| n.as_deref() == Some(name)))
        {
            return false;
        }
        self.extension_scopes(name).iter().flatten().any(|(_, methods)| {
            methods.iter().any(|method| self.extension_group_match(receiver, method))
        })
    }

    /// Whether an extension method answers the call `receiver.name()`, whatever members of that
    /// name the receiver's type has. A pattern that names a method, and that this build matches with
    /// an instance method only, asks this before it calls the program invalid, and refuses the
    /// extension by name instead.
    pub(crate) fn extension_answers(&mut self, receiver: &BoundExpr, name: &str, span: Span) -> bool {
        let trials = arguments::CallTrials::default().with_receiver();
        self.extension_answers_call(receiver, name, &[], &[], &trials, span)
    }

    /// [`Self::extension_answers`] for a call with arguments: `values` as they are written and
    /// `arguments` as they are bound, with `trials` for the ones that wait for a parameter's type
    /// ([`arguments::CallTrials::with_receiver`]: the receiver counts first there).
    pub(super) fn extension_answers_call(
        &mut self,
        receiver: &BoundExpr,
        name: &str,
        values: &[Expr],
        arguments: &[BoundExpr],
        trials: &arguments::CallTrials<'_>,
        span: Span,
    ) -> bool {
        self.with_extension_call(receiver, name, values, arguments, trials, span, |binder, tiers, inference, names| {
            binder.quietly(|binder| {
                tiers.iter().any(|tier| {
                    // Before C# 7.3 a method stays a candidate though its type arguments fail its
                    // constraints, and the call is then an error (C# 3.0 spec, 7.5.5.1, Method
                    // invocations), so it answers nothing.
                    let (set, _) = binder.probe_extension_tier(tier, &[], inference, names, span);
                    set.origins.iter().any(|origin| {
                        origin.as_ref().is_none_or(|closed| {
                            binder.satisfies_method_constraints(&closed.definition, &closed.arguments)
                        })
                    })
                })
            })
        })
        .unwrap_or(false)
    }

    /// Reports why no extension method answers the call `receiver.name()`, as an ordinary call of one does, with the
    /// receiver written at `at` and the call at `span`. Answers whether it reported anything: it does not where no
    /// extension method of that name is in scope, or where the receiver's type has a member of that name.
    pub(crate) fn report_unsuitable_extension(
        &mut self, receiver: &BoundExpr, name: &str, at: Span, span: Span,
    ) -> bool {
        let trials = arguments::CallTrials::default().with_receiver();
        self.with_extension_call(receiver, name, &[], &[], &trials, at, |binder, tiers, inference, names| {
            binder.report_extension_failure(tiers, name, &[], inference, names, span)
        })
        .unwrap_or(false)
    }

    /// Gives `run` the extension methods in scope that are named `name`, and the static call each of them would take:
    /// `receiver`, written at `at`, and then the arguments. `None` where no such method is in scope, or where an
    /// extension method cannot be called on `receiver`.
    fn with_extension_call<T>(
        &mut self,
        receiver: &BoundExpr,
        name: &str,
        values: &[Expr],
        arguments: &[BoundExpr],
        trials: &arguments::CallTrials<'_>,
        at: Span,
        run: impl FnOnce(&mut Self, &[ExtensionTier], &InferenceArguments<'_>, &WrittenArguments<'_>) -> T,
    ) -> Option<T> {
        if !self.extension_call_target(receiver) {
            return None;
        }
        let tiers = self.extension_scopes(name);
        if tiers.is_empty() {
            return None;
        }
        // The receiver is the first argument of the static call. A report shows its type and its
        // place, never the expression that stands for it here.
        let mut written = Vec::with_capacity(values.len() + 1);
        written.push(Argument::positional(Expr::new(ExprKind::This, at)));
        written.extend(values.iter().cloned().map(Argument::positional));
        let names = argument_names(&written);
        let mut bound = Vec::with_capacity(arguments.len() + 1);
        bound.push(receiver.clone());
        bound.extend_from_slice(arguments);
        let types: Vec<_> = bound.iter().map(argument_type).collect();
        let inference = InferenceArguments {
            types: &types,
            names: &names,
            arguments: &bound,
            group_output: bound.iter().any(|a| matches!(a.kind, BoundExprKind::MethodGroup { .. })),
            static_import: false,
            inferred_out: &[],
            trials,
        };
        Some(run(self, &tiers, &inference, &names))
    }

    /// Whether `call`, the call of a `Deconstruct`, hands the value to an extension method by `ref`, so
    /// that the method can change the variable it takes apart (ECMA-334 7th ed 15.6.10, Extension
    /// methods). An `in` receiver changes nothing.
    pub(crate) fn deconstructs_by_reference(&self, call: &BoundExpr) -> bool {
        let BoundExprKind::Call { method: Some(method), .. } = &call.kind else { return false };
        method.is_static
            && self
                .deconstruct_declaration(method)
                .is_some_and(|declaration| declaration.parameter_mode(0) == Some(ParameterMode::Ref))
    }

    /// The declaration of the `Deconstruct` that a call has chosen. A generic one is found by its
    /// declared parameters, before the call's type arguments replaced its own type parameters.
    pub(super) fn deconstruct_declaration(&self, method: &MethodReference) -> Option<MethodSymbol> {
        let open = method.instantiation.as_deref().filter(|open| !open.type_parameters.is_empty());
        self.methods_in_chain(&method.declaring_type, &method.name).into_iter().find(|declared| {
            declared.is_static == method.is_static
                && match open {
                    Some(open) => {
                        declared.type_parameters.len() == open.type_parameters.len()
                            && declared.parameters == open.parameters
                    }
                    None => !declared.is_generic() && declared.parameters == method.parameters,
                }
        })
    }

    /// Ordinary lookup keeps inaccessible and inapplicable methods for
    /// diagnostics. Only an applicable, accessible method stops the search,
    /// even if overload resolution later finds a tie (C# 3.0 spec, 7.3,
    /// Member lookup, and 7.5.5.1, Method invocations).
    pub(super) fn extension_fallback(
        &self,
        callee: &BoundExpr,
        also_type: bool,
        candidates: &Result<CandidateSet, DiagnosticKind>,
        applicable: impl Fn(&Self, &MethodSymbol) -> bool,
    ) -> Vec<ExtensionTier> {
        let BoundExprKind::MethodGroup { receiver, name, receiver_is_explicit: true } = &callee.kind
        else { return Vec::new() };
        if !self.extension_call_target(receiver) {
            return Vec::new();
        }
        let also_type = also_type || matches!(receiver.kind, BoundExprKind::TypeReference(_));
        match candidates {
            Ok(set) if !self.ordinary_method_applies(receiver, also_type, set, applicable) => {
                self.extension_scopes(name)
            }
            Err(DiagnosticKind::PointerTypeArgument(_)) => self.extension_scopes(name),
            _ => Vec::new(),
        }
    }

    fn ordinary_method_applies(
        &self,
        receiver: &BoundExpr,
        also_type: bool,
        set: &CandidateSet,
        applicable: impl Fn(&Self, &MethodSymbol) -> bool,
    ) -> bool {
        set.candidates.iter().zip(&set.origins).any(|(method, origin)| {
            // From C# 7.3 the receiver and the method's own constraints
            // affect applicability (ECMA-334 7th ed 12.6.4.2, Applicable
            // function member). Earlier versions check the winner instead
            // (C# 3.0 spec, 7.5.5.1, Method invocations).
            if self.language_version >= LanguageVersion::CSharp7_3
                && ((method.is_static && !also_type)
                    || origin.as_ref().is_some_and(|o| {
                        !self.satisfies_method_constraints(&o.definition, &o.arguments)
                    }))
            {
                return false;
            }
            applicable(self, method)
                && (origin.is_none() || self.invalid_parameter_type(method).is_none())
                && (method.accessibility == Accessibility::Public
                    || self.ordinary_method_accessible(
                        receiver, &self.method_declaring_type(&receiver.ty, method), method,
                    ))
        })
    }

    // A protected method stops extension lookup only if the caller can
    // access it through this receiver (C# 3.0 spec, 3.5.3, Protected access
    // for instance members, and 7.5.5.2, Extension method invocations).
    pub(super) fn ordinary_method_accessible(
        &self,
        receiver: &BoundExpr,
        declaring: &TypeSymbol,
        method: &MethodSymbol,
    ) -> bool {
        self.is_accessible(declaring, method.accessibility)
            && self.protected_qualifier_error(
                declaring, method.accessibility, method.is_static, receiver_category(receiver),
                &receiver.ty, &method.name, Some(&method.parameters),
            ).is_none()
    }

    /// Direct declarations and imports form separate sets at each level.
    /// Only an applicable method ends the search (C# 3.0 spec, 7.5.5.2,
    /// Extension method invocations).
    pub(super) fn extension_scopes(&self, name: &str) -> Vec<ExtensionTier> {
        let current = self.current_namespace().or_else(|| {
            self.imported_namespaces.iter().rev().find_map(|entry| match entry {
                NamespaceScope::Enclosing(namespace) => Some(namespace.clone()),
                NamespaceScope::Import { .. } => None,
            })
        });
        let mut namespace = current.as_deref().unwrap_or("");
        let mut tiers = Vec::new();
        loop {
            let mut direct = Vec::new();
            self.collect_extensions(namespace, None, name, &mut direct);
            if !direct.is_empty() {
                tiers.push(direct);
            }
            let mut imports = Vec::new();
            for entry in &self.imported_namespaces {
                if let NamespaceScope::Import { declared_in, target, is_static } = entry
                    && declared_in.as_ref() == namespace
                {
                    if *is_static {
                        let (scope, class) = target.rsplit_once('.').unwrap_or(("", target));
                        self.collect_extensions(scope, Some(class), name, &mut imports);
                    } else {
                        self.collect_extensions(target, None, name, &mut imports);
                    }
                }
            }
            if !imports.is_empty() {
                tiers.push(imports);
            }
            if namespace.is_empty() {
                return tiers;
            }
            namespace = namespace.rsplit_once('.').map_or("", |(parent, _)| parent);
        }
    }

    fn collect_extensions(
        &self, namespace: &str, class: Option<&str>, name: &str, tier: &mut ExtensionTier,
    ) {
        for info in self.model.extension_containers(namespace, class) {
            let mut methods = info.methods.iter().filter(|method| {
                method.name.as_ref() == name && Self::is_extension_method(method)
            }).peekable();
            if methods.peek().is_none() {
                continue;
            }
            let owner = type_symbol_in(&info.namespace, &info.name);
            if !self.type_is_accessible_here(&owner) || tier.iter().any(|(ty, _)| *ty == owner) {
                continue;
            }
            let methods: Vec<_> = methods
                .filter(|method| self.is_accessible(&owner, method.accessibility))
                .cloned()
                .collect();
            if !methods.is_empty() {
                tier.push((owner, methods));
            }
        }
    }

    /// Reuse the bound receiver to report the ordinary member error
    /// when no extension is eligible.
    pub(super) fn restore_call_target(&mut self, callee: &mut BoundExpr, target: &Expr, arity: usize) {
        if let BoundExprKind::MethodGroup { receiver, .. } = &mut callee.kind
            && let ExprKind::MemberAccess { name, .. } = &target.kind
        {
            let value = core::mem::replace(&mut **receiver, error_expr());
            *callee = self.member_access_at(value, name, target.span, name.span, Some(arity));
            self.check_property_read(callee, target.span);
        }
    }

    /// C# 3 uses ordinary static applicability (C# 3.0 spec, 7.5.5.2,
    /// Extension method invocations). From C# 4 the receiver requires
    /// identity, reference conversion or boxing (C# 4.0 spec, 7.6.5.2,
    /// Extension method invocations).
    pub(super) fn extension_receiver_conversion(
        &self, receiver: &BoundExpr, target: &TypeSymbol,
    ) -> Option<ReceiverConversion> {
        let from = &receiver.ty;
        if let TypeSymbol::ByRef(ty) = target {
            // Compare the receiver with the variable's type. Check its
            // storage only after choosing the method (ECMA-334 7th ed
            // 12.6.4.2, Applicable function member, and 12.8.9.3,
            // Extension method invocations).
            return (from == ty.as_ref()).then_some(ReceiverConversion::ByReference);
        }
        if self.language_version != LanguageVersion::CSharp3 {
            if !self.extension_value_conversion(from, target) {
                return None;
            }
            return Some(if from != target && is_value_tuple(target) {
                ReceiverConversion::Tuple
            } else {
                ReceiverConversion::Ordinary
            });
        }
        if self.assignable(receiver, target) {
            return Some(ReceiverConversion::Ordinary);
        }
        // A conversion between nullable values acts on a present
        // value only (C# 3.0 spec, 6.1.4, Implicit nullable conversions,
        // and 6.4.2, Lifted conversion operators).
        let source = crate::conversion::nullable_underlying(from)?;
        let result = crate::conversion::nullable_underlying(target)?;
        if self.builtin_implicit_conversion(source, result) {
            return Some(ReceiverConversion::Nullable);
        }
        match self.find_user_conversion(source, result, "op_Implicit", false, None) {
            Ok(Some(mut operator)) if self.satisfies_value_type_constraint(&operator.source)
                && self.satisfies_value_type_constraint(&operator.target) =>
            {
                operator.source = self.nullable_of(&operator.source);
                operator.target = self.nullable_of(&operator.target);
                operator.lifted = true;
                Some(ReceiverConversion::Lifted(Box::new(operator)))
            }
            Err(()) => Some(ReceiverConversion::Ambiguous),
            _ => None,
        }
    }

    fn extension_value_conversion(&self, from: &TypeSymbol, to: &TypeSymbol) -> bool {
        if from == to {
            return true;
        }
        // Tuple conversions are distinct from identity, reference and
        // boxing conversions (ECMA-334 7th ed 10.2.13, Implicit tuple
        // conversions, and 12.8.9.3, Extension method invocations).
        if self.language_version >= LanguageVersion::CSharp8 && is_value_tuple(to) {
            let Some(sources) = tuple_elements(from, self.language_version) else { return false };
            let Some(targets) = tuple_elements(to, self.language_version) else { return false };
            return sources.len() == targets.len() && sources.into_iter().zip(targets)
                .all(|(s, t)| self.extension_value_conversion(s, t));
        }
        (crate::conversion::is_reference_type(&self.model, to)
            || matches!(to, TypeSymbol::Parameter(_)))
            && self.builtin_implicit_conversion(from, to)
    }

    fn convert_extension_receiver(
        &mut self, receiver: &mut BoundExpr, method: &MethodSymbol, syntax: &Expr,
    ) {
        let target = &method.parameters[0];
        let span = syntax.span;
        let Some(conversion) = self.extension_receiver_conversion(receiver, target) else { return };
        let value = core::mem::replace(receiver, error_expr());
        *receiver = match conversion {
            ReceiverConversion::Ordinary => self.apply_conversion(value, target, span),
            ReceiverConversion::ByReference => {
                // A reference receiver needs a variable. An input can also
                // use the address of a temporary, which the emitter creates
                // for a value (ECMA-334 7th ed 15.6.10, Extension methods,
                // and 12.6.2.3, Run-time evaluation of argument lists).
                let operand = without_parentheses(syntax);
                // The variable of a deconstructing `foreach` stands for the value that it takes
                // apart, and the deconstruction reports a `ref` receiver on that value itself.
                if method.parameter_mode(0) != Some(ParameterMode::In)
                    && !crate::deconstruct::is_foreach_iteration(operand)
                {
                    self.check_ref_operand(&value, operand, RefPosition::Argument);
                }
                if self.language_version < LanguageVersion::CSharp7_2 {
                    self.gate_feature(Feature::RefExtensionMethods, operand.span);
                }
                BoundExpr {
                    ty: value.ty.clone(),
                    kind: BoundExprKind::Ref { out: false, operand: Box::new(value) },
                }
            }
            ReceiverConversion::Nullable => self.bind_cast(value, target.clone(), span),
            ReceiverConversion::Lifted(operator) => {
                self.bind_lifted_user_cast(value, target.clone(), *operator, span)
            }
            ReceiverConversion::Ambiguous => {
                self.report(Diagnostic::new(DiagnosticKind::AmbiguousUserConversion {
                    from: value.ty.to_string().into(),
                    to: target.to_string().into(),
                }, span));
                Self::spilling(error_expr(), alloc::vec![value])
            }
            ReceiverConversion::Tuple => self.convert_tuple_receiver(value, target, span),
        };
    }

    /// Store the tuple once before reading its fields. The eighth
    /// constructor argument supplies the nested `Rest` field for any
    /// elements after the seventh (ECMA-334 7th ed 8.3.11, Tuple types).
    fn convert_tuple_receiver(
        &mut self, value: BoundExpr, target: &TypeSymbol, span: Span,
    ) -> BoundExpr {
        if value.ty == *target || !is_value_tuple(target) {
            return self.apply_conversion(value, target, span);
        }
        let TypeSymbol::Instantiation { arguments: fields, .. } = target else { return error_expr() };
        let Some(constructor) = self.constructor_taking(target, fields) else {
            self.report(Diagnostic::new(DiagnosticKind::NoConstructor {
                type_name: type_display(target),
                count: fields.len() as u32,
            }, span));
            return error_expr();
        };
        let mut spilled = Vec::new();
        let temp = Self::spill_named_operand(value, &mut spilled);
        let mut arguments = Vec::with_capacity(fields.len());
        for (index, field) in fields.iter().enumerate() {
            let element = if index == TUPLE_CHUNK {
                self.member_access_of(temp.clone(), "Rest", span)
            } else {
                self.tuple_element(temp.clone(), index, span)
            };
            arguments.push(self.convert_tuple_receiver(element, field, span));
        }
        Self::spilling(BoundExpr {
            ty: target.clone(),
            kind: BoundExprKind::ObjectCreation {
                constructor: Some(constructor),
                arguments,
                initializer: None,
            },
        }, spilled)
    }

    fn probe_extension_tier(
        &mut self,
        tier: &ExtensionTier,
        type_arguments: &[TypeSymbol],
        inference: &InferenceArguments<'_>,
        names: &WrittenArguments<'_>,
        span: Span,
    ) -> (CandidateSet, Vec<TypeSymbol>) {
        let mut eligible = CandidateSet::default();
        let mut owners = Vec::new();
        let trials = inference.trials;
        let arguments = inference.arguments;
        let inferred = inference.inferred_out;
        for (owner, methods) in tier {
            if !type_arguments.is_empty()
                && !methods.iter().any(|m| m.type_parameters.len() == type_arguments.len())
            {
                continue;
            }
            let Ok(set) = trials.candidates(self, arguments, names, inferred, |binder| {
                let mut set = binder.candidates_for_type_arguments(
                    methods, type_arguments, inference, owner, span,
                );
                binder.exclude_invalid_parameter_types(&mut set);
                Ok(set)
            }) else {
                continue;
            };
            for (method, origin) in set.candidates.into_iter().zip(set.origins) {
                // Before C# 7.3, check the constraints on the winner
                // (C# 3.0 spec, 7.5.5.1, Method invocations). From C# 7.3,
                // a failed constraint can leave this namespace without an
                // eligible method (ECMA-334 7th ed 12.6.4.2, Applicable
                // function member).
                if self.language_version >= LanguageVersion::CSharp7_3
                    && origin.as_ref().is_some_and(|o| {
                        !self.satisfies_method_constraints(&o.definition, &o.arguments)
                    })
                {
                    continue;
                }
                if !method.parameters.is_empty()
                    && self.judge_call(&method, arguments, names, inferred, trials).is_some()
                {
                    eligible.candidates.push(method);
                    eligible.origins.push(origin);
                    owners.push(owner.clone());
                }
            }
        }
        (eligible, owners)
    }

    /// Explain a failed extension search only when ordinary lookup has no
    /// member to diagnose. Prefer a declaration that can take the written
    /// arguments, even if their conversions fail.
    fn report_extension_failure(
        &mut self,
        tiers: &[ExtensionTier],
        name: &str,
        type_arguments: &[TypeSymbol],
        inference: &InferenceArguments<'_>,
        names: &WrittenArguments<'_>,
        span: Span,
    ) -> bool {
        let receiver = &inference.arguments[0];
        if !matches!(
            self.lookup_member(&receiver.ty, name, Some(type_arguments.len())),
            Ok(MemberResolution::NoSuchMember(_))
        ) {
            return false;
        }
        let matches_arity = |m: &MethodSymbol| {
            type_arguments.is_empty() || m.type_parameters.len() == type_arguments.len()
        };
        let matching = tiers.iter().flatten().flat_map(|(owner, methods)| {
            methods.iter().filter(|m| matches_arity(m)).map(move |m| (owner, m))
        });
        let named = names.iter().any(Option::is_some);
        let Some((owner, first)) = matching.clone().min_by_key(|(_, m)| {
            (!m.accepts_argument_count(names.len()), named && map_arguments(m, names).is_none())
        }) else {
            return false;
        };
        if named && self.check_named_arguments(name, first, names, names.len()) {
            return true;
        }
        if map_arguments(first, names).is_none() {
            if matching.take(2).count() == 1 && let Some(slot) = unfilled_parameter(first, names) {
                self.report(Diagnostic::new(DiagnosticKind::MissingArgumentForParameter {
                    parameter: first.parameter_name(slot).unwrap_or("value").into(),
                    method: qualified_method_with_modes(owner, name, first),
                }, span));
            } else {
                self.report(Diagnostic::new(DiagnosticKind::NoOverloadForArgumentCount {
                    method: name.into(),
                    count: names.len() as u32 - 1,
                }, span));
            }
            return true;
        }
        let methods: Vec<_> = matching
            .filter(|(ty, m)| *ty == owner && map_arguments(m, names).is_some())
            .map(|(_, m)| m.clone())
            .collect();
        let set = self.candidates_for_type_arguments(&methods, type_arguments, inference, owner, span);
        self.report_extension_arguments(owner, name, set, inference, names, span)
    }

    /// The receiver supplies the first argument of the static call
    /// (C# 3.0 spec, 7.5.5.2, Extension method invocations). Check its
    /// conversion separately so an error points at the receiver itself.
    fn report_extension_arguments(
        &mut self,
        owner: &TypeSymbol,
        name: &str,
        set: CandidateSet,
        inference: &InferenceArguments<'_>,
        names: &WrittenArguments<'_>,
        span: Span,
    ) -> bool {
        let Some(method) = set.candidates.first() else {
            if let Some(method) = set.uninferable.first() {
                self.report_failed_inference(owner, method, span);
            } else if let Some(pointer) = set.failed_pointer {
                self.report(Diagnostic::new(DiagnosticKind::PointerTypeArgument(pointer), span));
            } else {
                return false;
            }
            return true;
        };
        let receiver = &inference.arguments[0];
        if let Some(target) = method.parameters.first()
            && self.extension_receiver_conversion(receiver, target).is_none()
        {
            let (signature, required) = if let TypeSymbol::ByRef(ty) = target {
                let mode = if method.parameter_mode(0) == Some(ParameterMode::In) { "in" } else { "ref" };
                (self.conditional_method_display(owner, method),
                    alloc::format!("{mode} {}", self.short_type_display(ty)).into())
            } else if self.type_info_of(owner).is_some_and(|info| {
                crate::reference::is_scoped_namespace(&info.namespace)
            }) {
                (self.conditional_method_display(owner, method), self.short_type_display(target))
            } else {
                (qualified_method_with_modes(owner, name, method), target.to_string().into())
            };
            self.report(Diagnostic::new(DiagnosticKind::ExtensionReceiverMismatch {
                actual: self.short_type_display(&receiver.ty),
                name: name.into(),
                method: signature,
                required,
            }, without_parentheses(&names.syntax[0].value).span));
            return true;
        }
        if let Some(origin) = &set.origins[0] {
            let before = self.diagnostics.len();
            self.check_method_type_arguments(&origin.definition, &origin.arguments, owner, span);
            if self.diagnostics.len() == before && let Some(ty) = self.invalid_parameter_type(method) {
                self.check_type_argument_constraints(ty, span);
            }
            if self.diagnostics.len() != before {
                return true;
            }
        }
        let trials = inference.trials;
        if !trials.report_failure(self, &set.candidates, inference.arguments, names, span) {
            self.report_method_group_call_failure(
                name, owner, &set.candidates, inference.arguments, names, inference.inferred_out, trials, span,
            );
        }
        true
    }

    pub(super) fn select_extension(
        &mut self,
        tiers: &[ExtensionTier],
        target: &Expr,
        type_arguments: &[TypeSymbol],
        callee: &mut BoundExpr,
        arguments: &mut Vec<BoundExpr>,
        syntax_arguments: &[Argument],
        inferred: &mut Vec<usize>,
        trials: &mut arguments::CallTrials<'_>,
        lookup_start: usize,
        span: Span,
    ) -> Result<Option<ExtensionSelection>, ()> {
        let ExprKind::MemberAccess { receiver: syntax, name } = &target.kind else { return Ok(None) };
        let BoundExprKind::MethodGroup { receiver, .. } = &mut callee.kind else { return Ok(None) };
        let mut written = Vec::with_capacity(arguments.len() + 1);
        written.push(Argument::positional((**syntax).clone()));
        if matches!(syntax.kind, ExprKind::ConditionalReceiver)
            && let Some(span) = self.conditional_receiver_span
        {
            written[0].value.span = span;
        }
        written.extend_from_slice(syntax_arguments);
        let static_names = argument_names(&written);
        let static_trials = trials.with_receiver();
        let static_inferred: Vec<_> = inferred.iter().map(|i| i + 1).collect();
        arguments.insert(0, core::mem::replace(&mut **receiver, error_expr()));
        let types: Vec<_> = arguments.iter().map(argument_type).collect();
        let inference = InferenceArguments {
            types: &types,
            names: &static_names,
            arguments,
            group_output: arguments.iter().any(|a| matches!(a.kind, BoundExprKind::MethodGroup { .. })),
            static_import: false,
            inferred_out: &static_inferred,
            trials: &static_trials,
        };
        let Some((mut set, mut owners)) = tiers.iter()
            .map(|tier| self.probe_extension_tier(tier, type_arguments, &inference, &static_names, span))
            .find(|(set, _)| !set.candidates.is_empty())
        else {
            if self.report_extension_failure(
                tiers, &name.text, type_arguments, &inference, &static_names, name.span,
            ) {
                return Err(());
            }
            **receiver = arguments.remove(0);
            return Ok(None);
        };
        // The ordinary group can have the wrong generic arity. Discard
        // that error only after finding an eligible extension method.
        self.diagnostics.truncate(lookup_start);
        let (index, method) = static_trials.resolve_extension(
            self, &name.text, &set.candidates, arguments, &static_names, &static_inferred, name.span,
        ).ok_or(())?;
        // A type can qualify a member access but cannot supply the first
        // argument of the static call (C# 3.0 spec, 7.1, Expression
        // classifications, and 7.5.5.2, Extension method invocations).
        if matches!(arguments[0].kind, BoundExprKind::TypeReference(_)) {
            let mut signature = method;
            if let Some(origin) = &set.origins[index] {
                let types: Vec<_> = origin.arguments.iter().map(|ty| self.short_type_display(ty)).collect();
                signature.name = alloc::format!("{}<{}>", name.text, types.join(", ")).into();
            }
            let member = self.conditional_method_display(&owners[index], &signature);
            self.report(Diagnostic::new(
                DiagnosticKind::ObjectReferenceRequired { member }, syntax.span,
            ));
            return Err(());
        }
        self.convert_extension_receiver(&mut arguments[0], &method, &written[0].value);
        *trials = static_trials;
        *inferred = static_inferred;
        let owner = owners.swap_remove(index);
        **receiver = self.named_type_reference(owner.clone(), target.span);
        let set = CandidateSet {
            candidates: alloc::vec![set.candidates.swap_remove(index)],
            origins: alloc::vec![set.origins.swap_remove(index)],
            ..CandidateSet::default()
        };
        Ok(Some(ExtensionSelection { owner, method, set, syntax: written }))
    }
}
