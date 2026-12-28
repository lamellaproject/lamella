//! Bind a parameterless creation through a constrained type parameter
//! (ECMA-334 4th ed 14.5.10.1, Object creation expressions).

use super::*;
use lamella_syntax::ast::CollectionElement;

mod initializers;
mod indexed;
mod collection_calls;
mod collection_members;

impl Binder {
    pub(super) fn bind_parameter_creation(
        &mut self,
        ty: TypeSymbol,
        initializer: Option<BoundInitializer>,
        span: Span,
    ) -> BoundExpr {
        let Some(factory) = self.resolve_activator_factory() else {
            self.report(Diagnostic::new(
                DiagnosticKind::MissingCompilerRequiredMember("System.Activator.CreateInstance"),
                span,
            ));
            return BoundExpr { ty, ..error_expr() };
        };
        let creation = parameter_factory_call(ty, factory);
        match initializer {
            Some(initializer) => self.initialize_parameter_value(creation, initializer),
            None => creation,
        }
    }

    pub(super) fn bind_parameter_initializer(
        &mut self,
        ty: &TypeSymbol,
        initializer: &Initializer,
        receiver: Span,
    ) -> BoundInitializer {
        match initializer {
            Initializer::Object(members) => {
                let bound = self.parameter_object_initializer(ty, members);
                self.check_nested_parameter_targets(&bound, initializer);
                bound
            }
            Initializer::Collection(elements) => self.parameter_collection_initializer(ty, elements, receiver),
        }
    }

    // Check the conversion once for the collection. Each element then makes
    // its own call on the same receiver (C# 3.0 spec, 7.5.10.3, Collection
    // initializers). The interface can come from another type parameter.
    fn parameter_collection_initializer(
        &mut self,
        ty: &TypeSymbol,
        elements: &[CollectionElement],
        receiver: Span,
    ) -> BoundInitializer {
        self.check_element_assignments(elements);
        let enumerable = type_symbol_in("System.Collections", "IEnumerable");
        let tiers = if self.satisfies_named_constraint(ty, &enumerable) {
            if let Some(bound) = self.reject_non_method_add(ty, elements) { return bound; }
            Some(self.invocable_method_tiers(ty, "Add", self.receiver_member_walk(ty)))
        } else if let Some(first) = elements.first() {
            self.report(Diagnostic::new(
                DiagnosticKind::NotACollectionInitializerTarget {
                    type_name: ty.to_string().into(),
                },
                first.initializer_brace,
            ));
            None
        } else {
            return BoundInitializer::Collection(Vec::new());
        };
        BoundInitializer::Collection(
            elements
                .iter()
                .map(|element| self.parameter_collection_element(ty, tiers.as_deref(), element, receiver))
                .collect(),
        )
    }

    // The collection resolver searches one type and its bases. First select
    // the constraint that supplies Add. An applicable class method takes
    // precedence over interface methods (C# 3.0 spec, 7.5.5.1, Method
    // invocations). From C# 4, overload resolution can choose between
    // unrelated interfaces (C# 4.0 spec, 7.6.5.1, Method invocations).
    fn parameter_collection_add_owner(
        &mut self,
        ty: &TypeSymbol,
        tiers: &[(TypeSymbol, Vec<MethodSymbol>)],
        arguments: &[BoundExpr],
        span: Span,
    ) -> Result<TypeSymbol, DiagnosticKind> {
        if let [(owner, _)] = tiers {
            return Ok(owner.clone());
        }
        if !tiers.iter().any(|(owner, _)| self.declared_kind(owner) == Some(TypeKind::Interface)) {
            return Ok(ty.clone());
        }
        let types: Vec<_> = arguments.iter().map(|arg| arg.ty.clone()).collect();
        let constants: Vec<_> = arguments.iter().map(|arg| self.argument_constant(arg)).collect();
        let trials = super::arguments::CallTrials::default();
        let inference = InferenceArguments {
            types: &types,
            names: &[],
            arguments,
            group_output: false,
            static_import: false,
            inferred_out: &[],
            trials: &trials,
        };
        let version = self.language_version;
        let set = self.invocation_candidates(
            ty,
            "Add",
            &[],
            &inference,
            span,
            |_| Some(false),
            |binder, method| is_applicable_at(binder, method, &types, &constants, version),
        )?;
        let Some(first) = set.interface_owners.first() else {
            // If no method applies, prefer a matching argument count for
            // the diagnostic, as .NET's compilers do. An ordinary class
            // call keeps its whole base chain.
            if !set.candidates.iter().any(|method| {
                is_applicable_at(self, method, &types, &constants, version)
            }) && let Some((owner, _)) = tiers
                .iter()
                .find(|(_, methods)| {
                    methods.iter().any(|m| self.accepts_argument_count_at_version(m, types.len()))
                })
                .or_else(|| tiers.first())
            {
                return Ok(owner.clone());
            }
            return Ok(ty.clone());
        };
        if set.interface_owners.iter().all(|owner| owner == first) {
            return Ok(first.clone());
        }
        if !self.invocation_requires_one_declaring_type()
            && let OverloadResult::Resolved(method) =
                resolve_overload(self, &set.candidates, &types, &constants, &[], version)
            && let Some(index) = set.candidates.iter().position(|m| *m == method)
        {
            return Ok(set.interface_owners[index].clone());
        }
        Err(DiagnosticKind::AmbiguousCall { method: "Add".into() })
    }

