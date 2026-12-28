//! Check which values a call can copy into its writable arguments
//! (ECMA-334 7th ed 16.4.12.1, General).

use super::{
    Binder, BoundExpr, BoundExprKind, BoundInitializer, Box, Context, Diagnostic, DiagnosticKind,
    Expr, ExprKind, LanguageVersion, MethodReference, Source, Span, TypeSymbol, ValueLimit, Vec,
    address_place_syntax, member_access_receiver, simple_type_name,
};
use super::super::{Argument, ParameterMode, RefPosition, fold_primitive_name};
use alloc::{format, string::ToString};
use lamella_syntax::ast::ConstructorInitializer;

/// The bound arguments are in parameter order. Keep the syntax in source
/// order so that a diagnostic identifies the first offending argument.
struct CallOperands<'a> {
    method: &'a MethodReference,
    arguments: &'a [BoundExpr],
    saved: &'a [BoundExpr],
    syntax: &'a [Argument],
    receiver: Option<(&'a BoundExpr, &'a Expr)>,
    extension: Option<&'a Expr>,
    initializer: Option<&'a BoundInitializer>,
    span: Span,
}

struct CallInput<'a> {
    value: &'a BoundExpr,
    written: Option<&'a Expr>,
    slot: Option<usize>,
    mode: ParameterMode,
}

#[derive(Clone, Copy, PartialEq)]
enum AccessorKind {
    Get,
    Set,
    Compound,
}

impl Binder {
    pub(in crate::bound) fn check_value_call(
        &mut self, bound: &BoundExpr, callee_syntax: &Expr, syntax: &[Argument], mark: usize, span: Span,
    ) {
        use BoundExprKind::*;
        if self.language_version < LanguageVersion::CSharp7_2 {
            return;
        }
        let (call, saved) = match &bound.kind {
            Sequence { spilled, value } => (&**value, spilled.as_slice()),
            _ => (bound, &[][..]),
        };
        let Call { callee, arguments, method: Some(method) } = &call.kind else { return };
        let MethodGroup { receiver, .. } = &callee.kind else { return };
        let object = Self::written_operand(receiver, saved);
        self.check_choice_suspension((!method.is_static).then_some((object, callee_syntax)), syntax);
        if !method.is_static && self.check_inherited_receiver(method, object, callee_syntax) {
            return;
        }
        let instance = !method.is_static && self.type_is_by_ref_like(&object.ty);
        if !instance && !self.has_writable_argument(arguments, saved) {
            return;
        }
        if self.diagnostics[mark..].iter().any(|d| {
            matches!(d.kind, DiagnosticKind::FeatureRequiresLaterVersion { .. })
        }) {
            return;
        }
        let written = member_access_receiver(callee_syntax);
        let extension = written.filter(|e| method.is_static && self.written_extension_receiver(method, e));
        self.check_argument_widths(CallOperands {
            method, arguments, saved, syntax, span, extension, initializer: None,
            receiver: instance.then_some((object, written.unwrap_or(callee_syntax))),
        });
    }

    /// A ref struct cannot be boxed to call a method it inherits from
    /// object or System.ValueType (ECMA-334 7th ed 16.2.3, Ref modifier).
    /// An override has the struct itself as its declaring type.
    fn check_inherited_receiver(
        &mut self, method: &MethodReference, receiver: &BoundExpr, syntax: &Expr,
    ) -> bool {
        use BoundExprKind::{BaseOf, Conversion};
        let owner = &method.declaring_type;
        if !Self::is_boxing_target(owner) {
            return false;
        }
        // A base access already contains the conversion that would box this.
        let source = if let BaseOf(base) = &receiver.kind
            && let Conversion { operand, .. } = &base.kind
        {
            &operand.ty
        } else {
            &receiver.ty
        };
        if !self.type_is_by_ref_like(source) { return false; }
        let span = member_access_receiver(syntax).unwrap_or(syntax).span;
        self.report_no_implicit_conversion(source, &fold_primitive_name(owner), span);
        true
    }

