//! Moves the types used by an iterator body into the scope of the
//! generated class (ECMA-334 4th ed 25.1.11, Nested types in generic
//! classes, and 26.2, Enumerator objects).

use super::*;
use lamella_binder::bound::OmittedCall;
use lamella_binder::{
    BoundInitializer, BoundInitializerTarget, BoundMemberInitializerValue, BoundSwitchLabel,
    TypeParameterOwner, TypeParameterSymbol,
};

/// The declaring type already includes the parameters of all its
/// enclosing types. Append the method parameters once, in signature
/// order. Match parameters by declaration and position so that two
/// parameters named T keep separate slots.
pub(super) struct IteratorParameters {
    source: Vec<TypeParameterSymbol>,
    target: Vec<TypeParameterSymbol>,
}

impl IteratorParameters {
    pub(super) fn iterator_parameters(
        binder: &Binder,
        enclosing: &TypeSymbol,
        name: &str,
        method: &[Box<str>],
    ) -> Result<Self, crate::EmitError> {
        let mut source = binder
            .model()
            .get_by_symbol(enclosing)
            .map(|info| info.type_parameters.clone())
            .unwrap_or_default();
        for parameter in method {
            let ty = TypeSymbol::Named([parameter.clone()].into());
            let TypeSymbol::Parameter(slot) = binder.canonicalize(&ty) else {
                return Err(crate::EmitError::Unsupported(
                    "an iterator method parameter outside its scope",
                ));
            };
            source.push(*slot);
        }
        let owner = TypeParameterOwner::SourceType(format!("{enclosing}.{name}").into());
        let target = owner.parameters(0, source.iter().map(|slot| &*slot.name));
        Ok(Self { source, target })
    }

    pub(super) fn iterator_instantiation(
        &self,
        enclosing: &TypeSymbol,
        name: &str,
    ) -> Result<TypeSymbol, crate::EmitError> {
        if self.source.is_empty() {
            return Ok(TypeSymbol::Named([name.into()].into()));
        }
        let TypeSymbol::Named(parts) = enclosing else {
            return Err(crate::EmitError::Unsupported(
                "an iterator without a declaring type name",
            ));
        };
        let mut definition = parts.to_vec();
        definition.push(lamella_binder::unmangled_type_name(name));
        Ok(TypeSymbol::Instantiation {
            definition: definition.into(),
            arguments: self
                .source
                .iter()
                .map(TypeParameterSymbol::as_type)
                .collect(),
        })
    }

    pub(super) fn iterator_constraints(&self, constraints: &mut [TypeParameterConstraints]) {
        for constraint in constraints {
            self.iterator_types(&mut constraint.types);
        }
    }

    /// The constructor is called on the class constructed in the source
    /// method. Its open signature uses the class's own parameter slots.
    pub(super) fn iterator_stub(
        &self,
        creation: &TypeSymbol,
        arguments: Vec<BoundExpr>,
        span: Span,
    ) -> BoundStmt {
        let mut value = construct(creation, arguments);
        if let E::ObjectCreation {
            constructor: Some(ctor),
            ..
        } = &mut value.kind
            && let Some(open) = &mut ctor.declaring_instantiation
        {
            self.iterator_types(&mut open.parameters);
            open.type_parameters.clone_from(&self.target);
        }
        return_value(value, span)
    }

    pub(super) fn iterator_type(&self, ty: &mut TypeSymbol) {
        match ty {
            TypeSymbol::Parameter(parameter) => {
                if let Some(index) = self.source.iter().position(|p| p == parameter.as_ref()) {
                    parameter.as_mut().clone_from(&self.target[index]);
                }
            }
            TypeSymbol::Instantiation { arguments, .. } => self.iterator_types(arguments),
            TypeSymbol::Array { element, .. }
            | TypeSymbol::Pointer(element)
            | TypeSymbol::ByRef(element) => self.iterator_type(element),
            TypeSymbol::Named(_) | TypeSymbol::Special(_) | TypeSymbol::Error => {}
        }
    }

    fn iterator_types(&self, types: &mut [TypeSymbol]) {
        for ty in types {
            self.iterator_type(ty);
        }
    }

    fn iterator_field(&self, field: &mut FieldReference) {
        self.iterator_type(&mut field.declaring_type);
        self.iterator_type(&mut field.ty);
    }

    /// The call site's type arguments belong to the iterator. The open
    /// signatures in both instantiations belong to the called member.
    /// Even a recursive call needs its original method signature.
    fn iterator_member(&self, method: &mut MethodReference) {
        self.iterator_type(&mut method.declaring_type);
        self.iterator_type(&mut method.return_type);
        self.iterator_types(&mut method.parameters);
        if let Some(site) = &mut method.instantiation {
            self.iterator_types(&mut site.arguments);
        }
    }

