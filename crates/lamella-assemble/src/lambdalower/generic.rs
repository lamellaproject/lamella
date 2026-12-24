//! Carry the type arguments of a source method into its display classes and
//! the state machines of its async lambdas.

use super::{DisplayClass, DisplayField, LambdaHome, LambdaLowering, closure_symbol, display_class_symbol};
use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;
use lamella_binder::statement::BoundSwitchLabel;
use lamella_binder::symbols::TypeParameterConstraints;
use lamella_binder::{
    BoundExpr, BoundExprKind, BoundInitializer, BoundInitializerTarget, BoundMemberInitializerValue,
    BoundStmt, BoundStmtKind, FieldInstantiation, FieldReference, MethodReference, TypeInstantiation,
    TypeParameterOwner, TypeParameterSymbol, TypeSymbol,
};

#[derive(Clone, Debug)]
pub(crate) struct ClosureParameters {
    pub(crate) slots: Vec<TypeParameterSymbol>,
    pub(crate) constraints: Vec<TypeParameterConstraints>,
    pub(crate) singleton: bool,
}

/// The lowerer uses a simple name before it knows the type arguments.
/// Each reference to that name needs the arguments of the current body.
/// The signature of a member reference uses the declaring type's slots.
struct GeneratedType {
    original: TypeSymbol,
    definition: TypeSymbol,
    slots: Vec<TypeParameterSymbol>,
}

impl GeneratedType {
    fn new(original: TypeSymbol, name: TypeSymbol, source: &[TypeParameterSymbol]) -> Self {
        let TypeSymbol::Named(path) = &name else { unreachable!() };
        let definition = lamella_binder::definition_symbol(path, source.len());
        let owner = TypeParameterOwner::SourceType(format!("{definition}").into());
        let slots = owner.parameters(0, source.iter().map(|p| &*p.name));
        Self { original, definition, slots }
    }

    fn parameters(
        &self,
        source: &[TypeParameterSymbol],
        constraints: &[TypeParameterConstraints],
        singleton: bool,
    ) -> ClosureParameters {
        let arguments: Vec<_> = self.slots.iter().map(TypeParameterSymbol::as_type).collect();
        ClosureParameters {
            slots: self.slots.clone(),
            constraints: constraints.iter().map(|c| c.substituted(source, &arguments)).collect(),
            singleton,
        }
    }
}

pub(crate) fn constructed(definition: &TypeSymbol, slots: &[TypeParameterSymbol]) -> TypeSymbol {
    let TypeSymbol::Named(parts) = definition else { unreachable!() };
    let mut name = parts.clone();
    let last = name.last_mut().unwrap();
    *last = lamella_binder::unmangled_type_name(last);
    TypeSymbol::Instantiation {
        definition: name,
        arguments: slots.iter().map(TypeParameterSymbol::as_type).collect(),
    }
}