    pub(in crate::bound) fn check_value_creation(
        &mut self, bound: &BoundExpr, syntax: &[Argument], mark: usize, span: Span,
    ) {
        use BoundExprKind::*;
        self.check_choice_suspension(None, syntax);
        let (creation, saved) = match &bound.kind {
            Sequence { spilled, value } => (&**value, spilled.as_slice()),
            _ => (bound, &[][..]),
        };
        let ObjectCreation { constructor: Some(method), arguments, initializer, .. } = &creation.kind
        else { return };
        if self.has_writable_argument(arguments, saved) && !self.errors_since(mark) {
            self.check_argument_widths(CallOperands {
                method, arguments, saved, syntax, span, receiver: None, extension: None,
                initializer: initializer.as_ref(),
            });
        }
    }

    pub(in crate::bound) fn check_chain_store(
        &mut self, method: &MethodReference, arguments: &[BoundExpr], saved: &[BoundExpr],
        syntax: &[Argument], initializer: &ConstructorInitializer,
    ) {
        if !self.has_writable_argument(arguments, saved) { return; }
        self.with_chain_context(|binder| binder.check_argument_widths(CallOperands {
            method, arguments, saved, syntax, span: initializer.call_span,
            receiver: None, extension: None, initializer: None,
        }));
    }

    fn has_writable_argument(&self, arguments: &[BoundExpr], saved: &[BoundExpr]) -> bool {
        arguments.iter().any(|arg| matches!(arg.kind, BoundExprKind::Ref { .. })
            && self.type_is_by_ref_like(&Self::written_operand(arg, saved).ty))
    }

    fn receiver_destination(&self, method: &MethodReference) -> bool {
        !self.type_info_of(&method.declaring_type).is_some_and(|ty| ty.readonly.is_struct)
            && !method.has_readonly_receiver(&self.model)
    }