    fn iterator_initializer(&self, initializer: &mut BoundInitializer) {
        match initializer {
            BoundInitializer::Collection(elements) => {
                for element in elements {
                    self.iterator_expressions(&mut element.arguments);
                    if let Some(add) = &mut element.add {
                        self.iterator_member(add);
                    }
                }
            }
            BoundInitializer::Object(members) => {
                for member in members {
                    match &mut member.target {
                        BoundInitializerTarget::Field(field) => self.iterator_field(field),
                        BoundInitializerTarget::Property {
                            setter_declaring_type,
                            ty,
                            ..
                        } => {
                            self.iterator_type(setter_declaring_type);
                            self.iterator_type(ty);
                        }
                        BoundInitializerTarget::Unresolved => {}
                    }
                    match &mut member.value {
                        BoundMemberInitializerValue::Expression(expr) => {
                            self.iterator_expression(expr)
                        }
                        BoundMemberInitializerValue::Nested(inner) => {
                            self.iterator_initializer(inner)
                        }
                    }
                }
            }
        }
    }

    fn iterator_expressions(&self, expressions: &mut [BoundExpr]) {
        for expression in expressions {
            self.iterator_expression(expression);
        }
    }

    fn iterator_expression(&self, expr: &mut BoundExpr) {
        self.iterator_type(&mut expr.ty);
        match &mut expr.kind {
            E::TypeReference(ty) | E::TypeOf(ty) | E::SizeOf(ty) | E::DefaultValue(ty) => {
                self.iterator_type(ty);
            }
            E::FieldAccess {
                receiver, field, ..
            } => {
                self.iterator_expression(receiver);
                if let Some(field) = field {
                    self.iterator_field(field);
                }
            }
            E::PropertyAccess {
                receiver,
                declaring_type,
                setter_declaring_type,
                ..
            } => {
                self.iterator_expression(receiver);
                self.iterator_type(declaring_type);
                self.iterator_type(setter_declaring_type);
            }
            E::Call {
                callee,
                arguments,
                method,
            } => {
                self.iterator_expression(callee);
                self.iterator_expressions(arguments);
                if let Some(method) = method {
                    self.iterator_member(method);
                }
            }
            E::ObjectCreation {
                arguments,
                constructor,
                initializer,
            } => {
                self.iterator_expressions(arguments);
                if let Some(ctor) = constructor {
                    self.iterator_member(ctor);
                }
                if let Some(initializer) = initializer {
                    self.iterator_initializer(initializer);
                }
            }
            E::Initialize {
                target,
                initializer,
            } => {
                self.iterator_expression(target);
                self.iterator_initializer(initializer);
            }
            E::DelegateCreation {
                delegate_type,
                target,
                receiver,
                ..
            } => {
                self.iterator_type(delegate_type);
                self.iterator_member(target);
                if let Some(receiver) = receiver {
                    self.iterator_expression(receiver);
                }
            }
            E::CachedDelegate {
                cache,
                singleton,
                target,
                delegate_type,
            } => {
                self.iterator_field(cache);
                self.iterator_field(singleton);
                self.iterator_member(target);
                self.iterator_type(delegate_type);
            }
            E::Sequence { spilled, value } => {
                self.iterator_expressions(spilled);
                self.iterator_expression(value);
            }
            E::ElementAccess { receiver, indices } => {
                self.iterator_expression(receiver);
                self.iterator_expressions(indices);
            }
            E::IndexerAccess {
                receiver,
                indices,
                setter,
            } => {
                self.iterator_expression(receiver);
                self.iterator_expressions(indices);
                self.iterator_member(setter);
            }
            E::ArrayCreation { lengths, elements } => {
                self.iterator_expressions(lengths);
                self.iterator_expressions(elements);
            }
            E::TypeTest {
                operand, target, ..
            }
            | E::RefValue {
                reference: operand,
                target,
            } => {
                self.iterator_expression(operand);
                self.iterator_type(target);
            }
            E::Postfix { operand, step, .. } => {
                self.iterator_expression(operand);
                if let Some(step) = step {
                    self.iterator_member(&mut step.operator);
                    if let Some(conversion) = &mut step.result_conversion {
                        self.iterator_member(conversion);
                    }
                }
            }
            E::Binary { left, right, .. }
            | E::NullCoalescing { left, right }
            | E::Assignment {
                target: left,
                value: right,
                ..
            } => {
                self.iterator_expression(left);
                self.iterator_expression(right);
            }
            E::Conditional {
                condition,
                when_true,
                when_false,
            } => {
                self.iterator_expression(condition);
                self.iterator_expression(when_true);
                self.iterator_expression(when_false);
            }
            E::SwitchExpression {
                governing,
                arms,
                fallback,
                ..
            } => {
                self.iterator_expression(governing);
                for arm in arms {
                    for expr in arm.test.iter_mut().chain(&mut arm.guard) {
                        self.iterator_expression(expr);
                    }
                    self.iterator_expression(&mut arm.value);
                }
                if let Some(expr) = fallback {
                    self.iterator_expression(expr);
                }
            }
            E::StackAlloc {
                element,
                count,
                span_constructor,
                initializer,
            } => {
                self.iterator_type(element);
                self.iterator_expression(count);
                if let Some(ctor) = span_constructor {
                    self.iterator_member(ctor);
                }
                self.iterator_expressions(initializer);
            }
            E::ArgListLiteral(arguments) => self.iterator_expressions(arguments),
            E::OmittedCall(OmittedCall::NullTests(stmt)) => self.iterator_statement(stmt),
            E::OmittedCall(OmittedCall::Direct(Some(operand)) | OmittedCall::Guarded(operand))
            | E::Ref { operand, .. }
            | E::BaseOf(operand)
            | E::MethodGroup {
                receiver: operand, ..
            }
            | E::Unary { operand, .. }
            | E::Cast { operand, .. }
            | E::Conversion { operand, .. }
            | E::Throw(operand)
            | E::MakeRef(operand)
            | E::RefType(operand)
            | E::Dereference { operand }
            | E::AddressOf { operand }
            | E::Checked(operand)
            | E::Unchecked(operand) => self.iterator_expression(operand),
            E::PatternTest(test) => {
                for slot in &mut test.slots {
                    self.iterator_type(&mut slot.ty);
                }
                self.iterator_expressions(&mut test.effects);
                self.iterator_expression(&mut test.predicate);
            }
            E::Literal(_)
            | E::OmittedCall(OmittedCall::Direct(None))
            | E::Temp(_)
            | E::Local(_)
            | E::This
            | E::Base
            | E::NamespaceReference(_)
            | E::ArgListValue
            | E::Error => {}
            E::Lambda { .. } | E::Await { .. } => {
                unreachable!("unlowered nested function or await")
            }
        }
    }

