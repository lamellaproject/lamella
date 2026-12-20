//! Foreach member lookup on interfaces and constrained parameters (edition 4, 14.3 and 25.7.2).

use super::*;

enum PatternMember {
    Method(MethodSymbol),
    Property(PropertySymbol),
    Other,
}

struct PatternDeclaration {
    declaring: TypeSymbol,
    interface: bool,
    member: PatternMember,
}

impl PatternDeclaration {
    fn is_method(&self) -> bool {
        matches!(self.member, PatternMember::Method(_))
    }

    fn is_class_member(&self) -> bool {
        !self.interface && !is_system_object(&self.declaring)
    }

    fn is_readable_current(&self, binder: &Binder) -> bool {
        matches!(&self.member, PatternMember::Property(property)
            if property.accessibility == Accessibility::Public
                && !property.is_static
                && property.has_getter
                && property.getter_accessibility
                    .is_some_and(|access| binder.is_accessible(&self.declaring, access)))
    }
}

impl Binder {
    /// Pattern methods may omit arguments in C# 2 through 7.3. At other versions,
    /// the selected method must be parameterless.
    pub(super) fn foreach_pattern_accepts_parameter_count(&self, count: usize) -> bool {
        count == 0
            || (self.language_version >= LanguageVersion::CSharp2
                && self.language_version < LanguageVersion::CSharp8)
    }

    fn foreach_member_base(&self, derived: &TypeSymbol, base: &TypeSymbol) -> bool {
        derived != base
            && self
                .member_lookup_walk(derived, false)
                .skip(1)
                .any(|(ty, _)| ty == *base)
    }

    /// Keeps declaration identity across interface diamonds and unrelated interfaces. Equal
    /// signatures in unrelated interfaces are distinct candidates, not duplicate declarations.
    fn foreach_parameter_lookup(&self, ty: &TypeSymbol, name: &str) -> Vec<PatternDeclaration> {
        let mut declarations = Vec::new();
        let mut visited = Vec::new();
        for root in core::iter::once(self.lookup_type_of(ty)).chain(self.effective_interface_set(ty)) {
            for (declaring, info) in self.member_lookup_walk(&root, true) {
                if visited.contains(&declaring) {
                    continue;
                }
                visited.push(declaring.clone());
                let interface = info.kind == TypeKind::Interface;
                let mut push = |member| {
                    declarations.push(PatternDeclaration {
                        declaring: declaring.clone(),
                        interface,
                        member,
                    });
                };
                for method in info.methods_named(name) {
                    if !method.is_override
                        && method.explicit_interface.is_none()
                        && self.is_accessible(&declaring, method.accessibility)
                    {
                        push(PatternMember::Method(method.clone()));
                    }
                }
                for property in info
                    .properties
                    .iter()
                    .filter(|property| &*property.name == name)
                {
                    if !property.is_override
                        && property.explicit_interface.is_none()
                        && self.is_accessible(&declaring, property.accessibility)
                    {
                        push(PatternMember::Property(property.clone()));
                    }
                }
                if info.fields.iter().any(|field| {
                    &*field.name == name && self.is_accessible(&declaring, field.accessibility)
                }) || info.events.iter().any(|event| {
                    &*event.name == name && self.is_accessible(&declaring, event.accessibility)
                }) {
                    push(PatternMember::Other);
                }
                let definition = type_symbol_in(&info.namespace, &info.name).to_string();
                if self
                    .model
                    .get(&definition, name)
                    .is_some_and(|nested| self.is_accessible(&declaring, nested.accessibility))
                {
                    push(PatternMember::Other);
                }
            }
        }
        // Hiding precedes applicability. A method hides non-methods and methods with the same
        // signature; a non-method hides all base members. The same rule removes interface
        // members hidden by class declarations (14.3). Different overloads remain candidates
        // for the foreach pattern's empty argument list (15.8.4).
        let hidden: Vec<_> = declarations
            .iter()
            .map(|candidate| {
                declarations.iter().any(|other| {
                    let hides = match (&other.member, &candidate.member) {
                        (PatternMember::Method(hider), PatternMember::Method(hidden)) => {
                            hider.type_parameters.len() == hidden.type_parameters.len()
                                && hider.parameters == hidden.parameters
                        }
                        _ => true,
                    };
                    hides
                        && (self.foreach_member_base(&other.declaring, &candidate.declaring)
                            || (other.is_class_member() && candidate.interface))
                })
            })
            .collect();
        declarations
            .into_iter()
            .zip(hidden)
            .filter_map(|(declaration, hidden)| (!hidden).then_some(declaration))
            .collect()
    }