    fn parameter_collection_element(
        &mut self,
        ty: &TypeSymbol,
        tiers: Option<&[(TypeSymbol, Vec<MethodSymbol>)]>,
        element: &CollectionElement,
        receiver: Span,
    ) -> BoundCollectionElement {
        let start = self.diagnostic_count();
        let mut trials = arguments::CallTrials::default();
        let mut arguments: Vec<_> = element
            .arguments
            .iter()
            .enumerate()
            .map(|(index, expr)| trials.bind_argument(self, index, expr))
            .collect();
        let element_failed = self.errors_since(start);
        let Some(tiers) = tiers else {
            return BoundCollectionElement { arguments, add: None };
        };
        let owner = match self.parameter_collection_add_owner(ty, tiers, &arguments, element.span) {
            Ok(owner) => owner,
            Err(kind) => {
                self.report(Diagnostic::new(kind, element.span));
                return BoundCollectionElement { arguments, add: None };
            }
        };
        let mark = self.diagnostic_count();
        // As on a class receiver, a generic or static Add is resolved as a written
        // call is (C# 3.0 spec, 7.5.10.3, Collection initializers, and 7.5.5.1,
        // Method invocations).
        let extension_trials = trials.with_receiver();
        let group = arguments.iter().any(|argument| matches!(argument.kind, BoundExprKind::MethodGroup { .. }));
        let resolve_as_call = group || trials.has_deferred() || tiers.iter().any(|(_, methods)| methods.iter().any(Self::add_resolves_as_a_call));
        let resolved = if tiers.is_empty() {
            None
        } else if resolve_as_call {
            trials.resolve_element_add(
                self,
                &owner,
                &element.arguments,
                &mut arguments,
                group,
                element.span,
            )
        } else {
            self.resolve_collection_add(&owner, &arguments, element.span)
        };
        if !element_failed && (resolved.is_none() || self.diagnostics[mark..].iter().any(|d| matches!(d.kind, DiagnosticKind::Inaccessible { .. }))) {
            let collection = BoundExpr { kind: BoundExprKind::DefaultValue(ty.clone()), ty: ty.clone() };
            if let Some(call) = self.try_extension_add(&collection, receiver, element, &arguments, &extension_trials, mark) {
                return call;
            }
        }
        let Some((add, omitted, params)) = resolved else {
            self.report_element_add_error(ty, tiers, element, mark);
            return BoundCollectionElement { arguments, add: None };
        };
        self.check_parameter_add(ty, tiers, &add, element.span);
        self.check_obsolete_add(&add, element.span);
        for (written, value) in element.arguments.iter().zip(&arguments) {
            if typeless_kind(&value.ty).is_some() {
                self.report_target_typed_conditionals(value, written);
            }
        }
        for (parameter, literal) in omitted {
            arguments.push(self.default_argument(&parameter, &literal));
        }
        let arguments = if params {
            self.bind_params_arguments(&add, arguments)
        } else {
            arguments
                .into_iter()
                .zip(&add.parameters)
                .map(|(argument, parameter)| self.convert(argument, parameter))
                .collect()
        };
        BoundCollectionElement { arguments, add: Some(add) }
    }