    fn iterator_statements(&self, statements: &mut [BoundStmt]) {
        for statement in statements {
            self.iterator_statement(statement);
        }
    }

    pub(super) fn iterator_statement(&self, statement: &mut BoundStmt) {
        match &mut statement.kind {
            S::Block(statements) => self.iterator_statements(statements),
            S::Local { ty, declarators } => {
                self.iterator_type(ty);
                for local in declarators {
                    if let Some(expr) = &mut local.initializer {
                        self.iterator_expression(expr);
                    }
                }
            }
            S::Expression(expr)
            | S::Return(Some(expr))
            | S::Yield(Some(expr), _)
            | S::Throw(Some(expr)) => self.iterator_expression(expr),
            S::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.iterator_expression(condition);
                self.iterator_statement(then_branch);
                if let Some(other) = else_branch {
                    self.iterator_statement(other);
                }
            }
            S::While { condition, body }
            | S::DoWhile { body, condition }
            | S::Lock {
                expression: condition,
                body,
            } => {
                self.iterator_expression(condition);
                self.iterator_statement(body);
            }
            S::For {
                initializer,
                condition,
                iterators,
                body,
            } => {
                self.iterator_statements(initializer);
                if let Some(test) = condition {
                    self.iterator_expression(test);
                }
                self.iterator_statements(iterators);
                self.iterator_statement(body);
            }
            S::ForEach {
                element_type,
                collection,
                element_conversion,
                body,
                ..
            } => {
                self.iterator_type(element_type);
                self.iterator_expression(collection);
                if let Some(expr) = element_conversion {
                    self.iterator_expression(expr);
                }
                self.iterator_statement(body);
            }
            S::Switch {
                expression,
                sections,
                ..
            } => {
                self.iterator_expression(expression);
                for section in sections {
                    for label in &mut section.labels {
                        if let BoundSwitchLabel::Pattern { test, guard, .. } = label {
                            for expr in test.iter_mut().chain(guard) {
                                self.iterator_expression(expr);
                            }
                        }
                    }
                    self.iterator_statements(&mut section.statements);
                }
            }
            S::Try {
                body,
                catches,
                finally,
            } => {
                self.iterator_statement(body);
                for catch in catches {
                    if let Some(ty) = &mut catch.exception_type {
                        self.iterator_type(ty);
                    }
                    if let Some(expr) = &mut catch.filter {
                        self.iterator_expression(expr);
                    }
                    self.iterator_statement(&mut catch.body);
                }
                if let Some(inner) = finally {
                    self.iterator_statement(inner);
                }
            }
            S::Using { resource, body } => {
                self.iterator_statements(resource);
                self.iterator_statement(body);
            }
            S::Fixed {
                element,
                init,
                body,
                ..
            } => {
                self.iterator_type(element);
                self.iterator_expression(init);
                self.iterator_statement(body);
            }
            S::Checked(body) | S::Unchecked(body) | S::Labeled { body, .. } => {
                self.iterator_statement(body);
            }
            S::Empty
            | S::Return(None)
            | S::Yield(None, _)
            | S::Throw(None)
            | S::Break
            | S::Continue
            | S::Goto(_)
            | S::GotoSwitch(_)
            | S::Error => {}
            S::LocalFunction(_) => unreachable!("unlowered local function"),
        }
    }
}