    /// Virtual parameter lists come from the first declaration or override reached from the
    /// static receiver (12.6.2.2). This does not change the declaration used for member hiding.
    fn foreach_method_parameters(
        &self,
        ty: &TypeSymbol,
        declaration: &PatternDeclaration,
        method: &MethodSymbol,
    ) -> (TypeSymbol, MethodSymbol) {
        if !declaration.interface && (method.is_virtual || method.is_abstract) {
            for (declaring, info) in self.member_lookup_walk(&self.lookup_type_of(ty), false) {
                if declaring == declaration.declaring {
                    break;
                }
                if let Some(overriding) = info.methods_named(&method.name).find(|candidate| {
                    candidate.is_override
                        && candidate.type_parameters.len() == method.type_parameters.len()
                        && candidate.parameters == method.parameters
                }) {
                    return (declaring, overriding.clone());
                }
            }
        }
        (declaration.declaring.clone(), method.clone())
    }

    /// C# 1 chooses the pattern expansion when the enumerator has both required
    /// members. Binding the expansion can then reveal an ambiguous call or
    /// property access (ECMA-334 2nd ed 15.8.4, The foreach statement).
    pub(super) fn foreach_has_enumerator_pattern(&mut self, ty: &TypeSymbol, span: Span) -> bool {
        if !self.type_info_of(ty).is_some_and(|info| info.kind == TypeKind::Interface) {
            return self.foreach_enumerator_members(ty, span).is_some();
        }
        self.foreach_parameter_lookup(ty, "Current")
            .iter()
            .any(|member| member.is_readable_current(self))
            && self.foreach_parameter_lookup(ty, "MoveNext").iter().any(|declaration| {
                matches!(&declaration.member, PatternMember::Method(method)
                    if method.accessibility == Accessibility::Public && !method.is_static
                        && method.type_parameters.is_empty() && method.parameters.is_empty()
                        && method.return_type == TypeSymbol::Special(SpecialType::Boolean))
            })
    }

    /// The Current and MoveNext of an enumerator that is a type parameter or, at every version,
    /// an interface, found by the combined lookup, including split constraints and inherited
    /// members. The foreach disposal rule explicitly includes type parameters, despite the older
    /// class/struct/interface wording (edition 4, 15.8.4).
    pub(super) fn foreach_parameter_members(
        &mut self,
        ty: &TypeSymbol,
        span: Span,
    ) -> Option<(MethodReference, MethodReference)> {
        let properties = self.foreach_parameter_lookup(ty, "Current");
        let [current] = &properties[..] else {
            return None;
        };
        if !current.is_readable_current(self) {
            return None;
        }
        let get_current = self.resolve_property_getter(&current.declaring, "Current", span)?;
        let (declaring, chosen) = self.foreach_best_method(ty, "MoveNext")?;
        if chosen.is_static
            || chosen.accessibility != Accessibility::Public
            || chosen.return_type != TypeSymbol::Special(SpecialType::Boolean)
            || (!self.language_version.foreach_incomplete_pattern_uses_interface()
                && !self.foreach_pattern_accepts_parameter_count(chosen.parameters.len()))
        {
            return None;
        }
        Some((self.foreach_method_reference(declaring, &chosen), get_current))
    }