/// Follow the CLS order for a nested type by redeclaring the enclosing
/// type's parameters first (ECMA-335 3rd ed I.10.7.1, Nested type parameter
/// re-declaration). Append the method's type parameters even when a name
/// matches one of the enclosing type's parameters.
pub(crate) fn prepare(
    lowering: &mut LambdaLowering,
    chain: Option<&mut crate::method::ConstructorPrologue>,
    enclosing: &TypeSymbol,
    ordinal: usize,
    info: Option<&lamella_binder::symbols::TypeInfo>,
    method: &[TypeParameterSymbol],
    method_constraints: &[TypeParameterConstraints],
) {
    let mut source = info.map_or_else(Vec::new, |info| info.type_parameters.clone());
    let mut constraints = info.map_or_else(Vec::new, |info| info.type_parameter_constraints.clone());
    constraints.resize_with(source.len(), TypeParameterConstraints::default);
    let receiver = if source.is_empty() { enclosing.clone() } else { constructed(enclosing, &source) };
    source.extend_from_slice(method);
    constraints.extend_from_slice(method_constraints);

    let mut classes: Vec<_> = lowering.displays.iter().map(|display| {
        GeneratedType::new(display.symbol.clone(), display.symbol.clone(), &source)
    }).collect();
    let singleton = classes.len();
    if lowering.sites.iter().any(|site| site.home == LambdaHome::ClosureType) {
        // A cache belongs to one closed method. Two methods on the same
        // enclosing type can have different arguments and constraints.
        let name = display_class_symbol(enclosing, ordinal, singleton);
        classes.push(GeneratedType::new(closure_symbol(enclosing), name.clone(), &source));
        lowering.displays.push(DisplayClass {
            symbol: name,
            fields: Vec::new(),
            is_struct: false,
            suffix: singleton,
            this_env: None,
            generic: None,
        });
    }

    let factory = Rewrite {
        source: &source,
        actual: &source,
        classes: &classes,
        receiver: Some((enclosing, &receiver)),
    };
    factory.remap_statement(&mut lowering.body);
    if let Some(chain) = chain {
        factory.expressions(&mut chain.spilled);
        factory.expressions(&mut chain.arguments);
    }
    for (display, class) in lowering.displays.iter_mut().zip(&classes) {
        let view = Rewrite { actual: &class.slots, ..factory };
        display.symbol = class.definition.clone();
        display.generic = Some(class.parameters(&source, &constraints, display.suffix == singleton));
        for field in &mut display.fields {
            if matches!(field, DisplayField::This) {
                *field = DisplayField::Named(super::THIS_FIELD.into(), receiver.clone());
            }
            if let DisplayField::Named(_, ty) = field {
                view.remap_type(ty);
            }
        }
    }
    for site in &mut lowering.sites {
        if site.home == LambdaHome::ClosureType {
            site.home = LambdaHome::DisplayClass;
            site.display = Some(singleton);
        }
        let Some(home) = site.display else { continue };
        let view = Rewrite { actual: &classes[home].slots, ..factory };
        view.remap_type(&mut site.return_type);
        view.remap_type(&mut site.delegate_type);
        for (_, ty) in &mut site.parameters {
            view.remap_type(ty);
        }
        view.remap_statement(&mut site.body);
    }
}

pub(crate) fn prepare_machine(
    machine: &mut crate::awaitlower::AsyncLowering,
    display: &TypeSymbol,
    parameters: &ClosureParameters,
) -> ClosureParameters {
    let TypeSymbol::Named(path) = display else { unreachable!() };
    let mut name = path.to_vec();
    name.push(machine.machine_name.clone());
    let class = GeneratedType::new(
        machine.machine_symbol.clone(),
        TypeSymbol::Named(name.into()),
        &parameters.slots,
    );
    let stub = Rewrite {
        source: &parameters.slots,
        actual: &parameters.slots,
        classes: core::slice::from_ref(&class),
        receiver: None,
    };
    let body = Rewrite { actual: &class.slots, ..stub };
    machine.machine_symbol = class.definition.clone();
    for (_, ty) in &mut machine.fields {
        body.remap_type(ty);
    }
    stub.remap_statement(&mut machine.stub_body);
    body.remap_statement(&mut machine.move_next_body);
    class.parameters(&parameters.slots, &parameters.constraints, false)
}

#[derive(Clone, Copy)]
struct Rewrite<'a> {
    source: &'a [TypeParameterSymbol],
    actual: &'a [TypeParameterSymbol],
    classes: &'a [GeneratedType],
    receiver: Option<(&'a TypeSymbol, &'a TypeSymbol)>,
}

