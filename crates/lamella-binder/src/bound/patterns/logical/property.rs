//! Check the saved receiver, test its members and assign the matched value.

use super::{
    BinaryOperator, Binder, BoundExpr, BoundExprKind, CompositePattern, Diagnostic, DiagnosticKind,
    Expr, ExprKind, Pattern, PatternDesignation, PatternForm, PatternSite, PatternValues, Span,
    SpecialType, TypeSymbol, TypedPattern, UnaryOperator, lower_pattern_test, nullable_underlying,
    pattern_assignment, pattern_binary, pattern_boolean, store_pattern_variable,
};
use crate::bound::pattern_space::{Component, Coverage};
use crate::bound::{
    MemberResolution, PatternSlot, integer_literal, is_system_object, is_tuple_definition,
    is_value_tuple, member_lookup_diagnostic, qualified_method, tuple_elements, tuple_item_index,
};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use lamella_syntax::ast::{Identifier, PatternClause, PatternElement};

/// Each name is relative to its receiver. The two spellings of
/// `A.B` and `A: { B: ... }` constrain the same member (C# 10.0
/// proposal, Extended property patterns, Detailed design).
#[derive(Default)]
struct PropertyConstraints<'a> {
    values: Option<PatternValues>,
    members: BTreeMap<&'a str, Self>,
    positions: BTreeMap<usize, Self>,
}

impl PropertyConstraints<'_> {
    fn constrain_member(&mut self, ty: &TypeSymbol, child: &mut TypedPattern) {
        let Some(values) = child.values.take() else {
            return;
        };
        self.values = match self.values.take() {
            Some(previous) => previous.intersect(values),
            None => Some(values),
        };
        if self.values.as_ref().and_then(|v| v.known(ty)) == Some(false) {
            child.known = Some(false);
        }
    }
}

impl TypedPattern {
    fn at(mut self, part: Component, ty: TypeSymbol) -> Self {
        self.coverage = self.coverage.on(part, ty);
        self
    }

    fn require_member(mut self, child: Self) -> Self {
        if child.known != Some(true) && self.known != Some(false) {
            self.values = None;
            self.known = child.known;
        }
        self.test = pattern_binary(BinaryOperator::LogicalAnd, self.test, child.test);
        self.coverage = self.coverage.and(child.coverage);
        self
    }
}

fn pattern_location(pattern: &Pattern) -> Span {
    match pattern {
        Pattern::Type(ty) | Pattern::Declaration { ty, .. } => ty.span,
        Pattern::Constant(value) => value.span,
        Pattern::Discard(at) => *at,
        Pattern::Composite(p) => p.span,
    }
}

fn tuple_interface_number(value: usize) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Literal(integer_literal(value as i64)),
        ty: TypeSymbol::Special(SpecialType::Int32),
    }
}

impl Binder {
    /// Keep the tuple element names of the expression on the temporary.
    /// Its type alone only identifies the fields by position.
    pub(in crate::bound) fn declare_pattern_subject(&mut self, name: &str, value: &BoundExpr) {
        self.declare_local(name, value.ty.clone());
        if is_value_tuple(&value.ty) {
            let names = self.tuple_names_of(value);
            self.record_local_tuple_names(name, names);
        }
    }

    pub(super) fn bind_property_pattern(
        &mut self,
        subject: &Expr,
        input: &TypeSymbol,
        pattern: &CompositePattern,
        site: PatternSite,
    ) -> TypedPattern {
        self.bind_property_clause(subject, input, pattern, site, None)
    }