    /// An extension call supplies its first argument before the parentheses.
    /// A named argument can move into any later parameter slot. Neither
    /// changes the order in which the source expressions are checked.
    fn source_argument<'a>(&self, call: &CallOperands<'a>, slot: usize) -> Option<&'a Expr> {
        let mut index = slot;
        if let Some(extension) = call.extension {
            if slot == 0 { return Some(extension); }
            index -= 1;
        }
        if let Some(argument) = call.syntax.get(index)
            && argument.name.is_none()
        {
            return Some(&argument.value);
        }
        if !call.syntax.iter().any(|arg| arg.name.is_some()) { return None; }
        let (_, parameter) = self.call_argument_display(call.method, slot);
        call.syntax.iter().find_map(|arg| {
            (arg.name.as_ref()?.text == parameter).then_some(&arg.value)
        })
    }

    fn call_operand<'a>(
        &self, call: &CallOperands<'a>, slot: usize, argument: &'a BoundExpr,
    ) -> CallInput<'a> {
        let value = Self::written_operand(argument, call.saved);
        let written = self.source_argument(call, slot);
        let (mode, written) = match &argument.kind {
            BoundExprKind::Ref { out, .. } => match written {
                Some(Expr { kind: ExprKind::RefArgument { position, operand, .. }, .. }) => {
                    let mode = if *out { ParameterMode::Out }
                        else if *position == RefPosition::InputArgument { ParameterMode::In }
                        else { ParameterMode::Ref };
                    (mode, Some(&**operand))
                }
                _ if *out => (ParameterMode::Out, written),
                _ if slot == 0 && call.extension.is_some() => {
                    let method = call.method;
                    let parameters = method.instantiation.as_ref().map_or(&method.parameters, |m| &m.parameters);
                    let mode = self.type_info_of(&method.declaring_type).and_then(|info| {
                        info.methods_named(&method.name).find(|m| &m.parameters == parameters)
                            .and_then(|m| m.parameter_mode(0))
                    });
                    (mode.unwrap_or(ParameterMode::In), written)
                }
                _ => (ParameterMode::In, written),
            },
            _ => (ParameterMode::Value, written),
        };
        CallInput { value, written, slot: Some(slot), mode }
    }

    /// A ref struct passed by reference, including a mutable receiver,
    /// can receive a copy of any argument (ECMA-334 7th ed 16.4.12.1,
    /// General). Under the updated rules an output can also receive an
    /// address, and its old value does not contribute to the call
    /// (C# 11 proposal, Low Level Struct Improvements).
    fn check_argument_widths(&mut self, call: CallOperands<'_>) {
        let mut inputs = Vec::new();
        let mut declarations = Vec::new();
        let mut destination = None;
        let mut output = None;
        if let Some((value, written)) = call.receiver {
            if self.receiver_destination(call.method) {
                destination = Some(self.referent_value(value));
            }
            inputs.push(CallInput { value, written: Some(written), slot: None, mode: ParameterMode::Value });
        }
        for (slot, argument) in call.arguments.iter().enumerate() {
            let input = self.call_operand(&call, slot, argument);
            if input.value.ty.is_error() { continue; }
            if self.type_is_by_ref_like(&input.value.ty) {
                if input.mode == ParameterMode::Out
                    && let Some(Expr { kind: ExprKind::DeclarationExpression { name, .. }, .. }) = input.written
                {
                    declarations.push(&**name);
                    continue;
                }
                if matches!(input.mode, ParameterMode::Ref | ParameterMode::Out) {
                    let target = self.referent_value(input.value);
                    destination = Some(destination.map_or(target, |current| target.min(current)));
                    if input.mode == ParameterMode::Out {
                        output = Some(output.map_or(target, |current| target.min(current)));
                    }
                }
            }
            inputs.push(input);
        }
        if destination.is_none() && declarations.is_empty() { return; }
        inputs.sort_unstable_by_key(|input| input.written.map_or(usize::MAX, |e| e.span.start as usize));
        let contract = self.selected_contract(call.method);
        let mut inferred = Context::Caller;
        let mut violation = None;
        for input in &inputs {
            let out = input.mode == ParameterMode::Out;
            if input.slot.is_none_or(|slot| contract.forwards_value(slot, out)) {
                let value = self.value_context(input.value);
                inferred = inferred.max(value.context);
                if violation.is_none() && let Some(target) = destination
                    && !value.context.can_reach(target)
                {
                    violation = Some((input, value, target));
                }
            }
            if contract.updated && input.mode != ParameterMode::Value
                && input.slot.is_some_and(|slot| contract.forwards_address(slot, out))
            {
                let context = self.reference_context(input.value);
                inferred = inferred.max(context);
                if violation.is_none() && let Some(target) = output && !context.can_reach(target) {
                    let limit = ValueLimit::narrow(context, Source::Address(input.value));
                    violation = Some((input, limit, target));
                }
            }
        }
        // A variable declared by the call takes its first value from the
        // contributing inputs (C# 11 proposal, Low Level Struct Improvements).
        for name in declarations {
            self.remember_value_context(name, inferred);
        }
        if let Some((input, limit, target)) = violation {
            if let Some(written) = input.written {
                self.report_value_limit(limit, written, target);
            }
            let (method, mut parameter) = self.call_argument_display(call.method, input.slot.unwrap_or(0));
            if input.slot.is_none() { parameter = "this".into(); }
            self.report_call_argument(method, parameter, call.span);
        } else if let Some(initializer) = call.initializer {
            self.check_ctor_initializer(&call, &inputs, initializer);
        }
    }

    fn check_ctor_initializer(
        &mut self, call: &CallOperands<'_>, inputs: &[CallInput<'_>], initializer: &BoundInitializer,
    ) {
        let context = self.initializer_limit(initializer).context;
        for input in inputs {
            if matches!(input.mode, ParameterMode::Ref | ParameterMode::Out)
                && self.type_is_by_ref_like(&input.value.ty)
                && !context.can_reach(self.referent_value(input.value))
                && let (Some(slot), Some(written)) = (input.slot, input.written)
            {
                let (method, parameter) = self.call_argument_display(call.method, slot);
                self.report_call_argument(method, parameter, written.span);
                break;
            }
        }
    }

    pub(in crate::bound) fn check_indexer_inputs(
        &mut self, method: &MethodReference, receiver: &BoundExpr, arguments: &[BoundExpr],
        saved: &[BoundExpr], syntax: &[Argument], span: Span,
    ) {
        self.check_choice_suspension(None, syntax);
        self.check_choice_indexer(Self::written_operand(receiver, saved), syntax, span);
        if self.type_is_by_ref_like(&receiver.ty) && self.receiver_destination(method) {
            let target = self.referent_value(Self::written_operand(receiver, saved));
            let call = CallOperands {
                method, arguments, saved, syntax, span, receiver: None, extension: None, initializer: None,
            };
            self.check_indices(&call, &[], target, AccessorKind::Get);
        }
    }

    /// A setter can retain the index arguments as well as the assigned
    /// value (ECMA-334 7th ed 16.4.12.6, Method and property invocation).
    /// A compound assignment may save the arguments twice, first in
    /// source order and then for use by both accessors.
    pub(super) fn accessor_inputs(
        &mut self, target: &BoundExpr, value: &BoundExpr, place: &Expr, written: &Expr,
        saved: &[BoundExpr], outer: &[BoundExpr], compound: bool,
    ) {
        use BoundExprKind::*;
        let place = address_place_syntax(place);
        let receiver = match &target.kind {
            PropertyAccess { receiver, .. } | IndexerAccess { receiver, .. } => receiver,
            _ => return,
        };
        if !self.type_is_by_ref_like(&receiver.ty) { return; }
        let receiver = Self::written_operand(Self::written_operand(receiver, saved), outer);
        let destination = self.referent_value(receiver);
        let limit = self.value_context(value);
        let escapes = !limit.context.can_reach(destination);
        let method = match &target.kind {
            PropertyAccess { setter_declaring_type, name, .. } => {
                if !escapes || self.readonly_setter(setter_declaring_type, name) { return; }
                format!("{}.{name}", self.short_type_display(setter_declaring_type)).into()
            }
            IndexerAccess { setter, indices, .. } => {
                if self.readonly_indexer_setter(&setter.declaring_type, &setter.name, &setter.parameters) {
                    return;
                }
                let ExprKind::ElementAccess { arguments, .. } = &place.kind else { return };
                let call = CallOperands {
                    method: setter, arguments: indices, saved, syntax: arguments, span: place.span,
                    receiver: None, extension: None, initializer: None,
                };
                let kind = if compound { AccessorKind::Compound } else { AccessorKind::Set };
                if self.check_indices(&call, outer, destination, kind) || !escapes { return; }
                self.short_call_display(setter, indices.len(), true).0
            }
            _ => return,
        };
        self.report_value_limit(limit, written, destination);
        self.report_call_argument(method, "value".into(), place.span);
    }

    fn check_indices(
        &mut self, call: &CallOperands<'_>, outer: &[BoundExpr], target: Context, kind: AccessorKind,
    ) -> bool {
        let mut narrow = Vec::new();
        for (slot, argument) in call.arguments.iter().enumerate() {
            let value = Self::written_operand(Self::written_operand(argument, call.saved), outer);
            let limit = self.value_context(value);
            if !limit.context.can_reach(target)
                && let Some(written) = self.source_argument(call, slot)
            {
                let position = call.syntax.iter().position(|arg| core::ptr::eq(written, &arg.value));
                narrow.push((position.unwrap_or(slot), slot, written, limit));
            }
        }
        if narrow.is_empty() { return false; }
        narrow.sort_unstable_by_key(|input| input.0);
        let write = if kind == AccessorKind::Get {
            None
        } else {
            let contract = self.selected_contract(call.method);
            narrow.iter().position(|&(position, ..)| {
                !contract.updated || call.method.parameters.get(position)
                    .is_some_and(|ty| self.type_is_by_ref_like(ty) && contract.forwards_value(position, false))
            })
        };
        // A compound write evaluates the index once and passes it
        // to both accessors (ECMA-334 7th ed 12.21.4, Compound assignment).
        for (i, (position, slot, written, limit)) in narrow.into_iter().enumerate() {
            let read = i == 0 && kind != AccessorKind::Set;
            let store = write == Some(i);
            if read || store {
                self.report_value_limit(limit, written, target);
            }
            if read {
                let (method, parameter) = self.short_call_display(call.method, slot, true);
                self.report_call_argument(method, parameter, call.span);
            }
            if store {
                let (method, parameter) = self.short_call_display(call.method, position, true);
                self.report_call_argument(method, parameter, call.span);
                return true;
            }
        }
        false
    }

    fn call_argument_display(&self, method: &MethodReference, slot: usize) -> (Box<str>, Box<str>) {
        self.short_call_display(method, slot, false)
    }

    /// Format the selected signature with the parameter modes from its
    /// declaration and the type arguments from the call. The last parameter
    /// of an indexer setter represents the assigned value.
    pub(super) fn short_call_display(
        &self, method: &MethodReference, slot: usize, indexer: bool,
    ) -> (Box<str>, Box<str>) {
        let local = crate::local_function::LocalFunctionId::of(method)
            .and_then(|id| self.local_functions.iter().find(|f| f.id == id));
        let info = self.type_info_of(&method.declaring_type);
        let constructor = &*method.name == ".ctor";
        let signature = local.map(|f| &f.method).or_else(|| {
            let info = info.as_ref()?;
            if constructor {
                return info.constructors.iter().find(|c| c.parameters == method.parameters);
            }
            let parameters = method.instantiation.as_ref().map_or(&method.parameters, |m| &m.parameters);
            info.methods_named(&method.name).find(|m| {
                &m.parameters == parameters && m.is_generic() == method.instantiation.is_some()
            })
        });
        let Some(signature) = signature else {
            return self.ref_call_display(method, slot, indexer);
        };
        let parameter = signature.parameter_name(slot)
            .map_or_else(|| (slot + 1).to_string().into(), Box::from);
        let ty = self.short_type_display(&method.declaring_type);
        let mut name = match local {
            Some(f) => f.name.to_string(),
            None if indexer => format!("{ty}.this"),
            None if constructor => {
                let member = match &method.declaring_type {
                    TypeSymbol::Instantiation { definition, .. } =>
                        simple_type_name(&TypeSymbol::Named(definition.clone())),
                    other => simple_type_name(other),
                };
                format!("{ty}.{}", member.split('`').next().unwrap_or(&member))
            }
            None => format!("{ty}.{}", method.name),
        };
        if let Some(open) = &method.instantiation {
            name.push('<');
            for (i, arg) in open.arguments.iter().enumerate() {
                if i != 0 { name.push_str(", "); }
                name.push_str(&self.short_type_display(arg));
            }
            name.push('>');
        }
        name.push(if indexer { '[' } else { '(' });
        let setter = indexer && method.name.starts_with("set_");
        for (i, param) in method.parameters.iter().enumerate() {
            let last = i + 1 == method.parameters.len();
            if last && setter { break; }
            if i != 0 { name.push_str(", "); }
            match signature.parameter_mode(i) {
                Some(ParameterMode::In) => name.push_str("in "),
                Some(ParameterMode::Out) => name.push_str("out "),
                _ if matches!(param, TypeSymbol::ByRef(_)) => name.push_str("ref "),
                _ if signature.is_params && last => name.push_str("params "),
                _ => {}
            }
            let ty = match param {
                TypeSymbol::ByRef(inner) => &**inner,
                _ => param,
            };
            name.push_str(&self.short_type_display(ty));
        }
        name.push(if indexer { ']' } else { ')' });
        (name.into(), parameter)
    }

    fn report_call_argument(&mut self, method: Box<str>, parameter: Box<str>, span: Span) {
        self.report(Diagnostic::new(DiagnosticKind::ArgumentEscapes { method, parameter }, span));
    }
}