    fn check_parameter_add(
        &mut self,
        ty: &TypeSymbol,
        tiers: &[(TypeSymbol, Vec<MethodSymbol>)],
        add: &MethodReference,
        span: Span,
    ) {
        // A generic Add is found by its declared parameters, before the
        // element's type arguments replaced its own type parameters.
        let generic = add.instantiation.as_deref().filter(|open| !open.type_parameters.is_empty());
        let Some(method) = tiers
            .iter()
            .filter(|(owner, _)| *owner == add.declaring_type)
            .flat_map(|(_, methods)| methods)
            .find(|method| match generic {
                Some(open) => {
                    method.type_parameters.len() == open.type_parameters.len()
                        && method.parameters == open.parameters
                }
                None => method.type_parameters.is_empty() && method.parameters == add.parameters,
            })
        else {
            return;
        };
        let owner = &add.declaring_type;
        if method.is_static {
            self.report(Diagnostic::new(
                DiagnosticKind::StaticCollectionAdd(qualified_method_with_modes(
                    owner, "Add", method,
                )),
                span,
            ));
        } else if let Some(kind) = self.protected_qualifier_error(
            owner,
            method.accessibility,
            false,
            Receiver::Instance,
            &self.lookup_type_of(ty),
            "Add",
            Some(&add.parameters),
        ) {
            self.report(Diagnostic::new(kind, span));
        }
    }

    // Keep the ordinary overload diagnostic for a wrong argument count.
    // If a conversion fails, report CS1950 at the element and the
    // conversion error at the argument, as .NET's compilers do.
    pub(super) fn report_element_add_error(
        &mut self,
        ty: &TypeSymbol,
        tiers: &[(TypeSymbol, Vec<MethodSymbol>)],
        element: &CollectionElement,
        mark: usize,
    ) {
        let [error] = &self.diagnostics()[mark..] else {
            if self.diagnostic_count() == mark {
                self.report(Diagnostic::new(self.missing_add_error(ty), element.span));
            }
            return;
        };
        let Some((owner, method)) = tiers.iter().find_map(|(owner, methods)| {
            methods
                .iter()
                .find(|m| self.accepts_argument_count_at_version(m, element.arguments.len()))
                .map(|m| (owner, m))
        }) else {
            return;
        };
        let name = qualified_method_with_modes(owner, "Add", method);
        match &error.kind {
            DiagnosticKind::ArgumentModeRequired { .. } => {
                self.truncate_diagnostics(mark);
                self.report(Diagnostic::new(
                    DiagnosticKind::ByRefCollectionAdd(name),
                    element.span,
                ));
            }
            DiagnosticKind::ArgumentConversion { index, .. } => {
                let span = element.arguments[*index as usize - 1].span;
                let kind = error.kind.clone();
                self.truncate_diagnostics(mark);
                self.report(Diagnostic::new(
                    DiagnosticKind::InvalidCollectionArguments(name),
                    element.span,
                ));
                self.report(Diagnostic::new(kind, span));
            }
            _ => {}
        }
    }

    // Each pair of braces starts a new set of member names (C# 3.0 spec,
    // 7.5.10.2, Object initializers). A child may have a concrete type even
    // when its parent is a type parameter.
    fn parameter_object_initializer(
        &mut self,
        ty: &TypeSymbol,
        members: &[MemberInitializer],
    ) -> BoundInitializer {
        let mut names = alloc::collections::BTreeSet::new();
        let mut bound = Vec::with_capacity(members.len());
        for member in members {
            if let Some(error) = self.misplaced_element(member) { bound.push(error); continue; }
            if !names.insert(&member.name) {
                self.report(Diagnostic::new(
                    DiagnosticKind::DuplicateMemberInitializer(member.name.clone()),
                    member.span,
                ));
            }
            bound.push(self.parameter_initializer_member(ty, member));
        }
        BoundInitializer::Object(bound)
    }