impl Rewrite<'_> {
    fn remap_type(&self, ty: &mut TypeSymbol) {
        match ty {
            TypeSymbol::Parameter(p) => {
                if let Some(index) = self.source.iter().position(|slot| slot == &**p) {
                    **p = self.actual[index].clone();
                }
            }
            TypeSymbol::Named(_) => {
                if let Some(class) = self.classes.iter().find(|c| c.original == *ty) {
                    *ty = constructed(&class.definition, self.actual);
                } else if let Some((definition, instance)) = self.receiver
                    && definition == ty
                {
                    *ty = instance.clone();
                    if let TypeSymbol::Instantiation { arguments, .. } = ty {
                        self.remap_types(arguments);
                    }
                }
            }
            TypeSymbol::Instantiation { arguments, .. } => self.remap_types(arguments),
            TypeSymbol::Array { element, .. } | TypeSymbol::Pointer(element)
            | TypeSymbol::ByRef(element) => self.remap_type(element),
            TypeSymbol::Special(_) | TypeSymbol::Error => {}
        }
    }

    fn remap_types(&self, types: &mut [TypeSymbol]) {
        for ty in types {
            self.remap_type(ty);
        }
    }

    fn remap_field(&self, field: &mut FieldReference) {
        if let Some(class) = self.classes.iter().find(|c| c.original == field.declaring_type) {
            let mut ty = field.ty.clone();
            Rewrite { actual: &class.slots, ..*self }.remap_type(&mut ty);
            field.declaring_instantiation = Some(Box::new(FieldInstantiation {
                type_parameters: class.slots.clone(),
                ty,
            }));
        }
        self.remap_type(&mut field.declaring_type);
        self.remap_type(&mut field.ty);
    }

    fn remap_method(&self, method: &mut MethodReference) {
        if let Some(class) = self.classes.iter().find(|c| c.original == method.declaring_type) {
            let open = Rewrite { actual: &class.slots, ..*self };
            let mut parameters = method.parameters.clone();
            open.remap_types(&mut parameters);
            let mut return_type = method.return_type.clone();
            open.remap_type(&mut return_type);
            method.declaring_instantiation = Some(Box::new(TypeInstantiation {
                type_parameters: class.slots.clone(),
                parameters,
                return_type,
                return_required_modifiers: Vec::new(),
            }));
        }
        self.remap_type(&mut method.declaring_type);
        self.remap_types(&mut method.parameters);
        self.remap_type(&mut method.return_type);
        // A call to another generic method carries both its type arguments
        // and the original signature. Only the arguments belong to this body.
        if let Some(instantiation) = &mut method.instantiation {
            self.remap_types(&mut instantiation.arguments);
        }
    }

    fn remap_initializer(&self, initializer: &mut BoundInitializer) {
        match initializer {
            BoundInitializer::Collection(elements) => {
                for element in elements {
                    self.expressions(&mut element.arguments);
                    if let Some(add) = &mut element.add {
                        self.remap_method(add);
                    }
                }
            }
            BoundInitializer::Object(members) => {
                for member in members {
                    match &mut member.target {
                        BoundInitializerTarget::Field(field) => self.remap_field(field),
                        BoundInitializerTarget::Property { setter_declaring_type, ty, .. } => {
                            self.remap_type(setter_declaring_type);
                            self.remap_type(ty);
                        }
                        BoundInitializerTarget::Unresolved => {}
                    }
                    match &mut member.value {
                        BoundMemberInitializerValue::Expression(expr) => self.remap_expression(expr),
                        BoundMemberInitializerValue::Nested(child) => self.remap_initializer(child),
                    }
                }
            }
        }
    }

    fn expressions(&self, expressions: &mut [BoundExpr]) {
        for expr in expressions {
            self.remap_expression(expr);
        }
    }

    fn remap_expression(&self, expr: &mut BoundExpr) {
        use BoundExprKind as E;
        use lamella_binder::bound::OmittedCall;
        self.remap_type(&mut expr.ty);
        match &mut expr.kind {
            E::Literal(_) | E::Temp(_) | E::Local(_) | E::This | E::Base
            | E::NamespaceReference(_) | E::ArgListValue | E::Error | E::Lambda { .. }
            | E::OmittedCall(OmittedCall::Direct(_)) => {}
            // An omitted conditional access still reserves the locals that
            // its arguments declare. Their signatures belong to this body.
            E::OmittedCall(OmittedCall::Guarded(call)) => self.remap_expression(call),
            E::OmittedCall(OmittedCall::NullTests(tests)) => self.remap_statement(tests),
            E::Sequence { spilled, value } => {
                self.expressions(spilled);
                self.remap_expression(value);
            }
            E::CachedDelegate { cache, singleton, target, delegate_type } => {
                self.remap_field(cache);
                self.remap_field(singleton);
                self.remap_method(target);
                self.remap_type(delegate_type);
            }
            E::Ref { operand, .. } | E::BaseOf(operand) | E::MethodGroup { receiver: operand, .. }
            | E::Unary { operand, .. } | E::Cast { operand, .. } | E::Conversion { operand, .. }
            | E::Throw(operand) | E::MakeRef(operand) | E::RefType(operand)
            | E::Dereference { operand } | E::AddressOf { operand }
            | E::Checked(operand) | E::Unchecked(operand) => self.remap_expression(operand),
            E::TypeReference(ty) | E::TypeOf(ty) | E::SizeOf(ty) | E::DefaultValue(ty) => self.remap_type(ty),
            E::FieldAccess { receiver, field, .. } => {
                self.remap_expression(receiver);
                if let Some(field) = field {
                    self.remap_field(field);
                }
            }
            E::PropertyAccess { receiver, declaring_type, setter_declaring_type, .. } => {
                self.remap_expression(receiver);
                self.remap_type(declaring_type);
                self.remap_type(setter_declaring_type);
            }
            E::Call { callee, arguments, method } => {
                self.remap_expression(callee);
                self.expressions(arguments);
                if let Some(method) = method {
                    self.remap_method(method);
                }
            }
            E::ElementAccess { receiver, indices } => {
                self.remap_expression(receiver);
                self.expressions(indices);
            }
            E::IndexerAccess { receiver, indices, setter } => {
                self.remap_expression(receiver);
                self.expressions(indices);
                self.remap_method(setter);
            }
            E::ArrayCreation { lengths, elements } => {
                self.expressions(lengths);
                self.expressions(elements);
            }
            E::ObjectCreation { arguments, constructor, initializer } => {
                self.expressions(arguments);
                if let Some(ctor) = constructor {
                    self.remap_method(ctor);
                }
                if let Some(init) = initializer {
                    self.remap_initializer(init);
                }
            }
            E::Initialize { target, initializer } => {
                self.remap_expression(target);
                self.remap_initializer(initializer);
            }
            E::DelegateCreation { delegate_type, target, receiver, .. } => {
                self.remap_type(delegate_type);
                self.remap_method(target);
                if let Some(receiver) = receiver {
                    self.remap_expression(receiver);
                }
            }
            E::Binary { left, right, .. } | E::Assignment { target: left, value: right, .. }
            | E::NullCoalescing { left, right } => {
                self.remap_expression(left);
                self.remap_expression(right);
            }
            E::Await { operand, get_awaiter, is_completed, on_completed, get_result } => {
                self.remap_expression(operand);
                for method in [get_awaiter, is_completed, on_completed, get_result] {
                    self.remap_method(method);
                }
            }
            E::Postfix { operand, step, .. } => {
                self.remap_expression(operand);
                if let Some(step) = step {
                    self.remap_method(&mut step.operator);
                    if let Some(conversion) = &mut step.result_conversion {
                        self.remap_method(conversion);
                    }
                }
            }
            E::TypeTest { operand, target, .. } | E::RefValue { reference: operand, target } => {
                self.remap_expression(operand);
                self.remap_type(target);
            }
            E::PatternTest(test) => {
                for slot in &mut test.slots {
                    self.remap_type(&mut slot.ty);
                }
                self.expressions(&mut test.effects);
                self.remap_expression(&mut test.predicate);
            }
            E::Conditional { condition, when_true, when_false } => {
                self.remap_expression(condition);
                self.remap_expression(when_true);
                self.remap_expression(when_false);
            }
            E::SwitchExpression { governing, arms, fallback, .. } => {
                self.remap_expression(governing);
                for arm in arms {
                    for expr in arm.test.iter_mut().chain(&mut arm.guard) {
                        self.remap_expression(expr);
                    }
                    self.remap_expression(&mut arm.value);
                }
                if let Some(value) = fallback {
                    self.remap_expression(value);
                }
            }
            E::ArgListLiteral(values) => self.expressions(values),
            E::StackAlloc { element, count, span_constructor, initializer } => {
                self.remap_type(element);
                self.remap_expression(count);
                if let Some(ctor) = span_constructor {
                    self.remap_method(ctor);
                }
                self.expressions(initializer);
            }
        }
    }

    fn remap_statement(&self, statement: &mut BoundStmt) {
        use BoundStmtKind as S;
        match &mut statement.kind {
            S::Block(statements) => {
                for stmt in statements {
                    self.remap_statement(stmt);
                }
            }
            S::Local { ty, declarators } => {
                self.remap_type(ty);
                for expr in declarators.iter_mut().filter_map(|d| d.initializer.as_mut()) {
                    self.remap_expression(expr);
                }
            }
            S::Expression(expr) | S::Return(Some(expr)) | S::Yield(Some(expr), _) | S::Throw(Some(expr)) => {
                self.remap_expression(expr)
            }
            S::If { condition, then_branch, else_branch } => {
                self.remap_expression(condition);
                self.remap_statement(then_branch);
                if let Some(branch) = else_branch {
                    self.remap_statement(branch);
                }
            }
            S::While { condition, body } | S::DoWhile { condition, body }
            | S::Lock { expression: condition, body } => {
                self.remap_expression(condition);
                self.remap_statement(body);
            }
            S::For { initializer, condition, iterators, body } => {
                for stmt in initializer.iter_mut().chain(iterators) {
                    self.remap_statement(stmt);
                }
                if let Some(test) = condition {
                    self.remap_expression(test);
                }
                self.remap_statement(body);
            }
            S::ForEach { element_type, collection, element_conversion, body, .. } => {
                self.remap_type(element_type);
                self.remap_expression(collection);
                if let Some(expr) = element_conversion {
                    self.remap_expression(expr);
                }
                self.remap_statement(body);
            }
            S::Switch { expression, sections, .. } => {
                self.remap_expression(expression);
                for section in sections {
                    for label in &mut section.labels {
                        if let BoundSwitchLabel::Pattern { test, guard, .. } = label {
                            for expr in test.iter_mut().chain(guard) {
                                self.remap_expression(expr);
                            }
                        }
                    }
                    for stmt in &mut section.statements {
                        self.remap_statement(stmt);
                    }
                }
            }
            S::Try { body, catches, finally } => {
                self.remap_statement(body);
                for clause in catches {
                    if let Some(ty) = &mut clause.exception_type {
                        self.remap_type(ty);
                    }
                    if let Some(filter) = &mut clause.filter {
                        self.remap_expression(filter);
                    }
                    self.remap_statement(&mut clause.body);
                }
                if let Some(cleanup) = finally {
                    self.remap_statement(cleanup);
                }
            }
            S::Using { resource, body } => {
                for stmt in resource {
                    self.remap_statement(stmt);
                }
                self.remap_statement(body);
            }
            S::Fixed { element, init, body, .. } => {
                self.remap_type(element);
                self.remap_expression(init);
                self.remap_statement(body);
            }
            S::Checked(body) | S::Unchecked(body) | S::Labeled { body, .. } => self.remap_statement(body),
            S::LocalFunction(_) | S::Empty | S::Break | S::Continue | S::Goto(_) | S::GotoSwitch(_)
            | S::Return(None) | S::Yield(None, _) | S::Throw(None) | S::Error => {}
        }
    }
}