    fn bind_property_clause<'a>(
        &mut self,
        subject: &Expr,
        input: &TypeSymbol,
        pattern: &'a CompositePattern,
        site: PatternSite,
        parent: Option<&mut PropertyConstraints<'a>>,
    ) -> TypedPattern {
        let PatternForm::Recursive {
            ty,
            positional,
            properties,
            designation,
        } = &pattern.form
        else {
            unreachable!("expected a recursive pattern")
        };
        let mut result = if let Some(ty) = ty {
            let test = self.bind_type_pattern(subject, ty);
            let typed = self.typed_pattern_test(input, test);
            if &typed.narrowed == nullable_underlying(input).unwrap_or(input) {
                self.narrow_non_null(subject, input, pattern.span)
            } else {
                typed
            }
        } else {
            self.narrow_non_null(subject, input, pattern.span)
        };
        let mut root = PropertyConstraints::default();
        let constraints = if let Some(parent) = parent {
            parent.constrain_member(input, &mut result);
            parent
        } else {
            &mut root
        };
        let before = self.diagnostics().len();
        if let Some(clause) = positional
            && !result.narrowed.is_error()
        {
            let receiver = self.property_receiver(subject, input, &result.narrowed, clause.span);
            let allow_interface = ty.is_none()
                && properties.is_none()
                && matches!(designation, None | Some(PatternDesignation::Discard(_)));
            result = self.bind_positional_clause(
                receiver, clause, result, site.nested(), constraints, allow_interface,
            );
        }
        if let Some(properties) = properties
            && !properties.elements.is_empty()
            && !result.narrowed.is_error()
        {
            let receiver =
                self.property_receiver(subject, input, &result.narrowed, properties.span);
            result = self.property_subpatterns(
                receiver,
                &properties.elements,
                result,
                site.nested(),
                constraints,
            );
        }
        if self.errors_since(before) {
            // A failed lookup can leave just the receiver test. It cannot
            // tell us whether the rest of the pattern matches.
            result.coverage = Coverage::Nothing;
            result.values = None;
            result.known = None;
        }
        if let Some(PatternDesignation::Name(id)) = designation {
            return self.bind_property_designation(subject, input, result, id, site);
        }
        result
    }

    /// Match each subpattern against the corresponding tuple element or output.
    /// A name checks the position and never changes it (C# 8.0 proposal,
    /// Recursive Pattern Matching, Positional Pattern).
    fn bind_positional_clause<'a>(
        &mut self,
        receiver: BoundExpr,
        clause: &'a PatternClause<PatternElement>,
        mut result: TypedPattern,
        site: PatternSite,
        constraints: &mut PropertyConstraints<'a>,
        allow_interface: bool,
    ) -> TypedPattern {
        let fields = match &receiver.ty {
            TypeSymbol::Named(parts) if is_tuple_definition(parts) => alloc::vec![],
            ty => match tuple_elements(ty, self.language_version) {
                Some(fields) => fields,
                None => return self.bind_method_pattern(
                    receiver, clause, result, site, constraints, allow_interface,
                ),
            },
        };
        let names = self.tuple_names_of(&receiver);
        let wrong_arity = fields.len() != clause.elements.len();
        if wrong_arity {
            self.report(Diagnostic::new(
                DiagnosticKind::TuplePatternArity {
                    ty: if fields.len() < 2 {
                        self.short_type_display(&receiver.ty)
                    } else {
                        self.tuple_pattern_display(&fields, &names)
                    },
                    expected: fields.len(),
                    actual: clause.elements.len(),
                },
                clause.span,
            ));
        }
        for (index, element) in clause.elements.iter().enumerate() {
            let name = self.positional_name(element, false);
            if wrong_arity {
                continue;
            }
            if let Some(id) = name {
                if tuple_item_index(&id.text, self.language_version) != Some(index)
                    && names.get(index).and_then(|n| n.as_deref()) != Some(&*id.text)
                {
                    self.report(Diagnostic::new(
                        DiagnosticKind::TuplePatternName {
                            name: id.text.clone(),
                            position: index + 1,
                        },
                        id.span,
                    ));
                }
            }
            let at = pattern_location(&element.pattern);
            let value = self.tuple_element(receiver.clone(), index, at);
            let ty = value.ty.clone();
            let member = constraints.positions.entry(index).or_default();
            if let Some(child) = self.bind_saved_pattern(value, at, element, None, site, member) {
                result = result.require_member(child.at(Component::Tuple(index), ty));
            }
        }
        result
    }

    /// Keep the receiver and all outputs alive until the last subpattern.
    /// The call belongs on the successful path of the receiver test (C# 8.0
    /// proposal, Recursive Pattern Matching, Positional Pattern).
    fn bind_method_pattern<'a>(
        &mut self,
        receiver: BoundExpr,
        clause: &'a PatternClause<PatternElement>,
        mut result: TypedPattern,
        site: PatternSite,
        constraints: &mut PropertyConstraints<'a>,
        allow_interface: bool,
    ) -> TypedPattern {
        let holder: Box<str> = alloc::format!("<positional>{}", clause.span.start).into();
        self.declare_pattern_subject(&holder, &receiver);
        let mark = self.diagnostics().len();
        let Some((call, names)) = self.bind_deconstruct_call(
            &holder, &receiver.ty, clause.elements.len(), clause.span,
            crate::deconstruct::INFERRED_PATTERN_OUTPUT,
        ) else {
            if allow_interface
                && let Some(interface) = self.tuple_interface_type(&receiver.ty, mark)
            {
                self.truncate_diagnostics(mark);
                return self.bind_interface_pattern(
                    receiver, interface, clause, result, site, constraints,
                );
            }
            result.narrowed = TypeSymbol::Error;
            return result;
        };
        self.check_position_names(&call, &clause.elements);
        if self.deconstructs_by_reference(&call) {
            // The method can change the variable that the pattern tests, and the call below takes
            // the saved copy, so the pattern is refused by name.
            self.gate_feature(super::Feature::RefExtensionDeconstruct, clause.span);
        }
        let method = match &call.kind {
            BoundExprKind::Call { method: Some(method), .. } => Some(Rc::new(method.clone())),
            _ => None,
        };
        let (slot, store) = pattern_assignment(holder, receiver);
        let mut slots = alloc::vec![slot];
        let mut effects = alloc::vec![store];
        if !self.conditional_call_omitted(&call) {
            effects.push(call);
        }
        let mut outputs = TypedPattern {
            test: pattern_boolean(true),
            narrowed: result.narrowed.clone(),
            values: None,
            coverage: Coverage::Everything,
            known: Some(true),
        };
        for (index, (name, element)) in names.into_iter().zip(&clause.elements).enumerate() {
            let ty = self.lookup_local_type(&name);
            let subject = Expr::new(
                ExprKind::Name {
                    name: name.clone(),
                    verbatim: false,
                },
                pattern_location(&element.pattern),
            );
            let member = constraints.positions.entry(index).or_default();
            let mut child = self.bind_stored_pattern(&subject, &ty, element, site, member);
            if let Some(method) = &method {
                child = child.at(Component::Output(Rc::clone(method), index), ty.clone());
            } else {
                child.coverage = Coverage::Nothing;
            }
            slots.push(PatternSlot { name, ty });
            outputs = outputs.require_member(child);
        }
        outputs.test = lower_pattern_test(slots, effects, outputs.test, outputs.known);
        result.require_member(outputs)
    }

    /// Try the tuple interface only when lookup found no applicable method
    /// (C# 8.0 proposal, Recursive Pattern Matching, Positional Pattern).
    /// An ambiguous call or a selected method with an invalid signature
    /// must keep its diagnostic. The latter reports CS8129 on its own.
    fn tuple_interface_type(&self, input: &TypeSymbol, mark: usize) -> Option<TypeSymbol> {
        let mut unavailable = false;
        for diagnostic in &self.diagnostics()[mark..] {
            match diagnostic.kind {
                DiagnosticKind::MissingDeconstruct { .. } => {}
                DiagnosticKind::MemberNotFoundOnExpression { .. }
                | DiagnosticKind::Inaccessible { .. }
                | DiagnosticKind::StaticMemberViaInstance { .. }
                | DiagnosticKind::NonInvocableMember { .. }
                | DiagnosticKind::NoOverloadForArgumentCount { .. }
                | DiagnosticKind::MissingArgumentForParameter { .. }
                | DiagnosticKind::TypeArgumentsCannotBeInferred { .. }
                | DiagnosticKind::ArgumentModeRequired { .. }
                | DiagnosticKind::ArgumentModeForbidden { .. }
                // The extension methods of that name do not take the input.
                | DiagnosticKind::ExtensionReceiverMismatch { .. }
                | DiagnosticKind::TypeArgumentMustBeReferenceType { .. }
                | DiagnosticKind::TypeArgumentMustBeValueType { .. }
                | DiagnosticKind::TypeArgumentMustBeUnmanaged { .. }
                | DiagnosticKind::TypeArgumentNoConversionToConstraint { .. }
                | DiagnosticKind::TypeArgumentNeedsDefaultConstructor { .. } => unavailable = true,
                _ => return None,
            }
        }
        if !unavailable {
            return None;
        }
        let interface = TypeSymbol::Named(
            ["System", "Runtime", "CompilerServices", "ITuple"].map(Box::from).into(),
        );
        (self.names_a_known_type(&interface)
            && (is_system_object(input) || self.builtin_implicit_conversion(input, &interface)))
        .then_some(interface)
    }

    /// Test the interface and its length before indexing. Keep the
    /// interface as the narrowed type for the next pattern (C# 8.0 proposal,
    /// Recursive Pattern Matching, Positional Pattern, and C# 9.0 proposal,
    /// Pattern-matching changes for C# 9.0, Flowing type information from
    /// the left to the right of `and`).
    fn bind_interface_pattern<'a>(
        &mut self,
        receiver: BoundExpr,
        interface: TypeSymbol,
        clause: &'a PatternClause<PatternElement>,
        mut result: TypedPattern,
        site: PatternSite,
        constraints: &mut PropertyConstraints<'a>,
    ) -> TypedPattern {
        let receiver = if self.is_value_type(&receiver.ty) || self.is_bare_type_parameter(&receiver.ty) {
            self.convert(receiver, &TypeSymbol::Special(SpecialType::Object))
        } else {
            receiver
        };
        let tuple = self.narrow_pattern_input(receiver, &interface, clause.span);
        let length = self.member_access_at(tuple.value.clone(), "Length", clause.span, clause.span, None);
        let arity = pattern_binary(
            BinaryOperator::Equal,
            length,
            tuple_interface_number(clause.elements.len()),
        );
        let int = TypeSymbol::Special(SpecialType::Int32);
        let count = Coverage::Constant(int.clone(), integer_literal(clause.elements.len() as i64));
        result.coverage = result.coverage
            .and(Coverage::Type(interface.clone()))
            .and(count.on(Component::Member(interface.clone(), "Length".into()), int));
        result.narrowed = interface;
        result.test = pattern_binary(BinaryOperator::LogicalAnd, result.test, tuple.test);
        result.test = pattern_binary(BinaryOperator::LogicalAnd, result.test, arity);
        result.known = result.known.filter(|&value| !value);
        result.values = None;
        for (index, element) in clause.elements.iter().enumerate() {
            if let Some(id) = self.positional_name(element, false) {
                self.report(Diagnostic::new(DiagnosticKind::TupleInterfaceElementName, id.span));
            }
            let at = pattern_location(&element.pattern);
            let Some(value) = self.bind_indexer_call(
                tuple.value.clone(), "get_Item", alloc::vec![tuple_interface_number(index)], &Self::positional_indices(1), at,
            ) else {
                self.report(Diagnostic::new(
                    DiagnosticKind::CannotIndex { type_name: self.short_type_display(&tuple.value.ty) },
                    at,
                ));
                result.narrowed = TypeSymbol::Error;
                break;
            };
            let ty = value.ty.clone();
            let member = constraints.positions.entry(index).or_default();
            if let Some(child) = self.bind_saved_pattern(value, at, element, None, site, member) {
                result = result.require_member(child.at(Component::Index(index), ty));
            }
        }
        result
    }

    /// A position takes one identifier (C# 8.0 proposal, Recursive Pattern
    /// Matching, Positional Pattern). Check the name after lookup so a
    /// missing method reports its own error. For a selected method, also
    /// check the version at the colon (C# 10.0 proposal, Extended property
    /// patterns, Detailed design).
    fn positional_name<'a>(
        &mut self,
        element: &'a PatternElement,
        deconstruct: bool,
    ) -> Option<&'a Identifier> {
        let member = element.member.as_ref()?;
        if let [id] = &member.path[..] {
            return Some(id);
        }
        if deconstruct {
            self.gate_feature(super::Feature::ExtendedPropertyPatterns, member.colon);
        }
        self.report(Diagnostic::new(
            DiagnosticKind::PositionalIdentifierExpected,
            member.path[0].span,
        ));
        None
    }

    fn check_position_names(&mut self, call: &BoundExpr, elements: &[PatternElement]) {
        if !elements.iter().any(|e| e.member.is_some()) {
            return;
        }
        let BoundExprKind::Call { method: Some(method), .. } = &call.kind else {
            return;
        };
        let Some(declaration) = self.deconstruct_declaration(method) else {
            return;
        };
        // An extension method takes the value first, so its outputs start at its
        // second parameter. No other static method is chosen here.
        let receiver = usize::from(method.is_static);
        for (index, element) in elements.iter().enumerate() {
            if let Some(id) = self.positional_name(element, true)
                && let Some(parameter) = declaration.parameter_name(index + receiver)
                && parameter != &*id.text
            {
                self.report(Diagnostic::new(
                    DiagnosticKind::DeconstructPatternName {
                        name: id.text.clone(),
                        parameter: parameter.into(),
                    },
                    id.span,
                ));
            }
        }
    }

    fn tuple_pattern_display(
        &self,
        fields: &[&TypeSymbol],
        names: &[Option<Box<str>>],
    ) -> Box<str> {
        let mut text = alloc::string::String::from("(");
        for (index, ty) in fields.iter().enumerate() {
            if index > 0 {
                text.push_str(", ");
            }
            text.push_str(&self.short_type_display(ty));
            if let Some(Some(name)) = names.get(index) {
                text.push(' ');
                text.push_str(name);
            }
        }
        text.push(')');
        text.into()
    }

    fn property_receiver(
        &mut self,
        subject: &Expr,
        input: &TypeSymbol,
        narrowed: &TypeSymbol,
        at: Span,
    ) -> BoundExpr {
        if input == narrowed {
            self.bind_expression(subject)
        } else {
            self.conjunction_input(subject, narrowed, at)
        }
    }

    /// A member is read only after the receiver and earlier tests
    /// succeed. Each child tests its own value, so its range cannot
    /// describe the whole receiver (C# 8.0 proposal, Recursive Pattern
    /// Matching, Property Pattern).
    fn property_subpatterns<'a>(
        &mut self,
        receiver: BoundExpr,
        elements: &'a [PatternElement],
        mut result: TypedPattern,
        site: PatternSite,
        constraints: &mut PropertyConstraints<'a>,
    ) -> TypedPattern {
        for element in elements {
            let Some(member) = &element.member else {
                self.report(Diagnostic::new(
                    DiagnosticKind::MissingPropertyName,
                    pattern_location(&element.pattern),
                ));
                continue;
            };
            if member.path.len() > 1 {
                self.gate_feature(super::Feature::ExtendedPropertyPatterns, member.colon);
            }
            if let Some(child) =
                self.bind_property_child(receiver.clone(), element, 0, site, constraints)
            {
                result = result.require_member(child);
            }
        }
        result
    }

    fn property_member(
        &mut self,
        receiver: BoundExpr,
        id: &Identifier,
        access: Span,
    ) -> Option<BoundExpr> {
        let name = &id.text;
        let member = match self.lookup_member(&receiver.ty, name, None) {
            Ok(found) => found,
            Err(kind) => {
                self.report(member_lookup_diagnostic(kind, id.span, id.span));
                return None;
            }
        };
        let nested = if matches!(member, MemberResolution::NoSuchMember(_)) {
            self.nested_type_member(&receiver.ty, name, &[])
        } else {
            self.visible_nested_type_in_class(&receiver.ty, name)
        };
        if let Some(ty) = &nested {
            if !self.check_type_is_accessible(ty, id.span) {
                return None;
            }
            self.report(Diagnostic::new(
                DiagnosticKind::NestedTypeInPropertyPattern {
                    owner: self.short_type_display(&receiver.ty),
                    name: name.clone(),
                },
                id.span,
            ));
        } else if matches!(member, MemberResolution::MethodGroup) {
            if let Some(method) = self.methods_in_chain(&receiver.ty, name).first() {
                let owner = self.method_declaring_type(&receiver.ty, method);
                if !self.is_accessible(&owner, method.accessibility) {
                    self.report(Diagnostic::new(
                        DiagnosticKind::Inaccessible {
                            member: qualified_method(&owner, name, &method.parameters),
                        },
                        id.span,
                    ));
                    return None;
                }
            }
        } else if let Some((event, owner)) = self.event_declaration(&receiver.ty, name) {
            if !self.is_accessible(&owner, event.accessibility) {
                self.check_accessible(&owner, event.accessibility, name, id.span);
                return None;
            }
        } else {
            return self.read_pattern_field_or_property(receiver, id, member, access);
        }
        self.report(Diagnostic::new(
            DiagnosticKind::PropertyHasNoGetter {
                property: name.clone(),
            },
            id.span,
        ));
        None
    }

    fn read_pattern_field_or_property(
        &mut self,
        receiver: BoundExpr,
        id: &Identifier,
        member: MemberResolution,
        access: Span,
    ) -> Option<BoundExpr> {
        if matches!(
            member,
            MemberResolution::NoSuchMember(_) | MemberResolution::Unknown
        ) && !self.is_pattern_tuple_field(&receiver, &id.text)
        {
            self.report(Diagnostic::new(
                DiagnosticKind::MemberNotFound {
                    type_name: self.short_type_display(&receiver.ty),
                    member: id.text.clone(),
                },
                id.span,
            ));
            return None;
        }
        let before = self.diagnostics().len();
        let value = self.member_access_at(receiver, &id.text, id.span, id.span, None);
        if !self.errors_since(before) {
            self.check_property_read(&value, access);
        }
        (!value.ty.is_error() && !self.errors_since(before)).then_some(value)
    }

    fn is_pattern_tuple_field(&mut self, receiver: &BoundExpr, name: &str) -> bool {
        if !is_value_tuple(&receiver.ty) {
            return false;
        }
        if let Some(index) = tuple_item_index(name, self.language_version) {
            return tuple_elements(&receiver.ty, self.language_version)
                .is_some_and(|fields| index < fields.len());
        }
        self.tuple_names_of(receiver)
            .iter()
            .any(|n| n.as_deref() == Some(name))
    }

    /// Test each intermediate receiver before reading its next member.
    /// A nullable receiver supplies its underlying value to that lookup
    /// (C# 10.0 proposal, Extended property patterns, Detailed design).
    fn bind_property_child<'a>(
        &mut self,
        receiver: BoundExpr,
        element: &'a PatternElement,
        index: usize,
        site: PatternSite,
        constraints: &mut PropertyConstraints<'a>,
    ) -> Option<TypedPattern> {
        let path = &element.member.as_ref()?.path;
        let id = &path[index];
        let at = id.span;
        // A named tuple element and its Item field refer to the same
        // storage (ECMA-334 7th ed 8.3.11, Tuple types).
        let position = if is_value_tuple(&receiver.ty) {
            tuple_item_index(&id.text, self.language_version).or_else(|| {
                self.tuple_names_of(&receiver)
                    .iter()
                    .position(|n| n.as_deref() == Some(&*id.text))
            })
        } else {
            None
        };
        let value = self.property_member(receiver, id, path[0].span.cover(at))?;
        let (member, part) = if let Some(position) = position {
            (constraints.positions.entry(position).or_default(), Some(Component::Tuple(position)))
        } else {
            let owner = match &value.kind {
                BoundExprKind::PropertyAccess { declaring_type, .. } => Some(declaring_type),
                BoundExprKind::FieldAccess { field: Some(field), .. } => Some(&field.declaring_type),
                _ => None,
            };
            (
                constraints.members.entry(&id.text).or_default(),
                owner.map(|ty| Component::Member(ty.clone(), id.text.clone())),
            )
        };
        let ty = value.ty.clone();
        let next = (index + 1 < path.len()).then_some(index + 1);
        let mut child = self.bind_saved_pattern(value, at, element, next, site, member)?;
        if let Some(part) = part {
            return Some(child.at(part, ty));
        }
        child.coverage = Coverage::Nothing;
        Some(child)
    }

    fn bind_saved_pattern<'a>(
        &mut self,
        value: BoundExpr,
        at: Span,
        element: &'a PatternElement,
        next_index: Option<usize>,
        site: PatternSite,
        member: &mut PropertyConstraints<'a>,
    ) -> Option<TypedPattern> {
        let name: Box<str> = alloc::format!("<property>{}", at.start).into();
        self.declare_pattern_subject(&name, &value);
        let (slot, store) = pattern_assignment(name.clone(), value);
        let subject = Expr::new(
            ExprKind::Name {
                name,
                verbatim: false,
            },
            at,
        );
        let mut child = if let Some(index) = next_index {
            let mut step = self.narrow_non_null(&subject, &slot.ty, at);
            member.constrain_member(&slot.ty, &mut step);
            let next = self.property_receiver(&subject, &slot.ty, &step.narrowed, at);
            let test = self.bind_property_child(next, element, index, site, member)?;
            step.require_member(test)
        } else {
            self.bind_stored_pattern(&subject, &slot.ty, element, site, member)
        };
        child.test = lower_pattern_test(
            alloc::vec![slot],
            alloc::vec![store],
            child.test,
            child.known,
        );
        Some(child)
    }

    fn bind_stored_pattern<'a>(
        &mut self,
        subject: &Expr,
        ty: &TypeSymbol,
        element: &'a PatternElement,
        site: PatternSite,
        member: &mut PropertyConstraints<'a>,
    ) -> TypedPattern {
        if let Pattern::Composite(p) = &element.pattern
            && matches!(p.form, PatternForm::Recursive { ty: None, .. })
        {
            return self.bind_property_clause(subject, ty, p, site, Some(member));
        }
        let mut leaf = self.bind_pattern_child(subject, ty, &element.pattern, site);
        member.constrain_member(ty, &mut leaf);
        leaf
    }

    /// An empty property pattern accepts every non-null input (C# 8.0
    /// proposal, Recursive Pattern Matching, Property Pattern). Keep a
    /// value in its original storage when the test cannot fail.
    fn narrow_non_null(&mut self, subject: &Expr, input: &TypeSymbol, at: Span) -> TypedPattern {
        let present = self.satisfies_value_type_constraint(input);
        let test = if present {
            pattern_boolean(true)
        } else {
            let mut value = self.bind_expression(subject);
            if self.is_bare_type_parameter(input) {
                value = self.convert(value, &TypeSymbol::Special(SpecialType::Object));
            }
            BoundExpr {
                kind: BoundExprKind::Unary {
                    operator: UnaryOperator::Not,
                    operand: Box::new(self.bind_null_pattern(value, at)),
                    checked: false,
                },
                ty: TypeSymbol::Special(SpecialType::Boolean),
            }
        };
        TypedPattern {
            test,
            narrowed: nullable_underlying(input).unwrap_or(input).clone(),
            values: Some(PatternValues::null().complement()),
            coverage: Coverage::Present,
            known: present.then_some(true),
        }
    }

    fn bind_property_designation(
        &mut self,
        subject: &Expr,
        input: &TypeSymbol,
        mut result: TypedPattern,
        id: &Identifier,
        site: PatternSite,
    ) -> TypedPattern {
        if site == PatternSite::Forbidden {
            self.report(Diagnostic::new(DiagnosticKind::InvalidPatternVariable, id.span));
        }
        self.declare_expression_variable(&id.text, result.narrowed.clone(), id.span);
        if result.narrowed.is_error() {
            return result;
        }
        let value = self.property_receiver(subject, input, &result.narrowed, id.span);
        if is_value_tuple(&value.ty) {
            let names = self.tuple_names_of(&value);
            self.record_local_tuple_names(&id.text, names);
        }
        // Unbox the receiver and assign the variable only after the
        // whole pattern succeeds (C# 8.0 proposal, Recursive Pattern
        // Matching, Property Pattern).
        result.test = pattern_binary(
            BinaryOperator::LogicalAnd,
            result.test,
            store_pattern_variable(id.text.clone(), value),
        );
        result
    }
}