    // The effective base class and the interfaces in the constraints supply
    // the members (C# 3.0 spec, 7.3, Member lookup). An ordinary access can
    // refuse an interface property here. An initializer can call its accessor
    // on the storage that holds the value being initialized.
    fn parameter_member_lookup(
        &self,
        ty: &TypeSymbol,
        name: &str,
    ) -> Result<MemberResolution, DiagnosticKind> {
        if let Some((event, owner)) = self.event_declaration(ty, name)
            && self.is_accessible(&owner, event.accessibility)
        {
            let event = qualified_member(&owner, name);
            if !self
                .type_info_of(&owner)
                .is_some_and(|info| info.find_field(name).is_some())
            {
                return Err(DiagnosticKind::InvalidEventAssignment(event));
            }
            if self.outside_event_declarer(&owner) {
                return Err(DiagnosticKind::EventOutsideAddRemove { event, declaring: owner.to_string().into() });
            }
        }
        match self.lookup_member(ty, name, None) {
            Err(DiagnosticKind::FeatureNotInThisBuild { .. }) => {
                let mut candidates = Vec::new();
                let mut events = Vec::new();
                for (owner, info) in self.receiver_member_walk(ty) {
                    if info.kind != TypeKind::Interface {
                        continue;
                    }
                    if info
                        .find_event(name)
                        .is_some_and(|event| self.is_accessible(&owner, event.accessibility))
                    {
                        events.push(owner);
                    } else if let Some((member, true)) =
                        self.member_declared_in(&owner, &info, name)
                    {
                        candidates.push((owner, member));
                    }
                }
                for owner in events {
                    if !candidates
                        .iter()
                        .any(|(ty, _)| self.transitive_interfaces(ty).contains(&owner))
                    {
                        return Err(DiagnosticKind::InvalidEventAssignment(qualified_member(
                            &owner, name,
                        )));
                    }
                }
                self.select_interface_member(candidates, name, None)
            }
            other => other,
        }
    }

    // A protected member can be accessible in the current class while a
    // particular receiver is too general to use it. Check the effective
    // base class of the receiver (C# 3.0 spec, 3.5.3, Protected access for
    // instance members, and 10.1.5, Type parameter constraints).
    fn check_parameter_initializer_access(
        &self,
        qualifier: &TypeSymbol,
        name: &str,
        member: MemberResolution,
    ) -> Result<MemberResolution, DiagnosticKind> {
        let (owner, access, is_static) = match &member {
            MemberResolution::Field(field) => {
                (&field.declaring_type, field.accessibility, field.is_static)
            }
            MemberResolution::Property {
                declaring_type,
                accessibility,
                is_static,
                ..
            } => (declaring_type, *accessibility, *is_static),
            _ => return Ok(member),
        };
        if !self.is_accessible(owner, access) {
            return Err(DiagnosticKind::Inaccessible {
                member: qualified_member(owner, name),
            });
        }
        if let Some(error) = self.protected_qualifier_error(
            owner,
            access,
            is_static,
            Receiver::Instance,
            qualifier,
            name,
            None,
        ) {
            return Err(error);
        }
        Ok(member)
    }

