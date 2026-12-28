//! Track the storage that a ref struct value can expose when copied or
//! returned (ECMA-334 7th ed 16.4.12.1, General).

use super::{
    AssignmentOperator, Binder, BoundExpr, BoundExprKind, BoundInitializer, BoundInitializerTarget,
    BoundMemberInitializerValue, BoundStmt, BoundStmtKind, Box, Diagnostic, DiagnosticKind,
    Expr, ExprKind, Initializer, LanguageVersion,
    MethodReference, RestrictedRefStorage, Span, StackBound, TypeSymbol, Vec, address_place_syntax, member_access_receiver,
    operator_symbol, simple_type_name, unary_operator_symbol,
};
use super::reference_lifetimes::{Context, DeclaredContexts};
use crate::reference::ref_safety::MemberContract;
use alloc::format;

mod calls;

/// Keep the source of a restriction until we know whether the destination
/// outlives it. Only the context itself survives a local declaration.
struct ValueLimit<'a> {
    context: Context,
    source: Source<'a>,
    path: Vec<Step<'a>>,
}

enum Source<'a> {
    Caller,
    Value(&'a BoundExpr),
    Address(&'a BoundExpr),
    Initializer(&'a str),
}

enum Step<'a> {
    Branch(bool),
    Arm(usize),
    Assigned,
    Target,
    Cast,
    Receiver,
    Argument(&'a MethodReference, usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResultKind {
    Value,
    Address,
    Referent,
}

impl<'a> ValueLimit<'a> {
    fn caller() -> Self {
        Self { context: Context::Caller, source: Source::Caller, path: Vec::new() }
    }

    fn narrow(context: Context, source: Source<'a>) -> Self {
        Self { context, source, path: Vec::new() }
    }

    fn via(mut self, step: Step<'a>) -> Self {
        if self.context != Context::Caller {
            self.path.push(step);
        }
        self
    }

    fn include(&mut self, other: Self) {
        if other.context > self.context {
            *self = other;
        }
    }
}

impl Binder {
    fn is_boxing_target(ty: &TypeSymbol) -> bool {
        super::is_system_object(ty) || matches!(ty, TypeSymbol::Named(parts)
            if matches!(&**parts, [ns, name] if &**ns == "System" && &**name == "ValueType"))
    }

    /// Point to the value that would need boxing. A ref struct cannot
    /// convert to object or System.ValueType (ECMA-334 7th ed 16.2.3, Ref modifier).
    pub(super) fn boxes_ref_struct(&self, from: &TypeSymbol, to: &TypeSymbol) -> bool {
        Self::is_boxing_target(to) && self.type_is_by_ref_like(from)
    }

    pub(super) fn boxing_conversion_span(&self, from: &TypeSymbol, to: &TypeSymbol, span: Span) -> Span {
        match self.assignment_value_span {
            Some((context, value)) if context == span && self.boxes_ref_struct(from, to) => value,
            _ => span,
        }
    }

    /// A local keeps the safe context of its initializer, even after a
    /// later assignment (ECMA-334 7th ed 16.4.12.3, Local variable safe context).
    pub(super) fn remember_value(&mut self, name: &str, initializer: Option<&BoundExpr>) {
        let Some(value) = initializer else { return };
        if !self.type_is_by_ref_like(&value.ty) {
            return;
        }
        self.remember_value_context(name, self.value_context(value).context);
    }

    fn remember_value_context(&mut self, name: &str, context: Context) {
        if let Some(local) = self.declared_here(name) {
            local.stack_bound = context > Context::ReturnOnly;
            local.contexts.get_or_insert(DeclaredContexts::value(context)).value = context;
        }
    }

    /// A ref struct element has the safe context of the collection
    /// (ECMA-334 7th ed 16.4.12.3, Local variable safe context). Recover
    /// the collection from the call that initializes the hidden enumerator.
    pub(crate) fn remember_iteration_value(&mut self, name: &str, declaration: Option<&BoundStmt>) {
        let Some(BoundStmtKind::Local { declarators, .. }) = declaration.map(|d| &d.kind) else {
            return;
        };
        let Some(call) = declarators.first().and_then(|d| d.initializer.as_ref()) else { return };
        let BoundExprKind::Call { callee, .. } = &call.kind else { return };
        let BoundExprKind::MethodGroup { receiver, .. } = &callee.kind else { return };
        let context = self.value_context(receiver).context;
        if context == Context::Caller {
            return;
        }
        if self.lookup_local(name).is_some_and(|ty| self.type_is_by_ref_like(ty)) {
            self.remember_value_context(name, context);
        }
        // The reference initializer reads Current on the enumerator
        // (ECMA-334 7th ed 13.9.5, The foreach statement). An ordinary
        // enumerator has caller context (16.4.12.1, General).
        if (self.language_version >= LanguageVersion::CSharp8 || self.type_is_by_ref_like(&call.ty))
            && let Some(local) = self.declared_here(name)
            && let (Some(alias), Some(limits)) = (&mut local.reference, &mut local.contexts)
        {
            limits.limit_iteration_reference(alias, context);
        }
    }

    fn declaration_value(&self, name: &str) -> Context {
        if let Some((_, local)) = self.local_declaration(name)
            && let Some(contexts) = local.contexts
        {
            return contexts.value;
        }
        // An output can carry a result back to the caller (C# 11 proposal,
        // Low Level Struct Improvements). Other parameters have caller context
        // (ECMA-334 7th ed 16.4.12.2, Parameter safe context).
        if self.current_method.as_ref().is_some_and(|method| {
            method.out_parameter_names.iter().any(|p| &**p == name)
        }) && self.source_safety_rules() >= LanguageVersion::CSharp11 {
            return Context::ReturnOnly;
        }
        Context::Caller
    }

    pub(super) fn referent_value(&self, operand: &BoundExpr) -> Context {
        self.value_context(operand).context
    }

    /// A field inherits the receiver's context. A conditional inherits the
    /// narrower arm. A stack allocation ends with its method (ECMA-334 7th ed
    /// 16.4.12.4, Field safe context, 16.4.12.5, Operators, and 16.4.12.7,
    /// stackalloc).
    fn value_context<'a>(&self, value: &'a BoundExpr) -> ValueLimit<'a> {
        use BoundExprKind::*;
        if !self.type_is_by_ref_like(&value.ty) {
            return ValueLimit::caller();
        }
        match &value.kind {
            Local(name) => ValueLimit::narrow(self.declaration_value(name), Source::Value(value)),
            This if self.current_method.as_ref().is_some_and(|m| &*m.name == ".ctor")
                && self.source_safety_rules() >= LanguageVersion::CSharp11 =>
            {
                ValueLimit::narrow(Context::ReturnOnly, Source::Value(value))
            }
            StackAlloc { span_constructor: Some(_), .. } =>
                ValueLimit::narrow(Context::Function, Source::Value(value)),
            Conversion { operand, .. } | Checked(operand) | Unchecked(operand) =>
                self.value_context(operand),
            Cast { operand, .. } => self.value_context(operand).via(Step::Cast),
            Assignment { target, value, .. } => {
                let mut limit = self.value_context(value);
                // A simple assignment yields a value, so both operands
                // limit the result (ECMA-334 7th ed 12.21.2, Simple
                // assignment, and 16.4.12.5, Operators).
                if self.language_version < LanguageVersion::CSharp8 && !matches!(value.kind, Ref { .. }) {
                    limit.include(self.value_context(target).via(Step::Target));
                }
                // Highlight the assignment itself for a direct copy. A
                // call or conditional has a more precise source inside it.
                if matches!(limit.path.last(), Some(Step::Target))
                    || (limit.path.is_empty() && matches!(limit.source, Source::Value(_)))
                {
                    limit
                } else {
                    limit.via(Step::Assigned)
                }
            }
            Conditional { when_true, when_false, .. } => {
                let mut limit = self.value_context(when_true).via(Step::Branch(true));
                limit.include(self.value_context(when_false).via(Step::Branch(false)));
                limit
            }
            SwitchExpression { arms, .. } => {
                let mut limit = ValueLimit::caller();
                for (i, arm) in arms.iter().enumerate() {
                    limit.include(self.value_context(&arm.value).via(Step::Arm(i)));
                }
                limit
            }
            FieldAccess { receiver, .. } => {
                let limit = self.value_context(receiver);
                // Highlight the whole field access unless the receiver
                // contains a more precise source, such as a conditional arm.
                if limit.path.is_empty() && !matches!(limit.source, Source::Initializer(_)) {
                    limit
                } else {
                    limit.via(Step::Receiver)
                }
            }
            Dereference { .. } if let Some((left, right)) = Self::choice_variables(value) =>
                self.choice_value_limit(left, right, false),
            Dereference { operand } => match Self::reassignment_result(value) {
                Some((_, right)) => self.value_context(right),
                None => self.invocation_value(operand, ResultKind::Referent, true),
            },
            Sequence { .. } | Call { .. } | ObjectCreation { .. } | PropertyAccess { .. }
            | IndexerAccess { .. } => self.invocation_value(value, ResultKind::Value, true),
            _ => ValueLimit::caller(),
        }
    }

    pub(super) fn reference_result(&self, root: &BoundExpr) -> Context {
        self.reference_limit(root).context
    }

    // A choice can expose either address or either stored value. Track
    // the alternative that limits the use in each case (ECMA-334 7th ed
    // 9.7.2.5, Operators, and 16.4.12.5, Operators).
    fn choice_value_limit<'a>(
        &self, yes: &'a BoundExpr, no: &'a BoundExpr, address: bool,
    ) -> ValueLimit<'a> {
        let limit = |place| if address {
            ValueLimit::narrow(self.reference_context(place), Source::Address(place))
        } else {
            self.value_context(place)
        };
        let mut result = limit(yes).via(Step::Branch(true));
        result.include(limit(no).via(Step::Branch(false)));
        result
    }

    fn reference_limit<'a>(&self, root: &'a BoundExpr) -> ValueLimit<'a> {
        if let Some((a, b)) = Self::choice_variables(root) { return self.choice_value_limit(a, b, true); }
        if let Some((_, right)) = Self::reassignment_result(root) {
            return ValueLimit::narrow(self.reference_context(right), Source::Address(right));
        }
        match &root.kind {
            BoundExprKind::Dereference { operand } =>
                self.invocation_value(operand, ResultKind::Address, self.type_is_by_ref_like(&root.ty)),
            _ => ValueLimit::caller(),
        }
    }

    /// An unscoped struct receiver acts as a ref parameter. A result can
    /// point into the receiver even when its value contains no references
    /// (C# 11 proposal, Low Level Struct Improvements).
    fn receiver_limit<'a>(
        &self, receiver: &'a BoundExpr, contract: MemberContract<'_>, result: ResultKind, ref_struct: bool,
    ) -> ValueLimit<'a> {
        let alias = result != ResultKind::Value && ref_struct && contract.updated;
        if alias && !(contract.forwards_receiver_address() && self.type_is_by_ref_like(&receiver.ty)) {
            return ValueLimit::caller();
        }
        let mut limit = if alias && result == ResultKind::Address {
            ValueLimit::caller()
        } else {
            self.value_context(receiver)
        };
        if contract.forwards_receiver_address() && self.is_value_type(&receiver.ty)
            && (result == ResultKind::Address || (result == ResultKind::Value && contract.updated))
        {
            limit.include(ValueLimit::narrow(self.reference_context(receiver), Source::Address(receiver)));
        }
        limit.via(Step::Receiver)
    }

    /// Calls and constructors share the rule for arguments (ECMA-334 7th ed
    /// 16.4.12.6, Method and property invocation, and 16.4.12.8, Constructor
    /// invocations). A returned address also depends on the storage of
    /// by-reference arguments (ECMA-334 7th ed 9.7.2.6, Function invocation).
    fn invocation_value<'a>(
        &self, expression: &'a BoundExpr, result: ResultKind, ref_struct: bool,
    ) -> ValueLimit<'a> {
        use BoundExprKind::*;
        let (call, saved) = match &expression.kind {
            Sequence { spilled, value } => (&**value, spilled.as_slice()),
            _ => (expression, &[][..]),
        };
        let (receiver, arguments, method) = match &call.kind {
            Call { callee, arguments, method } => {
                let receiver = match &callee.kind {
                    MethodGroup { receiver, .. } => Some(&**receiver),
                    _ => None,
                };
                (receiver, arguments, method.as_ref())
            }
            ObjectCreation { arguments, constructor, .. } => (None, arguments, constructor.as_ref()),
            PropertyAccess { receiver, name, declaring_type, .. } => {
                let contract = MemberContract::selected(
                    &self.model, declaring_type, &format!("get_{name}"), 0, &[],
                    self.source_safety_rules() >= LanguageVersion::CSharp11,
                );
                return self.receiver_limit(Self::written_operand(receiver, saved), contract, result, ref_struct);
            }
            IndexerAccess { receiver, indices, setter } => (Some(&**receiver), indices, Some(setter)),
            _ if !saved.is_empty() => return self.value_context(Self::written_operand(call, saved)),
            _ => return ValueLimit::caller(),
        };
        let contract = method.map_or_else(
            || MemberContract::source(self.source_safety_rules() >= LanguageVersion::CSharp11),
            |method| self.selected_contract(method),
        );
        // Under the updated rule a reference to a ref struct can only
        // designate a ref struct passed by reference. In other calls even
        // a value result can carry an address (C# 11 proposal, Low Level
        // Struct Improvements).
        let alias = result != ResultKind::Value && ref_struct && contract.updated;
        let mut limit = ValueLimit::caller();
        if let Some(receiver) = receiver {
            limit = self.receiver_limit(Self::written_operand(receiver, saved), contract, result, ref_struct);
        }
        let mut first = 0;
        for (slot, argument) in arguments.iter().enumerate() {
            let by_ref = matches!(argument.kind, Ref { .. });
            let output = matches!(argument.kind, Ref { out: true, .. });
            let operand = Self::written_operand(argument, saved);
            if operand.ty.is_error() || (alias && !(by_ref && self.type_is_by_ref_like(&operand.ty))) {
                continue;
            }
            let mut input = ValueLimit::caller();
            if !(alias && result == ResultKind::Address) && contract.forwards_value(slot, output) {
                input = self.value_context(operand);
            }
            if by_ref && contract.forwards_address(slot, output)
                && (result == ResultKind::Address || (result == ResultKind::Value && contract.updated))
            {
                input.include(ValueLimit::narrow(self.reference_context(operand), Source::Address(operand)));
            }
            let position = Self::value_operand_order(argument, slot, saved);
            if input.context > limit.context || (input.context == limit.context && position < first) {
                first = position;
                limit = match method {
                    Some(method) => input.via(Step::Argument(method, slot)),
                    None => input,
                };
            }
        }
        if let ObjectCreation { initializer: Some(initializer), .. } = &call.kind {
            limit.include(self.initializer_limit(initializer));
        }
        limit
    }

    /// A member assignment can restrict a copy of the entire result, even
    /// through a nested initializer (ECMA-334 7th ed 16.4.12.8, Constructor
    /// invocations). A readonly setter cannot retain its input in the
    /// receiver (C# 11 proposal, Low Level Struct Improvements).
    fn initializer_limit<'a>(&self, initializer: &'a BoundInitializer) -> ValueLimit<'a> {
        let BoundInitializer::Object(members) = initializer else {
            // An embedded collection receives calls to Add. The collection
            // must implement IEnumerable, so it cannot be a ref struct
            // (ECMA-334 7th ed 12.8.16.4, Collection initializers, and
            // 16.2.3, Ref modifier).
            return ValueLimit::caller();
        };
        let mut limit = ValueLimit::caller();
        for member in members {
            let context = match &member.value {
                BoundMemberInitializerValue::Nested(nested) => self.initializer_limit(nested).context,
                BoundMemberInitializerValue::Expression(value) => {
                    if let BoundInitializerTarget::Property { setter_declaring_type, .. } = &member.target
                        && self.readonly_setter(setter_declaring_type, &member.name)
                    {
                        continue;
                    }
                    self.value_context(value).context
                }
            };
            // The diagnostic identifies the outer assignment, even if its
            // right side contains a call or a conversion.
            limit.include(ValueLimit::narrow(context, Source::Initializer(&member.name)));
        }
        limit
    }

    fn value_operand_order(argument: &BoundExpr, slot: usize, saved: &[BoundExpr]) -> usize {
        use BoundExprKind::*;
        match &argument.kind {
            Ref { operand, .. } => Self::ref_call_argument(operand, slot, saved).0,
            Temp(index) => *index as usize,
            _ => saved.len() + slot,
        }
    }

    pub(super) fn stack_origin(&self, value: &BoundExpr) -> Option<StackBound> {
        let limit = self.value_context(value);
        let Source::Value(source) = limit.source else { return None };
        match &source.kind {
            BoundExprKind::StackAlloc { .. } => Some(StackBound::StackAlloc(source.ty.clone())),
            BoundExprKind::Local(name) if self.is_stack_bound_local(name) =>
                Some(StackBound::Local(name.clone())),
            _ => None,
        }
    }

    /// An expression body returns its converted value just as a return
    /// statement does (C# 11 proposal, Low Level Struct Improvements).
    pub(super) fn convert_lambda_value(
        &mut self, value: BoundExpr, result: &TypeSymbol, syntax: &Expr,
    ) -> BoundExpr {
        let converted = self.convert(value, result);
        self.check_value_return(&converted, syntax);
        converted
    }

    pub(super) fn check_value_return(&mut self, value: &BoundExpr, written: &Expr) {
        self.check_mismatched_return(value, written);
        self.check_value_copy(value, written, Context::ReturnOnly);
    }

    /// The destination cannot live longer than the value assigned to it
    /// (ECMA-334 7th ed 16.4.12.1, General). A store through a reference
    /// changes the value of the referent and leaves its address alone.
    pub(super) fn check_value_store(
        &mut self, bound: &BoundExpr, operator: AssignmentOperator, place: &Expr, written: &Expr, before: usize,
    ) {
        use BoundExprKind::*;
        let (mut assignment, mut saved) = match &bound.kind {
            Sequence { spilled, value } => (&**value, spilled.as_slice()),
            _ => (bound, &[][..]),
        };
        let outer = if let Sequence { spilled, value } = &assignment.kind {
            assignment = value;
            core::mem::replace(&mut saved, spilled.as_slice())
        } else {
            &[]
        };
        self.check_choice_assignment(assignment, place, written);
        let Assignment { operator: AssignmentOperator::Assign, target, value, .. } = &assignment.kind
        else { return };
        if self.check_choice_store(target, value, written) { return; }
        if target.ty.is_error() || value.ty.is_error() || matches!(value.kind, Ref { .. }) {
            return;
        }
        // A rejected destination cannot receive a value. A nested store
        // on the right may have its own error and still yield a value.
        if self.diagnostics[before..].iter().any(|d| {
            d.span.start < place.span.end && d.severity() == lamella_syntax::diagnostic::Severity::Error
                && !matches!(d.kind, DiagnosticKind::FeatureRequiresLaterVersion { .. })
        }) {
            return;
        }
        if matches!(target.kind, PropertyAccess { .. } | IndexerAccess { .. }) {
            self.accessor_inputs(target, value, place, written, saved, outer, operator != AssignmentOperator::Assign);
            return;
        }
        if !self.type_is_by_ref_like(&target.ty) { return; }
        let root = self.ref_storage_root(target).0;
        let destination = self.referent_value(Self::written_operand(root, saved));
        self.check_value_copy(value, written, destination);
    }

    pub(super) fn check_value_copy(&mut self, value: &BoundExpr, written: &Expr, destination: Context) {
        let limit = self.value_context(value);
        if !limit.context.can_reach(destination) {
            self.report_value_limit(limit, written, destination);
        }
    }

    /// A ref assignment requires equal value contexts. A narrower source
    /// could expose a short-lived value through the alias. A wider source
    /// could receive one through a later write to the alias (C# 11 proposal,
    /// Low Level Struct Improvements).
    pub(super) fn check_alias_values(
        &mut self, name: &str, operand: &BoundExpr, written: &Expr, span: Span,
    ) {
        if !self.type_is_by_ref_like(&operand.ty) || self.lookup_local(name) != Some(&operand.ty) {
            return;
        }
        let destination = self.declaration_value(name);
        let limit = self.value_context(operand);
        if !limit.context.can_reach(destination) {
            self.report_value_limit(limit, written, destination);
        } else if limit.context != destination {
            let source = Self::alias_source_name(written);
            let kind = DiagnosticKind::WiderRefValue { source, target: name.into() };
            self.report(Diagnostic::new(kind, span));
        }
    }

    fn alias_source_name(written: &Expr) -> Box<str> {
        let (receiver, arguments, open, close) = match &written.kind {
            ExprKind::Invocation { receiver, arguments, type_arguments } if type_arguments.is_empty() =>
                (receiver, arguments, '(', ')'),
            ExprKind::ElementAccess { receiver, arguments, .. } => (receiver, arguments, '[', ']'),
            _ => return Self::ref_source_name(written),
        };
        let mut text = format!("{}{open}", Self::ref_source_name(receiver));
        for (i, argument) in arguments.iter().enumerate() {
            if i != 0 { text.push_str(", "); }
            if let Some(name) = &argument.name {
                text.push_str(&name.text);
                text.push_str(": ");
            }
            let mut value = &argument.value;
            if let ExprKind::RefArgument { out, position, operand } = &value.kind {
                text.push_str(match position {
                    super::RefPosition::InputArgument => "in ",
                    _ if *out => "out ",
                    _ => "ref ",
                });
                value = operand;
            }
            text.push_str(&Self::ref_source_name(value));
        }
        text.push(close);
        text.into()
    }

    pub(super) fn report_reference_value(&mut self, operand: &BoundExpr, written: &Expr) {
        let (root, _) = self.ref_storage_root(operand);
        let mut syntax = written;
        while let Some(receiver) = member_access_receiver(syntax) {
            syntax = receiver;
        }
        self.report_value_limit(self.reference_limit(root), syntax, Context::ReturnOnly);
    }

    /// Follow the bound path in the written expression. Report the variable
    /// first and then the calls that can expose it, from the inside out.
    fn report_value_limit(&mut self, limit: ValueLimit<'_>, written: &Expr, destination: Context) {
        let mut syntax = address_place_syntax(written);
        let mut calls = Vec::new();
        for step in limit.path.into_iter().rev() {
            let next = match (step, &syntax.kind) {
                (Step::Branch(yes), ExprKind::Conditional { when_true, when_false, .. }) =>
                    if yes { &**when_true } else { &**when_false },
                (Step::Arm(i), ExprKind::SwitchExpression { arms, .. }) =>
                    arms.get(i).map_or(syntax, |arm| &arm.value),
                (Step::Cast, ExprKind::Cast { operand, .. }) => operand,
                (Step::Assigned, ExprKind::Assignment { value, .. }) => value,
                (Step::Target, ExprKind::Assignment { target, .. }) => target,
                (Step::Receiver, ExprKind::Invocation { receiver, .. }) =>
                    member_access_receiver(receiver).unwrap_or(receiver),
                (Step::Receiver, ExprKind::ElementAccess { receiver, .. })
                | (Step::Receiver, ExprKind::MemberAccess { receiver, .. }) => receiver,
                (Step::Argument(method, slot), _) => {
                    let (method_name, parameter) = self.call_display(method, slot, syntax);
                    let argument = self.value_argument(syntax, method, slot, &parameter);
                    calls.push(Diagnostic::new(DiagnosticKind::RefCallEscape {
                        method: method_name, parameter, member: false,
                    }, syntax.span));
                    argument
                }
                _ => syntax,
            };
            syntax = address_place_syntax(if let ExprKind::RefArgument { operand, .. } = &next.kind { operand } else { next });
        }
        match limit.source {
            Source::Caller => return,
            Source::Initializer(name) => {
                let span = match &syntax.kind {
                    ExprKind::ObjectCreation { initializer: Some(Initializer::Object(members)), .. } =>
                        members.span,
                    _ => syntax.span,
                };
                self.report(Diagnostic::new(
                    DiagnosticKind::StackBoundLocalEscapes { name: name.into() }, span,
                ));
            }
            Source::Value(value) => {
                let kind = match self.stack_bound_culprit(value) {
                    Some(StackBound::StackAlloc(ty)) =>
                        DiagnosticKind::StackAllocEscapes { type_name: ty.short_name().into() },
                    Some(StackBound::Local(name)) => DiagnosticKind::StackBoundLocalEscapes { name },
                    None => {
                        let name = match &value.kind {
                            BoundExprKind::This => format!("out {} this", self.short_type_display(&value.ty)).into(),
                            BoundExprKind::Local(name) if self.current_method.as_ref().is_some_and(|m|
                                m.out_parameter_names.iter().any(|p| p == name)) =>
                                format!("out {} {name}", self.short_type_display(&value.ty)).into(),
                            BoundExprKind::Local(name) => name.clone(),
                            _ => return,
                        };
                        DiagnosticKind::StackBoundLocalEscapes { name }
                    }
                };
                self.report(Diagnostic::new(kind, self.escape_position(value, syntax)));
            }
            Source::Address(operand) => {
                self.report_value_address(operand, syntax, limit.context, destination);
            }
        }
        for call in calls.into_iter().rev() {
            self.report(call);
        }
    }

    /// A return-only parameter may supply a result, but its address
    /// cannot be copied into caller storage (C# 11 proposal, Low Level
    /// Struct Improvements). Inside a method, identify the local or
    /// temporary that would outlive its block.
    fn report_value_address(
        &mut self, operand: &BoundExpr, written: &Expr, context: Context, destination: Context,
    ) {
        let (root, member) = self.ref_storage_root(operand);
        let mut syntax = written;
        while let Some(receiver) = member_access_receiver(syntax) {
            syntax = address_place_syntax(receiver);
        }
        if let BoundExprKind::Local(name) = &root.kind {
            if destination > Context::ReturnOnly {
                self.report(Diagnostic::new(
                    DiagnosticKind::StackBoundLocalEscapes { name: name.clone() }, syntax.span,
                ));
                return;
            }
            if context == Context::ReturnOnly {
                if self.ref_local(name).is_some() {
                    self.report_ref_storage(RestrictedRefStorage::RefLocal(name), member, syntax);
                } else {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ReturnOnlyParameter { name: name.clone(), member }, syntax.span,
                    ));
                }
                return;
            }
        }
        if destination > Context::ReturnOnly || context == Context::ReturnOnly {
            let inner = self.reference_limit(root);
            if !inner.context.can_reach(destination) {
                self.report_value_limit(inner, syntax, destination);
            } else {
                self.report(Diagnostic::new(DiagnosticKind::TemporaryEscapes, syntax.span));
            }
        } else if let Some(inner) = self.limited_ref_call(operand, true) {
            self.report_reference_limit(inner, written);
        } else {
            self.report_reference_value(operand, written);
        }
    }

    pub(super) fn value_position(&self, value: &BoundExpr, written: &Expr) -> Span {
        let syntax = address_place_syntax(written);
        match (&value.kind, &syntax.kind) {
            (BoundExprKind::StackAlloc { .. }, ExprKind::Cast { operand, .. }) =>
                address_place_syntax(operand).span,
            _ => syntax.span,
        }
    }

    /// Only a call written as an extension supplies the first argument
    /// before the dot (C# 3.0 spec, 7.5.5.2, Extension method invocations).
    /// An omitted optional argument can also shorten a static call.
    fn written_extension_receiver(&self, method: &MethodReference, receiver: &Expr) -> bool {
        let Some(info) = self.type_info_of(&method.declaring_type) else { return false };
        let parameters = method.instantiation.as_ref().map_or(&method.parameters, |m| &m.parameters);
        if !info.methods_named(&method.name).any(|m| {
            &m.parameters == parameters && m.is_generic() == method.instantiation.is_some()
                && Self::is_extension_method(m)
        }) {
            return false;
        }
        match &receiver.kind {
            ExprKind::Name { name, .. } => self.local_declaration(name).is_some()
                || self.simple_name_as_type(name).as_ref() != Some(&method.declaring_type),
            ExprKind::MemberAccess { name, .. } =>
                &*name.text != simple_type_name(&method.declaring_type),
            _ => true,
        }
    }

    pub(super) fn value_argument<'a>(
        &self, call: &'a Expr, method: &MethodReference, slot: usize, parameter: &str,
    ) -> &'a Expr {
        let arguments = match &call.kind {
            ExprKind::Binary { left, right, .. } => return if slot == 0 { left } else { right },
            ExprKind::Unary { operand, .. } | ExprKind::Cast { operand, .. } => return operand,
            _ if method.name.starts_with("op_") => return call,
            ExprKind::Invocation { arguments, .. } | ExprKind::ElementAccess { arguments, .. }
            | ExprKind::ObjectCreation { arguments, .. } => arguments,
            _ => return call,
        };
        let mut index = slot;
        if method.is_static
            && let ExprKind::Invocation { receiver, .. } = &call.kind
            && let Some(extension) = member_access_receiver(receiver)
            && self.written_extension_receiver(method, extension)
        {
            if slot == 0 { return extension; }
            index -= 1;
        }
        let Some((_, arg)) = arguments.iter().enumerate().find(|(i, arg)| {
            arg.name.as_ref().map_or(*i == index, |name| &*name.text == parameter)
        }) else { return call };
        match &arg.value.kind {
            ExprKind::RefArgument { operand, .. } => operand,
            _ => &arg.value,
        }
    }

    fn call_display(
        &self, method: &MethodReference, slot: usize, syntax: &Expr,
    ) -> (Box<str>, Box<str>) {
        let indexer = matches!(syntax.kind, ExprKind::ElementAccess { .. });
        let (name, parameter) = self.short_call_display(method, slot, indexer);
        let operator = match (&*method.name, &syntax.kind) {
            ("op_Implicit", _) => format!("implicit operator {}", method.return_type),
            ("op_Explicit", _) => format!("explicit operator {}", method.return_type),
            (n, ExprKind::Binary { operator, .. }) if n.starts_with("op_") =>
                format!("operator {}", operator_symbol(*operator)),
            (n, ExprKind::Unary { operator, .. }) if n.starts_with("op_") =>
                format!("operator {}", unary_operator_symbol(*operator)),
            _ => return (name, parameter),
        };
        (name.replacen(&*method.name, &operator, 1).into(), parameter)
    }
}