    /// The public instance method `name` that a foreach pattern calls with an empty argument list on
    /// an interface or a type parameter. A member that hides another takes its place, and two
    /// unrelated interfaces that each declare the method leave none (ECMA-334 4th ed 14.3, Member
    /// lookup, and 15.8.4, The foreach statement).
    pub(super) fn foreach_interface_method(
        &mut self,
        ty: &TypeSymbol,
        name: &str,
    ) -> Option<MethodReference> {
        let (declaring, chosen) = self.foreach_best_method(ty, name)?;
        let usable = !chosen.is_static
            && chosen.accessibility == Accessibility::Public
            && self.foreach_pattern_accepts_parameter_count(chosen.parameters.len());
        usable.then(|| self.foreach_method_reference(declaring, &chosen))
    }

    /// The best method `name` for an empty argument list among those the combined lookup finds, with
    /// the type that declares it.
    fn foreach_best_method(
        &mut self,
        ty: &TypeSymbol,
        name: &str,
    ) -> Option<(TypeSymbol, MethodSymbol)> {
        let members = self.foreach_parameter_lookup(ty, name);
        if members.iter().any(|member| !member.is_method()) {
            return None;
        }
        let mut applicable: Vec<_> = members
            .iter()
            .filter_map(|declaration| match &declaration.member {
                // An empty argument list cannot infer any method type argument.
                PatternMember::Method(method) if method.type_parameters.is_empty() => {
                    Some(self.foreach_method_parameters(ty, declaration, method))
                }
                _ => None,
            })
            .filter(|(_, method)| {
                is_applicable_at(self, method, &[], &[], self.language_version)
            })
            .collect();
        if self.language_version.foreach_incomplete_pattern_uses_interface() && applicable.len() > 1 {
            // An applicable method removes candidates on its base interfaces.
            // In the C# 1 expansion, the remaining candidates must all belong to
            // one type (ECMA-334 2nd ed 14.5.5.1, Method invocations).
            let (owner, _) = applicable.iter().find(|(owner, _)| {
                applicable.iter().all(|(other, _)| {
                    owner == other || self.foreach_member_base(owner, other)
                })
            })?;
            let owner = owner.clone();
            applicable.retain(|(declaring, _)| *declaring == owner);
        }
        // C# 2 ranks the whole group with an empty argument list
        // (ECMA-334 4th ed 15.8.4, The foreach statement).
        let methods: Vec<_> = applicable.iter().map(|(_, method)| method).collect();
        let chosen = best_candidate(self, &methods, &[], &[], self.language_version)?;
        applicable.iter().find(|(_, method)| core::ptr::eq(method, chosen)).cloned()
    }

    fn foreach_method_reference(
        &self,
        declaring_type: TypeSymbol,
        method: &MethodSymbol,
    ) -> MethodReference {
        MethodReference {
            declaring_instantiation: self.declaring_instantiation_of(
                &declaring_type,
                &method.name,
                &method.parameters,
            ),
            declaring_type,
            name: method.name.clone(),
            parameters: method.parameters.clone(),
            return_type: method.return_type.clone(),
            is_static: method.is_static,
            is_vararg: method.is_vararg,
            instantiation: None,
        }
    }

    /// Interface calls on a generic enumerator must address its original storage (25.7.3).
    /// Recognizing the pattern does not authorize lowering those calls through boxed copies.
    pub(crate) fn foreach_needs_generic_interface_calls(
        &self,
        enumerator: &TypeSymbol,
        move_next: &MethodReference,
        current: &MethodReference,
    ) -> bool {
        self.is_bare_type_parameter(enumerator)
            && [move_next, current].iter().any(|method| {
                self.type_info_of(&method.declaring_type)
                    .is_some_and(|info| info.kind == TypeKind::Interface)
            })
    }
}