    fn parameter_initializer_member(
        &mut self,
        ty: &TypeSymbol,
        member: &MemberInitializer,
    ) -> BoundMemberInitializer {
        let name = &member.name;
        let qualifier = self.lookup_type_of(ty);
        let result = self
            .parameter_member_lookup(ty, name)
            .and_then(|found| self.check_parameter_initializer_access(&qualifier, name, found));
        let error = match result {
            Ok(MemberResolution::Property {
                declaring_type: owner,
                is_static,
                ty: property_ty,
                ..
            }) => {
                let nested = matches!(member.value, MemberInitializerValue::Nested(_));
                let (getter, setter) = self.property_accessor_declarers(&owner, name);
                if is_static
                    || (!nested && !self.property_has_setter(&setter, name))
                    || (nested
                        && (self.is_value_type(&property_ty)
                            || self.is_required_member(&owner, name)))
                {
                    return self.bind_member_initializer(&owner, member);
                }
                let (getter_instantiation, setter_instantiation) =
                    self.property_accessor_instantiations(&getter, &setter, name, &property_ty);
                let (accessor, instantiation) =
                    if nested { (getter, getter_instantiation) } else { (setter, setter_instantiation) };
                self.check_property_accessor(
                    &qualifier,
                    Receiver::Instance,
                    &accessor,
                    name,
                    nested,
                    member.span,
                );
                let target = BoundInitializerTarget::Property {
                    setter_declaring_type: accessor,
                    ty: property_ty,
                    instantiation,
                };
                return self.parameter_initializer_value(member, target);
            }
            Ok(MemberResolution::Field(field)) => {
                let nested = matches!(member.value, MemberInitializerValue::Nested(_));
                if field.is_static
                    || (!nested && field.is_readonly)
                    || (nested && self.is_required_member(&field.declaring_type, name))
                {
                    return self.bind_member_initializer(&field.declaring_type, member);
                }
                // A nested assignment through a readonly reference leaves
                // the field itself alone (C# 3.0 spec, 7.5.10.2, Object initializers).
                if field.is_readonly
                    && (self.is_value_type(&field.ty)
                        || self.satisfies_value_type_constraint(&field.ty))
                {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ReadonlyFieldInitializer {
                            member: qualified_field(&field),
                            type_name: field.ty.to_string().into(),
                        },
                        member.span,
                    ));
                }
                return self
                    .parameter_initializer_value(member, BoundInitializerTarget::Field(field));
            }
            Ok(MemberResolution::Event { declaring_type, .. }) => {
                return self.bind_member_initializer(&declaring_type, member);
            }
            Ok(MemberResolution::MethodGroup) => {
                DiagnosticKind::InvalidInitializerMember(name.clone())
            }
            Ok(MemberResolution::Unknown | MemberResolution::NoSuchMember(_)) => {
                DiagnosticKind::MemberNotFound {
                    type_name: ty.to_string().into(),
                    member: name.clone(),
                }
            }
            Err(kind) => kind,
        };
        self.report(Diagnostic::new(error, member.span));
        BoundMemberInitializer {
            name: name.clone(),
            target: BoundInitializerTarget::Unresolved,
            value: BoundMemberInitializerValue::Expression(error_expr()),
        }
    }

    fn parameter_initializer_value(
        &mut self,
        member: &MemberInitializer,
        target: BoundInitializerTarget,
    ) -> BoundMemberInitializer {
        let ty = match &target {
            BoundInitializerTarget::Field(field) => &field.ty,
            BoundInitializerTarget::Property { ty, .. } => ty,
            BoundInitializerTarget::Unresolved => unreachable!(),
        };
        let value = match &member.value {
            MemberInitializerValue::Expression(expr) => BoundMemberInitializerValue::Expression(
                self.parameter_initializer_assignment(ty, expr),
            ),
            MemberInitializerValue::Nested(nested) => {
                let inner = match nested {
                    Initializer::Object(members) if !matches!(ty, TypeSymbol::Parameter(_)) => {
                        self.parameter_object_initializer(ty, members)
                    }
                    _ => self.bind_initializer(ty, nested, member.span),
                };
                BoundMemberInitializerValue::Nested(inner)
            }
        };
        BoundMemberInitializer {
            name: member.name.clone(),
            target,
            value,
        }
    }

    // An assignment conversion applies to the right operand (C# 3.0 spec,
    // 7.16.1, Simple assignment). Use its span for conversion errors.
    fn parameter_initializer_assignment(&mut self, ty: &TypeSymbol, expr: &Expr) -> BoundExpr {
        let value = self.bind_convertible(expr);
        if typeless_kind(&value.ty).is_some() {
            self.finish_typeless(value, expr, ty)
        } else {
            self.check_assignable(&value, ty, expr.span);
            self.convert(value, ty)
        }
    }

    // A nested initializer assigns to members of the field itself
    // (C# 3.0 spec, 7.5.10.2, Object initializers). For a field of type T,
    // pass its address to the constrained interface call so the setter
    // updates the field when T is a struct (ECMA-335 3rd ed III.2.1,
    // constrained. - (prefix) invoke a member on a value of a variable type).
    pub(super) fn initialize_nested_parameters(
        &mut self,
        mut creation: BoundExpr,
        syntax: Option<&Initializer>,
    ) -> BoundExpr {
        let Some(syntax) = syntax else {
            return creation;
        };
        let mut inner = &mut creation;
        let initializer = loop {
            match &mut inner.kind {
                BoundExprKind::Sequence { value, .. } => inner = value,
                BoundExprKind::ObjectCreation { initializer, .. } => break initializer,
                _ => return creation,
            }
        };
        if let Some(initializer) =
            initializer.take_if(|init| self.check_nested_parameter_targets(init, syntax) || self.needs_add_effects(init))
        {
            return self.initialize_parameter_value(creation, initializer);
        }
        creation
    }

    // A nested initializer can write through a field, but a property whose
    // type has a struct constraint returns a copy (C# 3.0 spec, 7.5.10.2,
    // Object initializers, and 10.1.5, Type parameter constraints).
    fn check_nested_parameter_targets(
        &mut self,
        bound: &BoundInitializer,
        syntax: &Initializer,
    ) -> bool {
        let (BoundInitializer::Object(members), Initializer::Object(written)) = (bound, syntax)
        else {
            return false;
        };
        let mut found = false;
        for (member, syntax) in members.iter().zip(written) {
            let (
                BoundMemberInitializerValue::Nested(nested),
                MemberInitializerValue::Nested(inner),
            ) = (&member.value, &syntax.value)
            else {
                continue;
            };
            let ty = match &member.target {
                BoundInitializerTarget::Field(field) => &field.ty,
                BoundInitializerTarget::Property {
                    setter_declaring_type: owner,
                    ty,
                    ..
                } => {
                    if matches!(ty, TypeSymbol::Parameter(_))
                        && self.satisfies_value_type_constraint(ty)
                    {
                        self.report(Diagnostic::new(
                            DiagnosticKind::ValueTypePropertyInitializer {
                                member: qualified_member(owner, &member.name),
                                type_name: ty.to_string().into(),
                            },
                            syntax.span,
                        ));
                    }
                    ty
                }
                BoundInitializerTarget::Unresolved => continue,
            };
            found |= matches!(ty, TypeSymbol::Parameter(_))
                || self.check_nested_parameter_targets(nested, inner);
        }
        found
    }

    // Construct once, apply the initializers in order and read the stored
    // result after the last write (C# 3.0 spec, 7.5.10.1, Object creation
    // expressions). The inner sequence evaluates its operands in the outer
    // scope, so each one can still address the temporary holding the result.
    fn initialize_parameter_value(
        &self,
        creation: BoundExpr,
        initializer: BoundInitializer,
    ) -> BoundExpr {
        let stored = BoundExpr {
            kind: BoundExprKind::Temp(0),
            ty: creation.ty.clone(),
        };
        let mut effects = Vec::new();
        self.parameter_initializer_effects(&stored, initializer, &mut effects);
        if effects.is_empty() {
            return creation;
        }
        let index = effects.iter().filter(|effect| !effect.ty.is_void()).count();
        effects.push(stored);
        let result = BoundExpr {
            kind: BoundExprKind::Temp(index as u32),
            ty: creation.ty.clone(),
        };
        Self::spilling(Self::spilling(result, effects), alloc::vec![creation])
    }

    // Each assignment in a nested initializer evaluates its own path to
    // the member (C# 3.0 spec, 7.5.10.2, Object initializers). This repeats
    // a property getter and preserves the storage of a struct field.
    fn parameter_initializer_effects(
        &self,
        receiver: &BoundExpr,
        initializer: BoundInitializer,
        effects: &mut Vec<BoundExpr>,
    ) {
        let members = match initializer {
            BoundInitializer::Object(members) => members,
            BoundInitializer::Collection(elements) => {
                for element in elements {
                    effects.push(match element.add {
                        Some(add) => self.collection_call_effect(receiver, add, element.arguments),
                        // Flow analysis still needs the reads and writes in
                        // each argument when the call fails to bind.
                        None => Self::spilling(error_expr(), element.arguments),
                    });
                }
                return;
            }
        };
        for member in members {
            let target = match member.target {
                BoundInitializerTarget::Field(field) => {
                    // The verifier recognizes the class constraint on the boxed
                    // parameter (ECMA-335 3rd ed III.1.8.1.1, Verification algorithm).
                    let receiver = if matches!(receiver.ty, TypeSymbol::Parameter(_)) {
                        self.convert(receiver.clone(), &field.declaring_type)
                    } else {
                        receiver.clone()
                    };
                    BoundExpr {
                        ty: field.ty.clone(),
                        kind: BoundExprKind::FieldAccess {
                            receiver: Box::new(receiver),
                            name: member.name,
                            field: Some(field),
                        },
                    }
                }
                BoundInitializerTarget::Property {
                    setter_declaring_type: owner,
                    ty,
                    ..
                } => {
                    let (getter, setter) =
                        self.property_accessor_instantiations(&owner, &owner, &member.name, &ty);
                    let mut method = MethodReference {
                        declaring_type: owner,
                        name: format!("get_{}", member.name).into(),
                        parameters: Vec::new(),
                        return_type: ty.clone(),
                        is_static: false,
                        is_vararg: false,
                        instantiation: None,
                        declaring_instantiation: getter,
                    };
                    if let BoundMemberInitializerValue::Expression(value) = member.value {
                        method.name = format!("set_{}", member.name).into();
                        method.parameters.push(ty);
                        method.return_type = TypeSymbol::Special(SpecialType::Void);
                        method.declaring_instantiation = setter;
                        effects.push(parameter_initializer_call(
                            receiver,
                            method,
                            alloc::vec![value],
                        ));
                        continue;
                    }
                    parameter_initializer_call(receiver, method, Vec::new())
                }
                BoundInitializerTarget::Unresolved => {
                    effects.push(error_expr());
                    continue;
                }
            };
            match member.value {
                BoundMemberInitializerValue::Expression(value) => effects.push(BoundExpr {
                    ty: target.ty.clone(),
                    kind: BoundExprKind::Assignment {
                        operator: AssignmentOperator::Assign,
                        target: Box::new(target),
                        value: Box::new(value),
                        checked: self.checked_context,
                    },
                }),
                BoundMemberInitializerValue::Nested(nested) => {
                    self.parameter_initializer_effects(&target, nested, effects);
                }
            }
        }
    }

    fn resolve_activator_factory(&self) -> Option<&MethodSymbol> {
        let activator = self.model.get("System", "Activator")?;
        let declaring = type_symbol_in("System", "Activator");
        if activator.assembly != self.model.get("System", "Object")?.assembly
            || activator.kind != TypeKind::Class
            || !self.type_is_accessible_here(&declaring)
        {
            return None;
        }
        activator.methods.iter().find(|method| {
            let [parameter] = method.type_parameters.as_slice() else {
                return false;
            };
            &*method.name == "CreateInstance"
                && method.is_static
                && !method.is_vararg
                && method.parameters.is_empty()
                && method.return_required_modifiers.is_empty()
                && matches!(&method.return_type, TypeSymbol::Parameter(result) if result.as_ref() == parameter)
                && self.is_accessible(&declaring, method.accessibility)
        })
    }
}

fn parameter_initializer_call(
    receiver: &BoundExpr,
    method: MethodReference,
    arguments: Vec<BoundExpr>,
) -> BoundExpr {
    let callee = BoundExpr {
        kind: BoundExprKind::MethodGroup {
            receiver: Box::new(receiver.clone()),
            receiver_is_explicit: true,
            name: method.name.clone(),
        },
        ty: TypeSymbol::Error,
    };
    BoundExpr {
        ty: method.return_type.clone(),
        kind: BoundExprKind::Call {
            callee: Box::new(callee),
            arguments,
            method: Some(method),
        },
    }
}

// The factory returns its own type parameter in the definition. The call returns
// the caller's type argument, even when that argument belongs to the enclosing
// type (C# 10.0 proposal, Parameterless struct constructors, Type parameter
// constraints: `new()` and `struct`).
fn parameter_factory_call(ty: TypeSymbol, factory: &MethodSymbol) -> BoundExpr {
    let instantiation = MethodInstantiation {
        arguments: alloc::vec![ty.clone()],
        type_parameters: factory.type_parameters.clone(),
        parameters: Vec::new(),
        return_type: factory.return_type.clone(),
    };
    BoundExpr {
        kind: BoundExprKind::Call {
            callee: Box::new(error_expr()),
            arguments: Vec::new(),
            method: Some(MethodReference {
                declaring_type: type_symbol_in("System", "Activator"),
                name: factory.name.clone(),
                parameters: Vec::new(),
                return_type: ty.clone(),
                is_static: true,
                is_vararg: false,
                instantiation: Some(Box::new(instantiation)),
                declaring_instantiation: None,
            }),
        },
        ty,
    }
}
