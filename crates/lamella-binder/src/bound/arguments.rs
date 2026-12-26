//! Resolve calls whose arguments need a parameter type before their bodies can be bound.

use super::*;
use alloc::borrow::Cow;
use core::cell::{Cell, RefCell};
use lamella_syntax::diagnostic::Severity;

/// One call owns the syntax of its deferred arguments and all answers about
/// their conversions. The index is the position in the written list, even
/// when a name moves the argument to another parameter.
#[derive(Default)]
pub(super) struct CallTrials<'a> {
    deferred: Vec<(usize, &'a Expr)>,
    groups: Vec<(usize, FunctionSignature)>,
    inputs: Vec<(usize, LambdaInputs)>,
    outputs: RefCell<Vec<Trial<Vec<TypeSymbol>, Option<TypeSymbol>>>>,
    trials: RefCell<Vec<Trial>>,
    nested: Cell<Option<NestedTrials>>,
    site: CallSite<'a>,
}

#[derive(Clone)]
pub(super) enum LambdaInputs {
    Omitted,
    Explicit(Vec<TypeSymbol>),
    Implicit(usize),
}

#[derive(Default)]
enum CallSite<'a> {
    #[default]
    Ordinary,
    Method { require_static: bool },
    Extension,
    Indexer,
    Collection(&'a TypeSymbol, Span),
}

/// Only the expressions inside the brackets participate in overload
/// resolution. The selected setter supplies the target for the assignment
/// (C# 3.0 spec, 7.5.6.2, Indexer access, and 7.16.1, Simple assignment).
#[derive(Debug, Default)]
pub(super) struct IndexOperands {
    indices: Vec<Argument>,
}

pub(super) fn needs_creation_target(value: &Expr) -> bool {
    match &without_parentheses(value).kind {
        ExprKind::Tuple { elements } => elements.iter().any(|e| needs_creation_target(&e.value)),
        ExprKind::Conditional { when_true, when_false, .. } => {
            needs_creation_target(when_true) || needs_creation_target(when_false)
        }
        ExprKind::ObjectCreation { target: None, .. } => true,
        _ => false,
    }
}

impl Binder {
    /// A name opposite a lambda might be a method group or a delegate
    /// variable. Only the variable supplies a type for the conditional
    /// (C# 4.0 spec, 7.14, Conditional operator). Look it up without
    /// recording a use or a capture in a candidate that might lose.
    pub(super) fn needs_callback_target(&mut self, syntax: &Expr) -> bool {
        callback_needs_target(syntax, &mut |peer| {
            let before = self.diagnostics.len();
            let group = self.with_call_probe(|binder| {
                matches!(binder.bind_convertible(peer).kind, BoundExprKind::MethodGroup { .. })
            });
            self.diagnostics.truncate(before);
            group
        })
    }

    pub(super) fn collect_index_operands(
        &mut self,
        receiver: &TypeSymbol,
        syntax: &[Argument],
    ) -> (Vec<BoundExpr>, IndexOperands) {
        let builtin = matches!(
            receiver,
            TypeSymbol::Array { .. }
                | TypeSymbol::Pointer(_)
                | TypeSymbol::Special(SpecialType::String)
        );
        let mut pending = IndexOperands::default();
        let mut deferred = false;
        let arguments = self.bind_index_values(syntax, |binder, expr| {
            if binder.defer_index_argument(expr)
                || (builtin && binder.language_version >= LanguageVersion::CSharp9 && needs_creation_target(expr))
            {
                if builtin {
                    return binder
                        .bind_target_typed(expr, &TypeSymbol::Special(SpecialType::Int32))
                        .unwrap_or_else(error_expr);
                }
                deferred = true;
                return error_expr();
            }
            let argument = binder.bind_argument_expression(expr);
            deferred |= !builtin && (has_callback_arm(&argument)
                || matches!(argument.kind, BoundExprKind::MethodGroup { .. }));
            argument
        });
        if deferred {
            pending.indices = syntax.to_vec();
        }
        (arguments, pending)
    }

    fn defer_index_argument(&self, value: &Expr) -> bool {
        (self.language_version >= LanguageVersion::CSharp2 && anonymous_method(value).is_some())
            || (self.language_version >= LanguageVersion::CSharp3 && callback_value(value))
            || (self.language_version >= LanguageVersion::CSharp9
                && !matches!(without_parentheses(value).kind, ExprKind::Conditional { .. })
                && needs_creation_target(value))
    }
}

impl IndexOperands {
    pub(super) fn index_error(&self, arguments: &[BoundExpr]) -> bool {
        arguments.iter().enumerate().any(|(i, argument)| {
            if !argument.ty.is_error() {
                return false;
            }
            self.indices.get(i).is_none_or(|index| {
                !callback_value(&index.value)
                    && anonymous_method(&index.value).is_none()
                    && !needs_creation_target(&index.value)
                    && !matches!(argument.kind, BoundExprKind::MethodGroup { .. })
            })
        })
    }

    pub(super) fn index_trials(
        &self,
        binder: &Binder,
        arguments: &[BoundExpr],
    ) -> Option<(CallTrials<'_>, WrittenArguments<'_>)> {
        if self.indices.is_empty() {
            return None;
        }
        let mut trials = CallTrials {
            site: CallSite::Indexer,
            ..CallTrials::default()
        };
        for (i, (index, argument)) in self.indices.iter().zip(arguments).enumerate() {
            if binder.defer_index_argument(&index.value) || has_callback_arm(argument) {
                trials.deferred.push((i, &index.value));
            } else if binder.language_version >= LanguageVersion::CSharp10
                && let Some(signature) = binder.group_signature(argument)
            {
                trials.groups.push((i, signature));
            }
        }
        Some((trials, argument_names(&self.indices)))
    }

    pub(super) fn missing_indexer(
        &self,
        binder: &Binder,
        ty: &TypeSymbol,
        span: Span,
    ) -> Diagnostic {
        if !self.indices.is_empty() {
            for (_, info) in binder.member_lookup_walk(&binder.lookup_type_of(ty), false) {
                if let Some(indexer) = info
                    .methods
                    .iter()
                    .find(|m| hiding::indexer_signature(m).is_some())
                {
                    return Diagnostic::new(
                        DiagnosticKind::NoOverloadForArgumentCount {
                            method: indexer.name.clone(),
                            count: self.indices.len() as u32,
                        },
                        span,
                    );
                }
            }
        }
        Diagnostic::new(
            DiagnosticKind::CannotIndex {
                type_name: ty.to_string().into(),
            },
            span,
        )
    }
}

impl CallTrials<'_> {
    /// An applicable indexer hides those on its bases. Unrelated
    /// interfaces can still contribute candidates (C# 3.0 spec, 7.5.6.2,
    /// Indexer access).
    pub(super) fn indexer_candidates(
        &self,
        binder: &mut Binder,
        tiers: Vec<(TypeSymbol, Vec<MethodSymbol>)>,
        interface: bool,
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
    ) -> (Vec<TypeSymbol>, Vec<MethodSymbol>) {
        let mut eligible = Vec::new();
        for (owner, methods) in &tiers {
            let applicable = self.applicable_members(binder, methods, arguments, names, &[]);
            if !applicable.is_empty() {
                if !interface {
                    return (Vec::new(), methods.clone());
                }
                eligible.push((
                    owner.clone(),
                    applicable.into_iter().map(|j| j.method.clone()).collect(),
                ));
            }
        }
        if !eligible.is_empty() {
            return binder
                .most_derived_interface_methods(eligible)
                .into_iter()
                .unzip();
        }
        (
            Vec::new(),
            tiers.into_iter().flat_map(|(_, methods)| methods).collect(),
        )
    }

    pub(super) fn resolve_indexer_arguments(
        &self,
        binder: &mut Binder,
        accessor: &str,
        receiver: &TypeSymbol,
        candidates: &[MethodSymbol],
        arguments: &mut [BoundExpr],
        names: &WrittenArguments<'_>,
        span: Span,
    ) -> Option<MethodSymbol> {
        let chosen = self.select(
            binder,
            accessor,
            receiver,
            candidates,
            arguments,
            names,
            &[],
            span,
        )?;
        self.bind_chosen(binder, accessor, chosen, arguments, names)
    }
}

const INFERRED_DELEGATE: &str = "<inferred delegate>";

fn inferred_delegate_type() -> TypeSymbol {
    TypeSymbol::Named([Box::from(INFERRED_DELEGATE)].into())
}

pub(super) fn is_inferred_delegate_type(ty: &TypeSymbol) -> bool {
    matches!(ty, TypeSymbol::Named(parts) if matches!(&**parts, [name] if &**name == INFERRED_DELEGATE))
}

/// Two functions can supply the same bound only when their signatures
/// agree up to variance (C# 10.0 proposal, Lambda improvements, Conversions).
#[derive(Clone, Debug, PartialEq, Eq)]
struct FunctionSignature {
    parameters: Vec<TypeSymbol>,
    modes: Vec<ParameterMode>,
    result: TypeSymbol,
}

impl FunctionSignature {
    fn fits(&self, target: &Self, binder: &Binder) -> bool {
        self.modes == target.modes
            && binder.delegate_signature_conversion(&self.result, &target.result)
            && self
                .parameters
                .iter()
                .zip(&target.parameters)
                .zip(&self.modes)
                .all(|((from, to), mode)| {
                    from == to
                        || (*mode == ParameterMode::Value
                            && binder.delegate_signature_conversion(to, from))
                })
    }
}

/// A function type converts to the delegate base classes and their interfaces
/// (C# 10.0 proposal, Lambda improvements, Conversions). A direct bound on a
/// method type parameter uses a private marker until lookup ends.
fn function_type_target(target: &TypeSymbol) -> bool {
    if is_system_object(target) {
        return true;
    }
    let TypeSymbol::Named(parts) = target else {
        return false;
    };
    match &**parts {
        [name] => &**name == INFERRED_DELEGATE,
        [ns, name] => {
            &**ns == "System" && matches!(&**name, "Delegate" | "MulticastDelegate" | "ICloneable")
        }
        [ns, runtime, serialization, name] => {
            &**ns == "System"
                && &**runtime == "Runtime"
                && &**serialization == "Serialization"
                && &**name == "ISerializable"
        }
        _ => false,
    }
}

/// Extract the argument before checking that it is a delegate. A type
/// named Expression in another namespace is an ordinary target
/// (C# 3.0 spec, 4.6, Expression tree types).
fn anonymous_tree_argument(target: &TypeSymbol) -> Option<&TypeSymbol> {
    let TypeSymbol::Instantiation { definition, arguments } = target else {
        return None;
    };
    if arguments.len() == 1
        && definition.iter().map(AsRef::as_ref).eq(["System", "Linq", "Expressions", "Expression"])
    {
        return arguments.first();
    }
    None
}

impl Binder {
    /// An anonymous method needs a compatible delegate (ECMA-334 4th ed
    /// 13.5, Anonymous method conversions). Its block cannot be converted
    /// to an expression tree (C# 3.0 spec, 7.14, Anonymous function expressions).
    pub(super) fn anonymous_target_error(&mut self, expr: &Expr, target: &TypeSymbol) -> BoundExpr {
        let tree_base = matches!(target, TypeSymbol::Named(parts)
            if matches!(&**parts, [system, linq, expressions, name]
                if &**system == "System" && &**linq == "Linq" && &**expressions == "Expressions"
                    && matches!(&**name, "Expression" | "LambdaExpression")));
        let kind = if let Some(argument) = anonymous_tree_argument(target) {
            if self.is_delegate_type(argument) && !is_delegate_base_class(argument) {
                DiagnosticKind::AnonymousMethodExpressionTree
            } else {
                DiagnosticKind::ExpressionTreeNeedsDelegate(self.short_type_display(argument))
            }
        } else if self.language_version >= LanguageVersion::CSharp10
            && (tree_base || function_type_target(target))
        {
            // An omitted signature supplies no parameter types for a natural
            // type (C# 10.0 proposal, Lambda improvements, Natural (function) type).
            if matches!(expr.kind, ExprKind::AnonymousMethod { parameters: None, .. }) {
                DiagnosticKind::LambdaTypeNotInferred
            } else if tree_base {
                DiagnosticKind::AnonymousMethodExpressionTree
            } else {
                self.gate_feature(Feature::InferredDelegateType, expr.span);
                return error_expr();
            }
        } else {
            DiagnosticKind::AnonymousMethodRangeOperand(self.short_type_display(target))
        };
        self.report(Diagnostic::new(kind, expr.span));
        error_expr()
    }
}

/// C# 3 and 4 test compatibility with the underlying delegate first
/// (C# 3.0 spec, 6.5, and C# 4.0 spec, 6.5, Anonymous function conversions).
/// They then check whether the body can be represented as a tree
/// (C# 3.0 spec, 4.6, and C# 4.0 spec, 4.6, Expression tree types).
/// The chosen conversion still uses the original parameter type.
fn anonymous_trial_target<'a>(version: LanguageVersion, value: &Expr, target: &'a TypeSymbol) -> &'a TypeSymbol {
    if matches!(version, LanguageVersion::CSharp3 | LanguageVersion::CSharp4)
        && anonymous_method(value).is_some()
        && let Some(delegate) = anonymous_tree_argument(target)
    {
        return delegate;
    }
    target
}

fn callback_parameter_list(value: &Expr) -> Option<Cow<'_, [LambdaParameter]>> {
    match &value.kind {
        ExprKind::Lambda { parameters, .. } => Some(Cow::Borrowed(parameters)),
        ExprKind::AnonymousMethod { parameters: Some(parameters), .. } => {
            Some(Cow::Owned(Binder::anonymous_parameters(parameters)))
        }
        _ => None,
    }
}

fn callback_body(value: &Expr) -> Option<AnonymousFunctionBody<'_>> {
    match &value.kind {
        ExprKind::Lambda { body, .. } => Some(AnonymousFunctionBody::Lambda(body)),
        ExprKind::AnonymousMethod { body, .. } => Some(AnonymousFunctionBody::Method(body)),
        _ => None,
    }
}

/// Only a lookup inside the function body depends on its target. An unknown
/// parameter type or a missing name in a sibling tuple element has its own
/// diagnostic even when the conversion fails.
fn callback_contains(syntax: &Expr, span: Span) -> bool {
    let value = without_parentheses(syntax);
    match &value.kind {
        ExprKind::Lambda { arrow, .. } => arrow.end <= span.start && span.end <= value.span.end,
        ExprKind::AnonymousMethod { body, .. } => body.span.start <= span.start && span.end <= body.span.end,
        ExprKind::Tuple { elements } => elements.iter().any(|e| callback_contains(&e.value, span)),
        _ => false,
    }
}

struct Trial<T = TypeSymbol, R = Conversion> {
    index: usize,
    target: T,
    result: Option<R>,
}

fn comparison_inputs(invoke: &MethodSymbol) -> Vec<TypeSymbol> {
    invoke.parameters.iter().map(|ty| match ty {
        TypeSymbol::ByRef(inner) => inner.as_ref().clone(),
        _ => ty.clone(),
    }).collect()
}

#[derive(Clone, Debug)]
enum Conversion {
    Applicable,
    FunctionType(FunctionSignature),
    Refused(Diagnostic),
    Invalid(Vec<Diagnostic>),
}

/// Each enclosing overload can ask the same question about a call inside a
/// lambda. Keep the answers for one outer call, including the final binding
/// of its arguments. The selected bodies still bind in the current scopes.
#[derive(Debug)]
pub(super) struct NestedTrials {
    floor: usize,
    first_read: Cell<usize>,
    pub(super) creation_spans: Vec<Span>,
    answers: BTreeMap<Span, Vec<NestedConversion>>,
    outputs: BTreeMap<Span, Vec<NestedConversion<Vec<TypeSymbol>, Option<TypeSymbol>>>>,
    exact_bodies: BTreeMap<Span, Vec<NestedConversion<TypeSymbol, bool>>>,
    exact_return: Option<TypeSymbol>,
}

#[derive(Debug)]
struct NestedConversion<T = TypeSymbol, R = Conversion> {
    target: T,
    scopes: Vec<BTreeMap<String, LocalDeclaration>>,
    first_read: usize,
    result: R,
}

impl NestedTrials {
    // A creation converts to every type before constructor lookup
    // (C# 9.0 proposal, Target-typed new, Specification). Mark only the
    // operands that take their target from this candidate. Other arguments
    // and the bodies of nested functions still need their own checks.
    fn record_creation_spans(&mut self, value: &Expr) {
        let value = without_parentheses(value);
        match &value.kind {
            ExprKind::ObjectCreation { target: None, .. } => self.creation_spans.push(value.span),
            ExprKind::Conditional { when_true, when_false, .. } => {
                self.record_creation_spans(when_true);
                self.record_creation_spans(when_false);
            }
            ExprKind::Tuple { elements } => {
                for element in elements {
                    self.record_creation_spans(&element.value);
                }
            }
            _ => {}
        }
    }

    /// Only scopes inside the outer call can vary between trials. Record
    /// the outermost one that supplies a type, even in a rejected overload.
    pub(super) fn note_scope(&self, depth: usize) {
        if depth >= self.floor {
            self.first_read.set(self.first_read.get().min(depth));
        }
    }
}

impl<T, R> NestedConversion<T, R> {
    /// The same syntax has the same parameter modifiers. An enclosing
    /// parameter can still acquire a different type from each overload
    /// (C# 3.0 spec, 6.5, Anonymous function conversions). Names matter
    /// even in scopes where the body never asks for a variable's type.
    fn matches(&self, scopes: &[BTreeMap<String, LocalDeclaration>], floor: usize) -> bool {
        self.scopes.len() == scopes.len()
            && self
                .scopes
                .iter()
                .zip(scopes)
                .enumerate()
                .all(|(i, (a, b))| {
                    if floor + i < self.first_read {
                        a.keys().eq(b.keys())
                    } else {
                        a == b
                    }
                })
    }
}

impl<'a> CallTrials<'a> {
    pub(super) fn set_invocation_receiver(
        &mut self,
        binder: &Binder,
        target: &Expr,
        callee: &BoundExpr,
        has_method_group: bool,
    ) {
        if binder.language_version >= LanguageVersion::CSharp7_3
            && (!self.is_empty() || has_method_group)
            && let Some(require_static) =
                binder.parameter_overload_receiver(without_parentheses(target), callee)
        {
            self.site = CallSite::Method { require_static };
        }
    }

    /// The static call has one extra argument at the front. Keep the
    /// original positions available if lookup has to report a failure.
    pub(super) fn with_receiver(&self) -> Self {
        Self {
            site: CallSite::Extension,
            deferred: self.deferred.iter().map(|&(i, expr)| (i + 1, expr)).collect(),
            groups: self.groups.iter().map(|(i, signature)| (i + 1, signature.clone())).collect(),
            inputs: self.inputs.iter().map(|(i, input)| (i + 1, input.clone())).collect(),
            ..Self::default()
        }
    }

    pub(super) fn is_extension(&self) -> bool {
        matches!(self.site, CallSite::Extension)
    }

    /// A value argument in a static call converts to the input parameter's
    /// type. Instance syntax has a separate receiver conversion (ECMA-334
    /// 7th ed 12.6.4.2, Applicable function member, and 12.8.9.3,
    /// Extension method invocations).
    pub(super) fn mapped_call<'m>(
        &self,
        method: &'m MethodSymbol,
        filled: &[Option<usize>],
        count: usize,
        normal: bool,
    ) -> Judged<'m> {
        let mut judged = Judged::mapped(method, filled, count, normal);
        if !self.is_extension()
            && let Some(index) = judged.input_receiver_argument()
            && let Some(TypeSymbol::ByRef(ty)) = judged.types.get(index)
        {
            judged.types[index] = (**ty).clone();
        }
        judged
    }

    /// Retain the index so the caller can recover both the declaring
    /// class and the open definition of a generic method.
    pub(super) fn resolve_extension(
        &self,
        binder: &mut Binder,
        name: &str,
        candidates: &[MethodSymbol],
        arguments: &mut [BoundExpr],
        names: &WrittenArguments<'_>,
        inferred: &[usize],
        span: Span,
    ) -> Option<(usize, MethodSymbol)> {
        let mut applicable = self.applicable_members(binder, candidates, arguments, names, inferred);
        // Compare conversions to the receiver's type. Keep its passing
        // mode on the method for tie breaking and emission (ECMA-334
        // 7th ed 12.6.4.3, Better function member).
        for candidate in &mut applicable {
            if let TypeSymbol::ByRef(ty) = &candidate.types[0] {
                candidate.types[0] = (**ty).clone();
            }
        }
        let chosen = self.rank(binder, name, applicable, arguments, names, span)?;
        let index = candidates.iter().position(|method| core::ptr::eq(method, chosen.method))?;
        let method = self.bind_chosen(binder, name, chosen, arguments, names)?;
        Some((index, method))
    }

    pub(super) fn is_element(&self) -> bool {
        matches!(self.site, CallSite::Indexer | CallSite::Collection(..))
    }

    /// An element supplies positional arguments to Add. Lookup stops at
    /// the first class with an applicable method, so it needs the same
    /// conversion trials as an ordinary invocation (C# 3.0 spec, 7.5.10.3,
    /// Collection initializers, and 7.5.5.1, Method invocations).
    pub(super) fn resolve_element_add(
        mut self,
        binder: &mut Binder,
        target: &'a TypeSymbol,
        values: &[Expr],
        arguments: &mut [BoundExpr],
        group_output: bool,
        span: Span,
    ) -> Option<(MethodReference, Vec<(TypeSymbol, DefaultLiteral)>, bool)> {
        self.site = CallSite::Collection(target, span);
        let syntax: Vec<_> = values.iter().cloned().map(Argument::positional).collect();
        let names = argument_names(&syntax);
        let types: Vec<_> = arguments.iter().map(argument_type).collect();
        let inference = InferenceArguments {
            types: &types,
            names: &names,
            arguments,
            group_output,
            static_import: false,
            inferred_out: &[],
            trials: &self,
        };
        let lookup = |binder: &mut Binder| {
            binder.invocation_candidates(
                target,
                "Add",
                &[],
                &inference,
                span,
                |_| Some(false),
                |binder, method| {
                    // Test the receiver before removing base methods
                    // (ECMA-334 7th ed 12.6.4.2, Applicable function member,
                    // and 12.8.9.2, Method invocations).
                    if method.is_static && binder.language_version == LanguageVersion::CSharp7_3 {
                        return false;
                    }
                    binder
                        .judge_call(method, arguments, &names, &[], &self)
                        .is_some()
                },
            )
        };
        let set = match self.candidates(binder, arguments, &names, &[], lookup) {
            Ok(set) => set,
            Err(kind) => {
                binder.report(Diagnostic::new(kind, span));
                return None;
            }
        };
        let method = self.resolve(binder, "Add", target, &set, arguments, &names, &[], span)?;
        let declaring = set
            .interface_owners
            .iter()
            .enumerate()
            .find(|(i, _)| set.candidates[*i] == method)
            .map_or_else(
                || binder.invocation_declaring_type(target, &method),
                |(_, owner)| owner.clone(),
            );
        let instantiation = binder.instantiation_of(&method, &set, target, span, span);
        Some(binder.collection_add_reference(method, declaring, instantiation, arguments.len()))
    }

    pub(super) fn report_invalid_add(&self, binder: &mut Binder, method: &MethodSymbol) {
        if let CallSite::Collection(target, span) = self.site {
            let declaring = binder.method_declaring_type(target, method);
            let member = qualified_method_with_modes(&declaring, "Add", method);
            binder.report(Diagnostic::new(
                DiagnosticKind::InvalidCollectionArguments(member),
                span,
            ));
        }
    }

    pub(super) fn with_nested_trials<T>(
        &self,
        binder: &mut Binder,
        bind: impl FnOnce(&mut Binder) -> T,
    ) -> T {
        if binder.nested_trials.is_some() {
            return bind(binder);
        }
        binder.nested_trials = Some(self.nested.take().unwrap_or_else(|| NestedTrials {
            floor: binder.scopes.len(),
            first_read: Cell::new(usize::MAX),
            creation_spans: Vec::new(),
            answers: BTreeMap::new(),
            outputs: BTreeMap::new(),
            exact_bodies: BTreeMap::new(),
            exact_return: None,
        }));
        let result = bind(binder);
        self.nested.set(binder.nested_trials.take());
        result
    }

    pub(super) fn bind_argument(
        &mut self,
        binder: &mut Binder,
        index: usize,
        value: &'a Expr,
    ) -> BoundExpr {
        if binder.language_version >= LanguageVersion::CSharp9
            && let ExprKind::RefArgument { operand, .. } = &value.kind
            && target_typed_creation(operand)
        {
            binder.report(Diagnostic::new(
                DiagnosticKind::RefOperandNotAssignable,
                without_parentheses(operand).span,
            ));
            return error_expr();
        }
        if !matches!(without_parentheses(value).kind, ExprKind::Conditional { .. })
            && ((binder.language_version >= LanguageVersion::CSharp2 && anonymous_method(value).is_some())
                || (binder.language_version >= LanguageVersion::CSharp9 && needs_creation_target(value))
                || (binder.language_version >= LanguageVersion::CSharp3 && binder.needs_callback_target(value)))
        {
            self.deferred.push((index, value));
            if let Some(function) = anonymous_function(value) {
                let inputs = Self::anonymous_inputs(binder, function);
                self.inputs.push((index, inputs));
            }
            // The placeholder contributes no input type. Only a deferred index
            // can stand for a successful conversion in place of this error.
            error_expr()
        } else {
            let argument = binder.bind_argument_value(value);
            if has_callback_arm(&argument) {
                self.deferred.push((index, value));
            } else if binder.language_version >= LanguageVersion::CSharp10
                && let Some(signature) = binder.group_signature(&argument)
            {
                self.groups.push((index, signature));
            }
            argument
        }
    }

    /// Keep omission separate from a written empty list. The delegate
    /// determines the arity only for the omitted list (ECMA-334 4th ed
    /// 13.5, Anonymous method conversions).
    fn anonymous_inputs(binder: &mut Binder, function: &Expr) -> LambdaInputs {
        let Some(parameters) = callback_parameter_list(function) else {
            return LambdaInputs::Omitted;
        };
        if parameters.iter().any(|p| p.ty.is_none()) {
            return LambdaInputs::Implicit(parameters.len());
        }
        if parameters.is_empty() {
            return LambdaInputs::Explicit(Vec::new());
        }
        let mark = binder.diagnostics.len();
        let types = binder.with_call_probe(|binder| {
            parameters.iter().map(|p| binder.resolve_type_ref(p.ty.as_ref().unwrap())).collect()
        });
        binder.diagnostics.truncate(mark);
        LambdaInputs::Explicit(types)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.deferred.is_empty() && self.groups.is_empty()
    }

    /// Keep the conditions of a failed call for flow analysis. A conditional
    /// argument already has a bound condition. Within a deferred tuple only
    /// the discarded trials have bound it.
    pub(super) fn recover_conditions(&self, binder: &mut Binder, arguments: &mut [BoundExpr]) -> bool {
        if arguments.iter().enumerate().any(|(i, argument)| {
            !self.pending(i) && matches!(argument.kind, BoundExprKind::Error)
        }) {
            // A failed argument can stop lookup before any conversion is tried.
            self.report_parameter_errors(binder);
            self.report_unbound_names(binder);
        }
        let mut keep = arguments.iter().any(has_callback_arm);
        for &(index, value) in &self.deferred {
            let ExprKind::Tuple { elements } = &without_parentheses(value).kind else {
                continue;
            };
            let mut conditions = Vec::new();
            for element in elements {
                let expr = without_parentheses(&element.value);
                if let ExprKind::Conditional { condition, .. } = &expr.kind
                    && binder.needs_callback_target(expr)
                {
                    conditions.push(binder.bind_condition(condition));
                }
            }
            if !conditions.is_empty() {
                arguments[index] = Binder::spilling(error_expr(), conditions);
                keep = true;
            }
        }
        keep
    }

    pub(super) fn has_deferred(&self) -> bool {
        !self.deferred.is_empty()
    }

    pub(super) fn pending(&self, index: usize) -> bool {
        self.deferred.iter().any(|&(slot, _)| slot == index)
    }

    pub(super) fn lambda_inputs(&self, index: usize) -> Option<&LambdaInputs> {
        self.inputs.iter().find(|(i, _)| *i == index).map(|(_, inputs)| inputs)
    }

    pub(super) fn anonymous_tree_delegate<'t>(&self, index: usize, target: &'t TypeSymbol) -> Option<&'t TypeSymbol> {
        let delegate = anonymous_tree_argument(target)?;
        let (_, value) = self.deferred.iter().find(|(i, _)| *i == index)?;
        anonymous_method(value).map(|_| delegate)
    }

    // An unanswered question triggers another lookup. A body with no
    // inferred return type is a complete answer and needs no retry.
    pub(super) fn output_type(&self, index: usize, inputs: Vec<TypeSymbol>) -> Option<Option<TypeSymbol>> {
        let mut outputs = self.outputs.borrow_mut();
        if let Some(trial) = outputs.iter().find(|t| t.index == index && t.target == inputs) {
            return trial.result.clone();
        }
        outputs.push(Trial { index, target: inputs, result: None });
        None
    }

    fn pending_function(&self, index: usize) -> bool {
        self.groups.iter().any(|(i, _)| *i == index)
            || self.deferred.iter().any(|&(slot, expr)| slot == index && !needs_creation_target(expr))
    }

    pub(super) fn uses_function_type(&self, index: usize, target: &TypeSymbol) -> bool {
        function_type_target(target) && self.pending_function(index)
    }

    /// Other bounds take precedence over function types (C# 10.0 proposal,
    /// Lambda improvements, Fixing). Only retry failed inference for a direct
    /// bound on a method type parameter. The result can stop lookup, but it
    /// cannot supply an emitted method or a type argument for constraint checks.
    pub(super) fn infer_with_delegates(
        &self,
        binder: &Binder,
        method: &MethodSymbol,
        inference: &InferenceArguments<'_>,
    ) -> Option<MethodSymbol> {
        if binder.language_version < LanguageVersion::CSharp10 || self.is_empty() {
            return None;
        }
        let filled = map_arguments(method, inference.names)?;
        let mut types = inference.types.to_vec();
        let mut bounds = Vec::new();
        let marker = inferred_delegate_type();
        for (slot, index) in filled.iter().enumerate() {
            let Some(index) = *index else { continue };
            if !self.pending_function(index) {
                continue;
            }
            let parameter = method
                .parameters
                .get(slot)
                .or_else(|| method.parameters.last())?;
            let parameter = match parameter {
                TypeSymbol::Array { element, rank: 1 }
                    if method.is_params && slot + 1 >= method.parameters.len() =>
                {
                    element
                }
                other => other,
            };
            if let TypeSymbol::Parameter(p) = parameter
                && method.type_parameters.contains(p)
            {
                types[index] = marker.clone();
                bounds.push((p.as_ref(), index));
            }
        }
        if bounds.is_empty() {
            return None;
        }
        let retry = InferenceArguments { types: &types, ..*inference };
        let inferred = retry.infer_for(binder, method, Some(&filled))?;
        let closed = method.instantiate(&inferred)?;
        // Keep the marker out of diagnostics. A failed trial must leave the
        // original method available for the inference error.
        let judged = binder.judge_call(
            &closed,
            inference.arguments,
            inference.names,
            inference.inferred_out,
            self,
        )?;
        if !bounds
            .iter()
            .any(|(_, index)| judged.types[*index] == marker)
        {
            return None;
        }
        let trials = self.trials.borrow();
        let signature = |index: usize| {
            self.groups
                .iter()
                .find(|(i, _)| *i == index)
                .map(|(_, group)| group)
                .or_else(|| {
                    trials.iter().find_map(|trial| {
                        if trial.index == index
                            && trial.target == judged.types[index]
                            && let Some(Conversion::FunctionType(signature)) = &trial.result
                        {
                            Some(signature)
                        } else {
                            None
                        }
                    })
                })
        };
        for variable in &method.type_parameters {
            let functions: Vec<_> = bounds
                .iter()
                .filter(|(p, _)| *p == variable)
                .map(|(_, index)| signature(*index))
                .collect::<Option<_>>()?;
            if !functions.is_empty()
                && !functions
                    .iter()
                    .any(|target| functions.iter().all(|f| f.fits(target, binder)))
            {
                return None;
            }
        }
        Some(closed)
    }

    /// Lookup has only a shared borrow of the binder. Record a question for
    /// each new pair and let the caller repeat lookup when it has the answers.
    pub(super) fn applicable(&self, parameters: &[TypeSymbol]) -> bool {
        if !self.has_deferred() {
            return true;
        }
        let mut trials = self.trials.borrow_mut();
        let mut matches = true;
        for &(index, value) in &self.deferred {
            let target = &parameters[index];
            if matches!(target, TypeSymbol::ByRef(_)) {
                return false;
            }
            // An implicit object creation converts to every type. Check the
            // constructor only after choosing the member (C# 9.0 proposal,
            // Target-typed new, Specification).
            if target_typed_creation(value) {
                continue;
            }
            if let Some(trial) = trials
                .iter()
                .find(|t| t.index == index && t.target == *target)
            {
                // A limitation of the emitter cannot make lookup skip an
                // otherwise applicable method and choose a base member.
                matches &= matches!(
                    trial.result,
                    Some(
                        Conversion::Applicable
                            | Conversion::FunctionType(_)
                            | Conversion::Refused(_)
                    )
                );
            } else {
                trials.push(Trial {
                    index,
                    target: target.clone(),
                    result: None,
                });
                matches = false;
            }
        }
        matches
    }

    pub(super) fn candidates(
        &self,
        binder: &mut Binder,
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
        inferred: &[usize],
        lookup: impl Fn(&mut Binder) -> Result<CandidateSet, DiagnosticKind>,
    ) -> Result<CandidateSet, DiagnosticKind> {
        let lookup = |binder: &mut Binder| {
            let mut set = lookup(binder)?;
            let applies = |method: &MethodSymbol| {
                binder.judge_call(method, arguments, names, inferred, self).is_some()
            };
            if binder.language_version >= LanguageVersion::CSharp8 {
                set.exclude_inferred_pointers(applies);
            }
            if let Some(pointer) = set.failed_pointer.take()
                && !set.candidates.iter().any(applies)
            {
                return Err(DiagnosticKind::PointerTypeArgument(pointer));
            }
            Ok(set)
        };
        if !self.has_deferred() {
            return lookup(binder);
        }
        self.probe_until_ready(binder, arguments, names, |binder| {
            let found = lookup(binder);
            if let Ok(set) = &found {
                // Lookup can stop at the first applicable member of a type.
                // Ranking needs every member of that set.
                for method in &set.candidates {
                    binder.judge_call(method, arguments, names, inferred, self);
                }
            }
            found
        })
    }

    /// Each retry answers at least one new question about a conversion.
    /// Discard diagnostics from a choice made without all the answers.
    fn probe_until_ready<T>(
        &self,
        binder: &mut Binder,
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
        lookup: impl Fn(&mut Binder) -> T,
    ) -> T {
        let before = binder.diagnostics.len();
        loop {
            let found = lookup(binder);
            let mut trials = self.trials.borrow_mut();
            let mut requests = trials
                .iter_mut()
                .filter(|trial| trial.result.is_none())
                .peekable();
            let mut outputs = self.outputs.borrow_mut();
            let mut results = outputs.iter_mut().filter(|t| t.result.is_none()).peekable();
            if requests.peek().is_none() && results.peek().is_none() {
                return found;
            }
            binder.diagnostics.truncate(before);
            self.with_nested_trials(binder, |binder| {
                for request in results {
                    let value = &names.syntax[request.index].value;
                    request.result = Some(binder.probe_output(value, &request.target));
                }
                for request in requests {
                    let value = &names.syntax[request.index].value;
                    let argument = &arguments[request.index];
                    let trials = binder.nested_trials.as_mut().unwrap();
                    let start = trials.creation_spans.len();
                    if binder.language_version >= LanguageVersion::CSharp9 {
                        trials.record_creation_spans(value);
                    }
                    request.result = Some(if has_callback_arm(argument) {
                        binder.check_conditional_conversion(argument, value, &request.target)
                    } else {
                        binder.probe_conversion(value, &request.target)
                    });
                    binder.nested_trials.as_mut().unwrap().creation_spans.truncate(start);
                }
            });
        }
    }

    pub(super) fn resolve(
        &self,
        binder: &mut Binder,
        name: &str,
        declaring: &TypeSymbol,
        set: &CandidateSet,
        arguments: &mut [BoundExpr],
        names: &WrittenArguments<'_>,
        inferred: &[usize],
        span: Span,
    ) -> Option<MethodSymbol> {
        if set.candidates.is_empty()
            && let Some(method) = set.uninferable.first()
        {
            if !self.report_unbound_errors(binder) {
                binder.report_failed_inference(declaring, method, span);
            }
            return None;
        }
        let chosen = self.select(
            binder,
            name,
            declaring,
            &set.candidates,
            arguments,
            names,
            inferred,
            span,
        )?;
        let input = chosen.input_receiver_argument();
        let method = if self.has_deferred() {
            self.bind_chosen(binder, name, chosen, arguments, names)?
        } else {
            chosen.method.clone()
        };
        // Take the address after conversion. An identity conversion keeps
        // the variable itself, while a converted value needs a temporary
        // (ECMA-334 7th ed 12.6.2.3, Run-time evaluation of argument lists).
        if let Some(index) = input
            && let TypeSymbol::ByRef(ty) = &method.parameters[0]
        {
            let value = core::mem::replace(&mut arguments[index], error_expr());
            let operand = binder.convert(value, ty);
            arguments[index] = BoundExpr {
                ty: operand.ty.clone(),
                kind: BoundExprKind::Ref { out: false, operand: Box::new(operand) },
            };
        }
        Some(method)
    }

    fn bind_chosen(
        &self,
        binder: &mut Binder,
        name: &str,
        chosen: Judged<'_>,
        arguments: &mut [BoundExpr],
        names: &WrittenArguments<'_>,
    ) -> Option<MethodSymbol> {
        if binder.check_named_arguments(name, chosen.method, names, arguments.len()) {
            return None;
        }
        if !self.has_deferred() {
            return Some(chosen.method.clone());
        }
        // Even named arguments are evaluated from left to right (C# 4.0
        // spec, 7.5.1.2, Run-time evaluation of argument lists). Bind the
        // chosen bodies in that order before spilling, reordering or packing
        // arguments into an array.
        self.with_nested_trials(binder, |binder| {
            for &(index, value) in &self.deferred {
                let target = &chosen.types[index];
                arguments[index] = if has_callback_arm(&arguments[index]) {
                    let bound = core::mem::replace(&mut arguments[index], error_expr());
                    binder.finish_typeless(bound, value, target)
                } else {
                    binder.bind_target_typed(value, target)?
                };
            }
            Some(chosen.method.clone())
        })
    }

    pub(super) fn select<'m>(
        &self,
        binder: &mut Binder,
        name: &str,
        declaring: &TypeSymbol,
        candidates: &'m [MethodSymbol],
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
        inferred: &[usize],
        span: Span,
    ) -> Option<Judged<'m>> {
        let mut applicable = self.applicable_members(binder, candidates, arguments, names, inferred);
        if applicable.is_empty() {
            if !inferred.is_empty()
                && let Some(first) = candidates.first()
                && candidates.iter().all(|m| method_group::misplaced_name(m, names))
                && binder.check_named_arguments(name, first, names, names.len())
            {
                return None;
            }
            if let CallSite::Collection(..) = self.site
                && let Some(method) = candidates
                    .iter()
                    .find(|m| m.accepts_argument_count(arguments.len()))
                && method.parameters.iter().enumerate().any(|(i, p)| {
                    matches!(p, TypeSymbol::ByRef(_)) && method.parameter_mode(i) != Some(ParameterMode::In)
                })
            {
                let owner = binder.method_declaring_type(declaring, method);
                let member = qualified_method_with_modes(&owner, name, method);
                binder.report(Diagnostic::new(
                    DiagnosticKind::ByRefCollectionAdd(member),
                    span,
                ));
                return None;
            }
            if !self.is_extension() && self.report_input_arguments(binder, candidates, arguments, names) {
                return None;
            }
            if !self.has_deferred()
                || !self.report_failure(binder, candidates, arguments, names, span)
            {
                binder.report_method_group_call_failure(
                    name, declaring, candidates, arguments, names, inferred, self, span,
                );
            }
            return None;
        }
        // Check the receiver before ranking conversions (ECMA-334 7th ed
        // 12.6.4.2, Applicable function member). If no method fits the
        // receiver, keep the candidates for the receiver diagnostic.
        let required = match self.site {
            CallSite::Method { require_static } => Some(require_static),
            CallSite::Collection(..) if binder.language_version >= LanguageVersion::CSharp7_3 => Some(false),
            _ => None,
        };
        if let Some(is_static) = required
            && applicable.iter().any(|candidate| candidate.method.is_static == is_static)
        {
            applicable.retain(|candidate| candidate.method.is_static == is_static);
        }
        let judged = self.rank(binder, name, applicable, arguments, names, span)?;
        let declaring_type = binder.method_declaring_type(declaring, judged.method);
        if let CallSite::Collection(..) = self.site
            && judged.method.is_static
            && binder.is_accessible(&declaring_type, judged.method.accessibility)
        {
            let member = qualified_method_with_modes(&declaring_type, name, judged.method);
            binder.report(Diagnostic::new(
                DiagnosticKind::StaticCollectionAdd(member),
                span,
            ));
            return None;
        }
        binder.check_accessible(&declaring_type, judged.method.accessibility, name, span);
        Some(judged)
    }

    /// Reports each argument whose mode or type does not fit an input parameter, and each one written
    /// with `in` that another parameter takes. An argument that waits for its parameter and a method
    /// group have no type to name in a mismatch, so their places are left out.
    fn report_input_arguments(
        &self,
        binder: &mut Binder,
        candidates: &[MethodSymbol],
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
    ) -> bool {
        let mut facts = binder.written_argument_facts(arguments, names.syntax);
        if !facts.iter().any(|fact| fact.mode == ParameterMode::In)
            && !candidates.iter().any(|m| m.signature_parameter_modes().any(|mode| mode == ParameterMode::In))
        {
            return false;
        }
        for (index, (argument, fact)) in arguments.iter().zip(&mut facts).enumerate() {
            if self.pending(index) || matches!(argument.kind, BoundExprKind::MethodGroup { .. }) {
                fact.span = None;
            }
        }
        let types: Vec<_> = arguments.iter().map(argument_type).collect();
        binder.report_input_mismatch(candidates, &types, &facts, names)
    }

    fn applicable_members<'m>(
        &self,
        binder: &mut Binder,
        candidates: &'m [MethodSymbol],
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
        inferred: &[usize],
    ) -> Vec<Judged<'m>> {
        self.probe_until_ready(binder, arguments, names, |binder| {
            let mut applicable: Vec<_> = candidates
                .iter()
                .filter_map(|method| binder.judge_call(method, arguments, names, inferred, self))
                .collect();
            // If every conversion needs an unavailable receiver, keep the targets
            // for check_assignable to diagnose at the written method names.
            if applicable.is_empty() && arguments.iter().any(|a| binder.initializer_needs_static_method(a)) {
                applicable.extend(candidates.iter().filter_map(|method| {
                    binder.judge_method_group_arguments(method, arguments, names, inferred, self, true)
                }));
            }
            applicable
        })
    }

    fn best_candidate(
        &self,
        binder: &mut Binder,
        applicable: &[Judged<'_>],
        arguments: &[BoundExpr],
    ) -> Option<usize> {
        let version = binder.language_version;
        applicable.iter().position(|candidate| {
            applicable.iter().all(|other| {
                core::ptr::eq(candidate, other)
                    || candidate.is_better_by_priority(other, arguments.len(), version, |index, p, q| {
                        if let Some((_, value)) = self.deferred.iter().find(|(i, _)| *i == index)
                            && let Some(lambda) = anonymous_function(value)
                        {
                            if version >= LanguageVersion::CSharp6 {
                                return self.compare_exact_conversions(binder, index, lambda, p, q);
                            }
                            (self.better_lambda_conversion(binder, index, lambda, p, q), false)
                        } else {
                            (binder.compare_group_argument(&arguments[index], p, q), false)
                        }
                    })
                    // Prefer a value to an input only after the other
                    // tie breakers (ECMA-334 7th ed 12.6.4.4, Better
                    // parameter-passing mode).
                    || other.input_receiver_argument().is_some_and(|index| {
                        let slot = candidate.parameter_order[index];
                        candidate.method.parameter_mode(slot) == Some(ParameterMode::Value)
                            && candidate.types == other.types
                            && !other.is_better_by(candidate, arguments.len(), version, |_, _, _| Better::Neither)
                    })
            })
        })
    }

    /// Reuse a result from inference when the same input types occur
    /// in overload resolution. A missing result is also worth caching.
    fn comparison_output(
        &self,
        binder: &mut Binder,
        index: usize,
        lambda: &Expr,
        invoke: &MethodSymbol,
    ) -> Option<TypeSymbol> {
        let inputs = comparison_inputs(invoke);
        let mut outputs = self.outputs.borrow_mut();
        if let Some(trial) = outputs.iter().find(|t| t.index == index && t.target == inputs) {
            return trial.result.clone().flatten();
        }
        let result = self.with_nested_trials(binder, |b| b.probe_output(lambda, &inputs));
        outputs.push(Trial { index, target: inputs, result: Some(result.clone()) });
        result
    }

    /// Test each delegate in its own parameter context before comparing
    /// the targets (ECMA-334 6th ed 11.6.4.4, Better conversion from
    /// expression).
    fn compare_exact_conversions(
        &self,
        binder: &mut Binder,
        index: usize,
        lambda: &Expr,
        p: &TypeSymbol,
        q: &TypeSymbol,
    ) -> (Better, bool) {
        if let (Some(first), Some(second)) = (
            binder.delegate_invoke_signature(p),
            binder.delegate_invoke_signature(q),
        ) {
            let left = self.exact_lambda_match(binder, index, lambda, p, &first);
            let right = self.exact_lambda_match(binder, index, lambda, q, &second);
            if left != right {
                let fallback = binder.language_version >= LanguageVersion::CSharp8
                    && first.parameters != second.parameters;
                return (if left { Better::First } else { Better::Second }, fallback);
            }
        }
        (better_target(binder, p, q, binder.language_version), false)
    }

    fn exact_lambda_match(
        &self,
        binder: &mut Binder,
        index: usize,
        lambda: &Expr,
        target: &TypeSymbol,
        invoke: &MethodSymbol,
    ) -> bool {
        !invoke.return_type.is_void()
            && (self.comparison_output(binder, index, lambda, invoke).as_ref() == Some(&invoke.return_type)
                || self.with_nested_trials(binder, |b| b.exact_body_match(lambda, target, invoke)))
    }

    /// C# 3.0 spec, 7.4.3.3, Better conversion from expression, compares
    /// the conversions of the inferred result for identical parameter
    /// lists. C# 4.0 spec, 7.5.3.3, Better conversion from expression,
    /// also compares the delegates themselves and allows a preference
    /// for a value over void without an inferred result.
    fn better_lambda_conversion(
        &self,
        binder: &mut Binder,
        index: usize,
        lambda: &Expr,
        p: &TypeSymbol,
        q: &TypeSymbol,
    ) -> Better {
        let version = binder.language_version;
        // C# 2 compares the targets without a preference based on the
        // return type (ECMA-334 4th ed 14.4.2.3, Better conversion).
        if version == LanguageVersion::CSharp2 {
            return better_target(binder, p, q, version);
        }
        if version >= LanguageVersion::CSharp4 {
            let target = better_target(binder, p, q, version);
            if target != Better::Neither {
                return target;
            }
        }
        let (Some(first), Some(second)) = (
            binder.delegate_invoke_signature(anonymous_trial_target(version, lambda, p)),
            binder.delegate_invoke_signature(anonymous_trial_target(version, lambda, q)),
        ) else {
            return Better::Neither;
        };
        let (left, right) = (&first.return_type, &second.return_type);
        if left == right || first.parameters != second.parameters
            || !first.signature_parameter_modes().eq(second.signature_parameter_modes())
        {
            return Better::Neither;
        }
        if left.is_void() || right.is_void() {
            if version == LanguageVersion::CSharp3
                && self.comparison_output(binder, index, lambda, &first).is_none()
            {
                return Better::Neither;
            }
            return if left.is_void() { Better::Second } else { Better::First };
        }
        let Some(result) = self.comparison_output(binder, index, lambda, &first) else {
            return Better::Neither;
        };
        // For an async lambda, also compare the values carried by the
        // tasks (ECMA-334 5th ed 12.6.4.4, Better conversion from expression).
        if version == LanguageVersion::CSharp5
            && matches!(lambda.kind, ExprKind::Lambda { is_async: true, .. })
            && let (Some(x), Some(y), Some(z)) =
                (task_result(&result), task_result(left), task_result(right))
        {
            return better_conversion(binder, x, y, z, version);
        }
        better_conversion(binder, &result, left, right, version)
    }

    fn rank<'m>(
        &self,
        binder: &mut Binder,
        name: &str,
        mut applicable: Vec<Judged<'m>>,
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
        span: Span,
    ) -> Option<Judged<'m>> {
        // This preference applies within the chosen set. Applying it before
        // lookup ends could silently choose a method on a base class instead
        // (C# 10.0 proposal, Lambda improvements, Overload resolution).
        let mut inferred_argument = None;
        applicable.retain(|candidate| {
            for (index, target) in candidate.types.iter().enumerate() {
                if self.uses_function_type(index, target) {
                    inferred_argument.get_or_insert(index);
                    return false;
                }
            }
            true
        });
        if applicable.is_empty()
            && let Some(index) = inferred_argument
        {
            binder.gate_feature(
                Feature::InferredDelegateType,
                names.syntax[index].value.span,
            );
            return None;
        }
        if let Some(index) = self.best_candidate(binder, &applicable, arguments) {
            let judged = applicable.swap_remove(index);
            let facts = binder.written_argument_facts(arguments, names.syntax);
            for (i, ((argument, target), written)) in arguments
                .iter()
                .zip(&judged.types)
                .zip(names.syntax)
                .enumerate()
            {
                // The receiver gets its own conversion after selection.
                if i == 0 && self.is_extension() {
                    continue;
                }
                // An input parameter takes a variable or a converted value (ECMA-334 7th ed
                // 12.6.2.3, Run-time evaluation of argument lists).
                if let TypeSymbol::ByRef(element) = target
                    && judged.method.parameter_mode(judged.parameter_order[i]) == Some(ParameterMode::In)
                {
                    let fact = &facts[i];
                    binder.input_call_sites(argument, fact);
                    if fact.mode == ParameterMode::Value && !self.pending(i) {
                        binder.warn_operator_input(argument, target, fact.span.unwrap_or(span));
                        binder.check_assignable(argument, element, span);
                    }
                }
                if !self.pending(i) && !matches!(target, TypeSymbol::ByRef(_)) {
                    let span = if self.is_element() {
                        written.value.span
                    } else {
                        span
                    };
                    binder.with_delegate_conversion_span(span, Some(&written.value), |binder| {
                        binder.check_assignable(argument, target, span)
                    });
                }
            }
            return Some(judged);
        }
        let trials = self.trials.borrow();
        let refusal = trials.iter().find_map(|trial| match &trial.result {
            Some(Conversion::Refused(diagnostic))
                if applicable
                    .iter()
                    .any(|candidate| candidate.types[trial.index] == trial.target) =>
            {
                Some(diagnostic.clone())
            }
            _ => None,
        });
        binder.report(refusal.unwrap_or_else(|| {
            Diagnostic::new(
                DiagnosticKind::AmbiguousCall {
                    method: name.into(),
                },
                span,
            )
        }));
        None
    }

    pub(super) fn report_failure(
        &self,
        binder: &mut Binder,
        candidates: &[MethodSymbol],
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
        span: Span,
    ) -> bool {
        // An input can take a value without a modifier. Diagnose the
        // mapped arguments instead of comparing their positions (ECMA-334
        // 7th ed 15.6.2.3, Input parameters).
        if !self.is_extension() && candidates.iter().any(Binder::has_input_receiver) {
            return self.report_conversion_errors(binder, candidates, names)
                || self.report_unbound_errors(binder);
        }
        let mut types: Vec<_> = arguments.iter().map(argument_type).collect();
        // The receiver's mode is implicit. A missing modifier can only
        // belong to a written argument (ECMA-334 7th ed 15.6.10, Extension methods).
        if self.is_extension()
            && let Some(first @ TypeSymbol::ByRef(_)) = candidates.first().and_then(|m| m.parameters.first())
        {
            types[0] = first.clone();
        }
        if let Some(kind) = binder.modifier_mismatch(candidates, &types, arguments) {
            // The modifier check compares positions. A named argument maps
            // by name (C# 4.0 spec, 7.5.1.1, Corresponding parameters), so
            // prefer the conversion error for the mapped parameter.
            if (names.iter().any(Option::is_some)
                || matches!(&kind, DiagnosticKind::ArgumentModeRequired { index, .. }
                    if target_typed_creation(&names.syntax[*index as usize - 1].value)))
                && self.report_conversion_errors(binder, candidates, names)
            {
                return true;
            }
            binder.report(Diagnostic::new(kind, span));
            return true;
        }
        self.report_conversion_errors(binder, candidates, names)
            || self.report_unbound_errors(binder)
    }

    fn report_unbound_errors(&self, binder: &mut Binder) -> bool {
        if !self.report_parameter_errors(binder) {
            return false;
        }
        if !matches!(self.site, CallSite::Indexer) {
            self.report_unbound_names(binder);
        }
        true
    }

    /// When lookup stops before a delegate is available, keep the parameters
    /// in scope so that only independent name errors escape the trial.
    fn report_unbound_names(&self, binder: &mut Binder) {
        use AnonymousFunctionBody::{Lambda, Method};
        for &(index, value) in &self.deferred {
            let Some(lambda) = anonymous_function(value) else {
                continue;
            };
            let Some(body) = callback_body(lambda) else {
                continue;
            };
            let unknown;
            let inputs: &[TypeSymbol] = match self.lambda_inputs(index) {
                Some(LambdaInputs::Omitted) => &[],
                Some(LambdaInputs::Explicit(types)) => types,
                Some(LambdaInputs::Implicit(count)) => {
                    unknown = alloc::vec![TypeSymbol::Error; *count];
                    &unknown
                }
                None => continue,
            };
            let mark = binder.diagnostics.len();
            binder.with_call_probe(|b| {
                if b.enter_output_scope(lambda, Some(inputs), true).is_none() {
                    return;
                }
                match body {
                    Lambda(LambdaBody::Expression(expr)) => {
                        b.bind_expression(expr);
                    }
                    Lambda(LambdaBody::Block(block)) | Method(block) => {
                        b.merge_next_scope_into_current();
                        b.bind_statement(block);
                    }
                }
            });
            let errors = binder.diagnostics.split_off(mark);
            binder.diagnostics.extend(errors.into_iter().filter(|d| matches!(
                d.kind,
                DiagnosticKind::NameNotFound { .. }
                    | DiagnosticKind::MemberNotFound { .. }
                    | DiagnosticKind::TypeNotFound { .. }
            )));
        }
    }

    /// A lambda's written parameter types do not depend on a delegate
    /// (C# 3.0 spec, 7.14, Anonymous function expressions). When no trial
    /// reaches the signature, report errors in those types here. An unknown
    /// parameter type can itself explain why the call failed.
    fn report_parameter_errors(&self, binder: &mut Binder) -> bool {
        let mut unresolved = false;
        for &(_, value) in &self.deferred {
            let Some(parameters) = anonymous_function(value).and_then(callback_parameter_list) else {
                continue;
            };
            for ty in parameters.iter().filter_map(|p| p.ty.as_ref()) {
                let mark = binder.diagnostics.len();
                let input = binder.resolve_type_ref(ty);
                let errors = binder.diagnostics.split_off(mark);
                for error in errors {
                    if error.severity() == Severity::Error {
                        unresolved |= input.is_error();
                        binder.report(error);
                    }
                }
            }
        }
        unresolved
    }

    /// An ordinary argument can rule out a call before we try its lambdas.
    /// Check their signatures and bodies only after lookup has failed
    /// (C# 3.0 spec, 6.5, Anonymous function conversions).
    pub(super) fn report_argument_error(
        &self,
        binder: &mut Binder,
        candidates: &[MethodSymbol],
        mapped: &Judged<'_>,
        names: &WrittenArguments<'_>,
        index: usize,
        error: Diagnostic,
    ) {
        let mut before = Vec::new();
        let mut after = Vec::new();
        let mut bodies = Vec::new();
        if self.has_deferred() && matches!(error.kind, DiagnosticKind::ArgumentConversion { .. }) {
            self.with_nested_trials(binder, |binder| {
                for &(slot, value) in &self.deferred {
                    if anonymous_function(value).is_none()
                        || matches!(self.lambda_inputs(slot),
                            Some(LambdaInputs::Explicit(types)) if types.iter().any(TypeSymbol::is_error))
                    {
                        continue;
                    }
                    let Some(target) = mapped.types.get(slot) else {
                        continue;
                    };
                    let (signature, mut body) = Self::skipped_lambda_errors(binder, value, target);
                    if body.is_empty() {
                        // Even if this conversion succeeds, another delegate
                        // can expose a body error that explains the failed call.
                        for method in candidates {
                            let Some(filled) = map_arguments(method, names) else {
                                continue;
                            };
                            let other = Judged::mapped(method, &filled, names.len(), !method.is_params);
                            let Some(alternate) = other.types.get(slot) else {
                                continue;
                            };
                            if alternate != target {
                                body = Self::skipped_lambda_errors(binder, value, alternate).1;
                                if !body.is_empty() {
                                    break;
                                }
                            }
                        }
                        if slot < index {
                            before.extend(signature);
                        } else {
                            after.extend(signature);
                        }
                    }
                    bodies.extend(body);
                }
            });
        }
        if bodies.is_empty() {
            self.report_invalid_add(binder, mapped.method);
            binder.diagnostics.extend(before);
            binder.report(error);
            binder.diagnostics.extend(after);
        } else {
            binder.diagnostics.extend(bodies);
        }
    }

    fn skipped_lambda_errors(
        binder: &mut Binder,
        value: &Expr,
        target: &TypeSymbol,
    ) -> (Vec<Diagnostic>, Vec<Diagnostic>) {
        if !binder.is_delegate_type(target) {
            return Default::default();
        }
        let Conversion::Invalid(errors) = binder.probe_conversion(value, target) else {
            return Default::default();
        };
        // Errors in written types have already been reported. A body bound
        // with incompatible parameters cannot explain the failed call.
        let mut signature = Vec::new();
        let mut body = Vec::new();
        for error in errors {
            if callback_contains(value, error.span) {
                body.push(error);
            } else if matches!(
                error.kind,
                DiagnosticKind::LambdaParameterCount { .. }
                    | DiagnosticKind::LambdaParameterTypesDoNotMatch { .. }
                    | DiagnosticKind::AnonymousMethodParameterTypesDoNotMatch(_)
                    | DiagnosticKind::AnonymousMethodNeedsSignature(_)
                    | DiagnosticKind::LambdaParameterTypeMismatch { .. }
                    | DiagnosticKind::LambdaParameterModifierRequired { .. }
                    | DiagnosticKind::LambdaParameterModifierNotAllowed { .. }
                    | DiagnosticKind::LambdaParameterTypesMixed
            ) {
                signature.push(error);
            }
        }
        if !signature.is_empty() {
            body.clear();
        }
        (signature, body)
    }

    fn report_conversion_errors(
        &self,
        binder: &mut Binder,
        candidates: &[MethodSymbol],
        names: &WrittenArguments<'_>,
    ) -> bool {
        // Prefer a delegate's signature or body error to a complaint about a
        // different overload that does not even take a delegate.
        let trials = self.trials.borrow();
        let mut failure = None;
        let mut non_delegate = None;
        for method in candidates {
            let Some(filled) = map_arguments(method, names) else {
                continue;
            };
            let judged = self.mapped_call(method, &filled, names.len(), !method.is_params);
            let mut errors = Vec::new();
            let mut delegate = false;
            let mut wrong_count = false;
            for &(index, value) in &self.deferred {
                let Some(target) = judged.types.get(index) else {
                    continue;
                };
                if let TypeSymbol::ByRef(inner) = target
                    && target_typed_creation(value)
                {
                    let keyword = match method.parameter_mode(judged.parameter_order[index]) {
                        Some(ParameterMode::Out) => "out",
                        Some(ParameterMode::In) => "in",
                        _ => "ref",
                    };
                    errors.push(Diagnostic::new(
                        DiagnosticKind::ArgumentConversion {
                            index: index as u32 + 1,
                            from: binder.callback_tuple_display(value),
                            to: format!("{keyword} {inner}").into(),
                        },
                        without_parentheses(value).span,
                    ));
                    continue;
                }
                let Some(trial) = trials
                    .iter()
                    .find(|t| t.index == index && t.target == *target)
                else {
                    continue;
                };
                if let Some(Conversion::Invalid(diagnostics)) = &trial.result {
                    if matches!(without_parentheses(value).kind, ExprKind::Conditional { .. }) {
                        errors.push(Diagnostic::new(
                            DiagnosticKind::ArgumentConversion {
                                index: index as u32 + 1,
                                from: Typeless::Conditional.display().into(),
                                to: binder.tuple_target_display(target, false),
                            },
                            without_parentheses(value).span,
                        ));
                        continue;
                    }
                    if matches!(without_parentheses(value).kind, ExprKind::Tuple { .. }) {
                        errors.extend(binder.tuple_conversion_error(value, target, index));
                        continue;
                    }
                    delegate |= binder.is_delegate_type(target);
                    // A count error on a nested function belongs to the
                    // body of this one. Compare the diagnostic site used
                    // by bind_lambda for the whole function.
                    if let Some(function) = anonymous_function(value) {
                        let whole = match &function.kind {
                            ExprKind::Lambda { arrow, .. } => *arrow,
                            _ => function.span,
                        };
                        wrong_count |= diagnostics.iter().any(|d| {
                            d.span == whole && matches!(d.kind, DiagnosticKind::LambdaParameterCount { .. })
                        });
                    }
                    errors.extend_from_slice(diagnostics);
                }
            }
            if errors.is_empty() {
                continue;
            }
            if !delegate {
                non_delegate.get_or_insert((method, errors));
            } else if wrong_count {
                failure.get_or_insert((method, errors));
            } else {
                failure = Some((method, errors));
                break;
            }
        }
        let Some((method, errors)) = failure.or(non_delegate) else {
            return false;
        };
        if errors.iter().all(|error| matches!(
            error.kind,
            DiagnosticKind::LambdaParameterCount { .. }
                | DiagnosticKind::LambdaNeedsDelegateTarget { .. }
                | DiagnosticKind::AnonymousMethodRangeOperand(_)
                | DiagnosticKind::LambdaTypeNotInferred
        )) && self.report_unbound_errors(binder)
        {
            return true;
        }
        // A bad parameter list invalidates the element. A diagnostic
        // inside a matching lambda body already identifies the error.
        if let CallSite::Collection(..) = self.site
            && self.deferred.iter().any(|&(_, value)| {
                let value = without_parentheses(value);
                let end = match &value.kind {
                    ExprKind::Lambda { arrow, .. } => arrow.start,
                    ExprKind::AnonymousMethod { body, .. } => body.span.start,
                    _ => return false,
                };
                errors.iter().any(|error| {
                    (value.span.start..=end).contains(&error.span.start)
                        && matches!(
                            error.kind,
                            DiagnosticKind::LambdaNeedsDelegateTarget { .. }
                                | DiagnosticKind::AnonymousMethodRangeOperand(_)
                                | DiagnosticKind::AnonymousMethodParameterTypesDoNotMatch(_)
                                | DiagnosticKind::AnonymousMethodNeedsSignature(_)
                                | DiagnosticKind::LambdaTypeNotInferred
                                | DiagnosticKind::LambdaParameterCount { .. }
                                | DiagnosticKind::LambdaParameterTypesDoNotMatch { .. }
                                | DiagnosticKind::LambdaParameterModifierRequired { .. }
                                | DiagnosticKind::LambdaParameterModifierNotAllowed { .. }
                        )
                })
            })
        {
            self.report_invalid_add(binder, method);
        }
        binder.diagnostics.extend(errors);
        true
    }
}

#[derive(Debug, Clone)]
pub(super) struct OutputDeclaration {
    name_start: u32,
    implicit_list_end: Option<u32>,
}

impl crate::top_level::VariableNames for BTreeMap<Box<str>, OutputDeclaration> {
    fn output_declaration(&mut self, name: &str, at: Span) {
        if name != "_" {
            self.entry(name.into()).or_insert(OutputDeclaration {
                name_start: at.start,
                implicit_list_end: None,
            });
        }
    }
}

impl Binder {
    /// An earlier callback can refer to an output declared in a later
    /// statement. Keep its position even if the call that supplies its
    /// type has not been bound (ECMA-334 7th ed 7.7.1, General).
    pub(crate) fn collect_block_outputs(&mut self, scope: ScopeId, statements: &[Stmt]) {
        if self.language_version < LanguageVersion::CSharp7 {
            return;
        }
        let mut outputs = BTreeMap::new();
        let body = &statements[self.body_initializer_statements..];
        crate::top_level::statement_list_names(body, &mut outputs);
        if !outputs.is_empty() {
            self.output_declarations.insert(scope, outputs);
        }
    }

    /// Include later declarations in the check for a name shared by
    /// nested declaration spaces (ECMA-334 7th ed 7.3, Declarations).
    pub(super) fn hides_enclosing_output(&self, name: &str) -> bool {
        self.nested_trials.is_some()
            && self.lambda_frames.last().is_some_and(|frame| {
                self.scope_ids.iter().take(frame.scope_floor).any(|id| {
                    self.output_declarations
                        .get(id)
                        .is_some_and(|vars| vars.contains_key(name))
                })
            })
    }

    /// Record the declarations before binding any argument. A callback in
    /// an earlier argument can already refer to one of these names. Only
    /// the implicitly typed variables need a type from overload resolution
    /// (ECMA-334 7th ed 12.17, Declaration expressions).
    pub(super) fn inferred_output_indices(&mut self, arguments: &[Argument]) -> Vec<usize> {
        arguments
            .iter()
            .enumerate()
            .filter_map(|(index, argument)| {
                let ExprKind::RefArgument {
                    out: true, operand, ..
                } = &argument.value.kind
                else {
                    return None;
                };
                let ExprKind::DeclarationExpression {
                    ty,
                    name,
                    name_span,
                } = &operand.kind
                else {
                    return None;
                };
                let inferred = self.is_implicitly_typed(ty);
                if let Some(scope) = self.innermost_scope_id() {
                    self.output_declarations.entry(scope).or_default().insert(
                        name.clone(),
                        OutputDeclaration {
                            name_start: name_span.start,
                            implicit_list_end: inferred
                                .then(|| arguments.last().unwrap().value.span.end),
                        },
                    );
                }
                inferred.then_some(index)
            })
            .collect()
    }

    /// A callback's written position determines whether it precedes a
    /// declaration (ECMA-334 7th ed 7.7.1, General). Even after the name,
    /// an implicitly typed output is unavailable until its argument list
    /// ends (ECMA-334 7th ed 12.17, Declaration expressions).
    pub(super) fn invalid_output_reference(&mut self, name: &str, span: Span) -> bool {
        if self.output_declarations.is_empty() || self.nested_trials.is_none() {
            return false;
        }
        let Some(frame) = self.lambda_frames.last() else {
            return false;
        };
        for (depth, scope) in self.scope_ids.iter().enumerate().rev() {
            if depth < frame.scope_floor
                && let Some(output) = self
                    .output_declarations
                    .get(scope)
                    .and_then(|vars| vars.get(name))
            {
                let kind = if span.start < output.name_start {
                    if let Some(current) = &self.current_type
                        && let MemberResolution::Field(field) =
                            self.simple_name_member(current, name, &mut None, Some)
                    {
                        DiagnosticKind::OutputHidesField {
                            name: name.into(),
                            field: qualified_field(&field),
                        }
                    } else {
                        DiagnosticKind::OutputBeforeDeclaration(name.into())
                    }
                } else if output.implicit_list_end.is_some_and(|end| span.start < end) {
                    DiagnosticKind::ImplicitOutputInArgumentList(name.into())
                } else {
                    return false;
                };
                self.report(Diagnostic::new(kind, span));
                return true;
            }
            if self.scopes[depth].contains_key(name) {
                break;
            }
        }
        false
    }

    /// Type the original local before a reordered call stores its address
    /// in a temporary. A failed call leaves the local with the error type.
    pub(super) fn finish_inferred_outputs(
        &mut self,
        arguments: &mut [BoundExpr],
        inferred: &[usize],
        parameters: &[TypeSymbol],
        named: Option<&[NamedSlot]>,
    ) {
        for &index in inferred {
            let slot = match named {
                Some(fill) => fill.iter().position(
                    |slot| matches!(slot, NamedSlot::Argument(source) if *source == index),
                ),
                None => Some(index),
            };
            let (Some(parameter), Some(argument)) = (
                slot.and_then(|i| parameters.get(i)),
                arguments.get_mut(index),
            ) else {
                continue;
            };
            let declared = match parameter {
                TypeSymbol::ByRef(inner) => &**inner,
                other => other,
            };
            if let BoundExprKind::Ref { operand, .. } = &mut argument.kind
                && let BoundExprKind::Local(name) = &operand.kind
            {
                self.declare_local(name, declared.clone());
                operand.ty = declared.clone();
            }
            argument.ty = declared.clone();
        }
    }

    /// Keep the parameter modes so the capture check can reject access to an
    /// outer ref or out parameter (ECMA-334 4th ed 14.5.15.2, Anonymous method
    /// blocks).
    pub fn bind_chain_with_parameters(
        &mut self,
        enclosing: &TypeSymbol,
        parameters: &[(Box<str>, TypeSymbol)],
        syntax: &[Parameter],
        initializer: &lamella_syntax::ast::ConstructorInitializer,
    ) -> Option<(MethodReference, Vec<BoundExpr>, Vec<BoundExpr>)> {
        use lamella_syntax::ast::ParameterModifier;
        let names = |mode: ParameterModifier| {
            syntax
                .iter()
                .filter(|p| p.modifier.as_ref() == Some(&mode))
                .map(|p| p.name.clone())
                .collect()
        };
        self.chain_context = Some(MethodContext {
            name: ".ctor".into(),
            return_type: TypeSymbol::Special(SpecialType::Void),
            is_static: true,
            is_vararg: false,
            is_async: false,
            ref_parameter_names: names(ParameterModifier::Ref),
            out_parameter_names: names(ParameterModifier::Out),
            parameter_names: syntax.iter().map(|p| p.name.clone()).collect(),
        });
        let result = self.bind_constructor_chain(enclosing, parameters, initializer);
        self.chain_context = None;
        self.chain_reads = None;
        result
    }

    /// A constructor parameter is in scope in its initializer (ECMA-334
    /// 4th ed 17.10.1, Constructor initializers). Give each captured parameter
    /// one home across the separately bound initializer and body.
    pub fn join_constructor_scopes(&mut self) {
        if let (Some(scope), Some(root)) = (self.chain_scope.take(), self.method_root) {
            self.scope_parents.insert(scope, root);
            self.merge_scope_into_parent(scope);
        }
    }

    /// An initializer cannot access the instance being created (ECMA-334
    /// 4th ed 17.10.1, Constructor initializers). Use static lookup for implicit
    /// receivers and diagnose an explicit use of this in the initializer.
    pub(super) fn with_chain_context<T>(&mut self, bind: impl FnOnce(&mut Binder) -> T) -> T {
        let first = self.diagnostics.len();
        let outer = core::mem::replace(&mut self.current_method, self.chain_context.take());
        let scopes = core::mem::replace(&mut self.method_body_scopes, [self.chain_scope, None]);
        let root = core::mem::replace(&mut self.method_root, self.chain_scope);
        self.chain_reads.get_or_insert_with(BTreeMap::new);
        let result = bind(self);
        self.method_root = root;
        self.method_body_scopes = scopes;
        self.chain_context = core::mem::replace(&mut self.current_method, outer);
        for diagnostic in &mut self.diagnostics[first..] {
            match diagnostic.kind {
                DiagnosticKind::ThisInStaticContext => {
                    diagnostic.kind = DiagnosticKind::ThisNotAvailableInContext;
                }
                DiagnosticKind::BaseInStaticContext => {
                    diagnostic.kind = DiagnosticKind::BaseNotAvailableInContext;
                }
                _ => {}
            }
        }
        result
    }

    pub(super) fn bind_chain_arguments<'a>(
        &mut self,
        syntax: &'a [Argument],
        has_discards: bool,
    ) -> Option<(Vec<BoundExpr>, Vec<usize>, CallTrials<'a>)> {
        self.chain_scope = self.innermost_scope_id();
        let inferred = if has_discards || syntax.iter().any(|a| self.defer_index_argument(&a.value)) {
            self.inferred_output_indices(syntax)
        } else {
            Vec::new()
        };
        let mut trials = CallTrials::default();
        let arguments: Vec<_> = syntax
            .iter()
            .enumerate()
            .map(|(i, arg)| trials.bind_argument(self, i, &arg.value))
            .collect();
        if arguments.iter().enumerate().any(|(i, arg)| {
            arg.ty.is_error()
                && !matches!(arg.kind, BoundExprKind::MethodGroup { .. })
                && !trials.pending(i)
                && !inferred.contains(&i)
        }) {
            return None;
        }
        Some((arguments, inferred, trials))
    }

    pub(super) fn check_chain_callbacks(
        &mut self,
        chosen: &MethodSymbol,
        arguments: &mut [BoundExpr],
        names: &WrittenArguments<'_>,
        inferred: &[usize],
        span: Span,
    ) {
        if !inferred.is_empty() {
            let fill = named_slots(chosen, names);
            self.finish_inferred_outputs(arguments, inferred, &chosen.parameters, fill.as_deref());
        }
        if let (Some(context), Some(reads)) = (&self.chain_context, &self.chain_reads) {
            let mut diagnostics = crate::flow::check_initializer_arguments(
                arguments,
                span,
                &context.parameter_names,
                &context.out_parameter_names,
                &self.model,
                &self.method_local_functions,
            );
            for diagnostic in &mut diagnostics {
                if let DiagnosticKind::UseOfUnassignedLocal { name } = &diagnostic.kind
                    && let Some((&at, _)) = reads.iter().find(|(at, variable)| {
                        *variable == name
                            && diagnostic.span.start <= at.start
                            && at.end <= diagnostic.span.end
                    })
                {
                    diagnostic.span = at;
                }
            }
            self.diagnostics.extend(diagnostics);
        }
    }

    /// Choose among accessible constructors first. A second pass can explain
    /// an access error, but it cannot supply the constructor to invoke.
    pub(super) fn resolve_constructor_arguments(
        &mut self,
        target: &TypeSymbol,
        accessible: &[MethodSymbol],
        all: &[MethodSymbol],
        arguments: &mut [BoundExpr],
        names: &WrittenArguments<'_>,
        inferred: &[usize],
        trials: &CallTrials<'_>,
        span: Span,
    ) -> Option<MethodSymbol> {
        let name = simple_type_name(target);
        let applicable = trials.applicable_members(self, accessible, arguments, names, inferred);
        if !applicable.is_empty() {
            let chosen = trials.rank(self, &name, applicable, arguments, names, span)?;
            return trials.bind_chosen(self, &name, chosen, arguments, names);
        }
        if accessible.len() != all.len() {
            let wider = trials.applicable_members(self, all, arguments, names, inferred);
            if let Some(index) = trials.best_candidate(self, &wider, arguments) {
                self.report(Diagnostic::new(
                    DiagnosticKind::Inaccessible {
                        member: qualified_method_with_modes(target, &name, wider[index].method),
                    },
                    span,
                ));
                self.report_unresolved_outputs(names, inferred);
                return None;
            }
        }
        self.report_constructor_arguments(
            target, accessible, arguments, names, inferred, trials, span,
        );
        None
    }

    fn report_constructor_arguments(
        &mut self,
        target: &TypeSymbol,
        constructors: &[MethodSymbol],
        arguments: &[BoundExpr],
        names: &WrittenArguments<'_>,
        inferred: &[usize],
        trials: &CallTrials<'_>,
        span: Span,
    ) {
        let mark = self.diagnostics.len();
        if trials.has_deferred() && trials.report_conversion_errors(self, constructors, names) {
            self.report_callback_outputs(constructors, names, mark);
            return;
        }
        trials.report_parameter_errors(self);
        if trials.report_input_arguments(self, constructors, arguments, names) {
            self.report_unresolved_outputs(names, inferred);
            return;
        }
        for method in constructors {
            if method_group::misplaced_name(method, names) {
                continue;
            }
            let Some(filled) = map_arguments(method, names) else {
                continue;
            };
            let judged = Judged::mapped(method, &filled, arguments.len(), !method.is_params);
            for (index, (argument, parameter)) in arguments.iter().zip(&judged.types).enumerate() {
                if trials.pending(index) {
                    if let TypeSymbol::ByRef(inner) = parameter {
                        self.report(Diagnostic::new(
                            DiagnosticKind::ArgumentConversion {
                                index: index as u32 + 1,
                                from: "lambda expression".into(),
                                to: inner.to_string().into(),
                            },
                            names.syntax[index].value.span,
                        ));
                        return;
                    }
                    continue;
                }
                let slot = judged.parameter_order[index];
                let mode = method.parameter_mode(slot);
                let Some(kind) = self.argument_mismatch(
                    index,
                    argument,
                    parameter,
                    mode,
                    inferred.contains(&index),
                ) else {
                    continue;
                };
                let value = &names.syntax[index].value;
                let location = match &value.kind {
                    ExprKind::RefArgument { operand, .. } => operand.span,
                    _ => value.span,
                };
                trials.report_argument_error(
                    self, constructors, &judged, names, index, Diagnostic::new(kind, location),
                );
                self.report_unresolved_outputs(names, inferred);
                return;
            }
        }
        if names.iter().any(Option::is_some)
            && self.report_constructor_names(target, constructors, names, span)
        {
            return;
        }
        let types: Vec<_> = arguments.iter().map(argument_type).collect();
        self.report_constructor_failure(
            target,
            constructors,
            &types,
            span,
            OverloadResult::WrongArgumentCount,
        );
        if let [only] = constructors
            && arguments.len() < only.parameters.len()
        {
            self.report_unresolved_outputs(names, inferred);
        }
    }

    /// Explain a failed call using the constructor that matches the longest
    /// prefix of names. Only consider a missing parameter or a repeated name
    /// once the names themselves are known to that constructor.
    fn report_constructor_names(
        &mut self,
        target: &TypeSymbol,
        constructors: &[MethodSymbol],
        names: &WrittenArguments<'_>,
        span: Span,
    ) -> bool {
        let last_positional = names.iter().rposition(Option::is_none);
        let prefix = |method: &&MethodSymbol| {
            names.iter().enumerate().take_while(|(index, entry)| {
                let Some((name, _)) = entry else { return true };
                if last_positional.is_some_and(|last| *index < last) {
                    // A later positional argument requires each earlier name
                    // to be in position and to denote a fixed parameter
                    // (ECMA-334 7th ed 12.6.2.2, Corresponding parameters).
                    return method.parameter_name(*index) == Some(*name)
                        && !(method.is_params && *index + 1 == method.parameters.len());
                }
                (0..method.parameters.len()).any(|i| method.parameter_name(i) == Some(*name))
            }).count()
        };
        let Some(method) = constructors.iter().rev().max_by_key(prefix) else {
            return false;
        };
        let name = simple_type_name(target);
        if self.check_named_arguments(&name, method, names, names.len()) {
            return true;
        }
        if let Some(parameter) = unfilled_parameter(method, names) {
            self.report(Diagnostic::new(
                DiagnosticKind::MissingArgumentForParameter {
                    parameter: method.parameter_name(parameter).unwrap_or("value").into(),
                    method: qualified_method_with_modes(target, &name, method),
                },
                span,
            ));
            return true;
        }
        for (index, entry) in names.iter().enumerate() {
            if let Some((name, at)) = entry
                && names[..index].iter().flatten().any(|(prior, _)| prior == name)
            {
                self.report(Diagnostic::new(
                    DiagnosticKind::DuplicateNamedArgument((*name).into()),
                    *at,
                ));
                return true;
            }
        }
        false
    }

    pub(super) fn argument_mismatch(
        &self,
        index: usize,
        argument: &BoundExpr,
        parameter: &TypeSymbol,
        mode: Option<ParameterMode>,
        inferred: bool,
    ) -> Option<DiagnosticKind> {
        let index = index as u32 + 1;
        let actual = match &argument.kind {
            BoundExprKind::Ref { out, .. } => Some(if *out { "out" } else { "ref" }),
            _ => None,
        };
        if let TypeSymbol::ByRef(inner) = parameter {
            let wanted = match mode {
                Some(ParameterMode::Out) => "out",
                Some(ParameterMode::In) => "in",
                Some(_) => "ref",
                None => actual.unwrap_or("ref"),
            };
            if actual != Some(wanted) {
                return Some(DiagnosticKind::ArgumentModeRequired {
                    index,
                    keyword: wanted.into(),
                });
            }
            if inferred || argument.ty == **inner {
                return None;
            }
        } else if let Some(keyword) = actual {
            return Some(DiagnosticKind::ArgumentModeForbidden {
                index,
                keyword: keyword.into(),
            });
        } else if matches!(argument.kind, BoundExprKind::MethodGroup { .. }) {
            return self.method_group_mismatch(index, argument, parameter);
        } else if self.assignable(argument, parameter) {
            return None;
        }
        Some(DiagnosticKind::ArgumentConversion {
            index,
            from: argument_display(&argument.ty),
            to: parameter.to_string().into(),
        })
    }

    // After a failed conversion, check outputs for which the constructors
    // still supply a type. A reference before the declaration already
    // accounts for that variable.
    fn report_callback_outputs(
        &mut self,
        constructors: &[MethodSymbol],
        names: &WrittenArguments<'_>,
        mark: usize,
    ) {
        for (index, argument) in names.syntax.iter().enumerate() {
            let ExprKind::RefArgument {
                out: true, operand, ..
            } = &argument.value.kind
            else {
                continue;
            };
            let ExprKind::DeclarationExpression { name, ty, .. } = &operand.kind else {
                continue;
            };
            if self.diagnostics[mark..].iter().any(|d| {
                matches!(
                    &d.kind,
                    DiagnosticKind::OutputBeforeDeclaration(early)
                        | DiagnosticKind::OutputHidesField { name: early, .. } if early == name
                )
            }) {
                continue;
            }
            if self.is_implicitly_typed(ty) {
                let mut types = constructors.iter().filter_map(|method| {
                    let slot = match names[index] {
                        Some((name, _)) => (0..method.parameters.len())
                            .find(|&i| method.parameter_name(i) == Some(name))?,
                        None => index,
                    };
                    method.parameters.get(slot).map(|ty| match ty {
                        TypeSymbol::ByRef(inner) => &**inner,
                        other => other,
                    })
                });
                let Some(first) = types.next() else { continue };
                if types.any(|ty| ty != first) {
                    continue;
                }
            }
            self.report_unresolved_outputs(names, &[index]);
        }
    }

    fn report_unresolved_outputs(&mut self, names: &WrittenArguments<'_>, inferred: &[usize]) {
        for &index in inferred {
            if let ExprKind::RefArgument { operand, .. } = &names.syntax[index].value.kind
                && let ExprKind::DeclarationExpression { name, .. } = &operand.kind
                && !name.starts_with("<discard>")
            {
                self.report(Diagnostic::new(
                    DiagnosticKind::UseOfUnassignedLocal { name: name.clone() },
                    operand.span,
                ));
            }
        }
    }

    /// A method group needs a common signature before it can supply a
    /// function type (C# 10.0 proposal, Lambda improvements, Natural
    /// (function) type). No target supplies missing type arguments here.
    fn group_signature(&self, group: &BoundExpr) -> Option<FunctionSignature> {
        let BoundExprKind::MethodGroup {
            receiver,
            name,
            receiver_is_explicit,
        } = &group.kind
        else {
            return None;
        };
        let via_type = matches!(receiver.kind, BoundExprKind::TypeReference(_));
        let imported = self.is_imported_group(group);
        let walk = self.receiver_member_walk(&receiver.ty);
        let mut signature = None;
        for (owner, methods) in self.invocable_method_tiers(&receiver.ty, name, walk) {
            for method in methods {
                if (imported && Self::is_extension_method(&method))
                    || !self.is_accessible(&owner, method.accessibility)
                    || (via_type && !method.is_static)
                    || (*receiver_is_explicit && !via_type && method.is_static)
                    || (!*receiver_is_explicit && self.in_static_method() && !method.is_static)
                {
                    continue;
                }
                if !method.type_parameters.is_empty()
                    || (!method.is_static && self.method_group_on_ref_struct(group))
                {
                    return None;
                }
                let candidate = FunctionSignature {
                    modes: method.signature_parameter_modes().collect(),
                    parameters: method.parameters,
                    result: method.return_type,
                };
                if signature.as_ref().is_some_and(|first| *first != candidate) {
                    return None;
                }
                signature = Some(candidate);
            }
        }
        // A natural type requires agreement across all extension scopes
        // (C# 10.0 proposal, Lambda improvements, Natural (function) type).
        if self.extension_group_receiver(receiver, *receiver_is_explicit) {
            for (_, methods) in self.extension_scopes(name).into_iter().flatten() {
                for method in methods {
                    if !self.extension_group_match(receiver, &method) {
                        continue;
                    }
                    if !method.type_parameters.is_empty() {
                        return None;
                    }
                    let candidate = FunctionSignature {
                        modes: method.signature_parameter_modes().skip(1).collect(),
                        parameters: method.parameters.into_iter().skip(1).collect(),
                        result: method.return_type,
                    };
                    if signature.as_ref().is_some_and(|first| *first != candidate) {
                        return None;
                    }
                    signature = Some(candidate);
                }
            }
        }
        signature
    }

    pub(super) fn inferred_return(&self) -> bool {
        self.current_method
            .as_ref()
            .is_some_and(|m| &*m.name == INFERRED_DELEGATE)
    }

    /// Probe a returned lambda while the locals its body uses are still
    /// in scope. The enclosing trial needs only a marker for the result.
    pub(super) fn inferred_lambda_result(&mut self, value: &Expr) -> BoundExpr {
        if let Some(target) = self.nested_trials.as_ref().and_then(|t| t.exact_return.clone()) {
            return if self.exact_return_match(value, &target) {
                BoundExpr { ty: target, ..error_expr() }
            } else {
                error_expr()
            };
        }
        if self
            .with_call_probe(|binder| binder.lambda_signature(value))
            .is_some()
        {
            BoundExpr {
                ty: inferred_delegate_type(),
                ..error_expr()
            }
        } else {
            error_expr()
        }
    }

    fn exact_return_match(&mut self, lambda: &Expr, target: &TypeSymbol) -> bool {
        let Some(invoke) = self.delegate_invoke_signature(target) else {
            return false;
        };
        !invoke.return_type.is_void()
            && (self.probe_output(lambda, &comparison_inputs(&invoke)).as_ref() == Some(&invoke.return_type)
                || self.exact_body_match(lambda, target, &invoke))
    }

    /// When inference does not give an identity conversion, every return
    /// expression must match the result individually. A nested lambda can
    /// match even when it has no type of its own (ECMA-334 6th ed 11.6.4.5,
    /// Exactly matching expression).
    fn exact_body_match(&mut self, lambda: &Expr, target: &TypeSymbol, invoke: &MethodSymbol) -> bool {
        use AnonymousFunctionBody::{Lambda, Method};
        let Some(body) = callback_body(lambda) else {
            return false;
        };
        let result = if matches!(lambda.kind, ExprKind::Lambda { is_async: true, .. }) {
            let Some(result) = task_result(&invoke.return_type) else {
                return false;
            };
            result
        } else {
            &invoke.return_type
        };
        // Inference already tested an expression with a type of its own.
        if let Lambda(LambdaBody::Expression(value)) = body
            && anonymous_function(value).is_none()
        {
            return false;
        }
        self.cached_trial(lambda, target, |cache| &mut cache.exact_bodies, |binder| {
            let before = binder.diagnostics.len();
            let exact = binder.with_call_probe(|b| {
                let inputs = comparison_inputs(invoke);
                if b.enter_output_scope(lambda, Some(&inputs), false).is_none() {
                    return false;
                }
                let block = match body {
                    Lambda(LambdaBody::Expression(value)) => {
                        return b.exact_return_match(without_parentheses(value), result);
                    }
                    Lambda(LambdaBody::Block(block)) | Method(block) => block,
                };
                // Keep each expression's own type. Only a returned function
                // needs the target while the block's locals are in scope.
                b.nested_trials.as_mut().unwrap().exact_return = Some(result.clone());
                b.merge_next_scope_into_current();
                let body = b.bind_statement(block);
                let mut matches = true;
                crate::flow::visit_statements(&body, &mut |statement| {
                    if let BoundStmtKind::Return(value) = &statement.kind {
                        matches &= value.as_ref().is_some_and(|value| value.ty == *result);
                    }
                });
                matches
            });
            binder.diagnostics.truncate(before);
            exact
        })
    }

    /// An implicitly typed parameter needs a target before its body can
    /// supply a result (C# 10.0 proposal, Lambda improvements, Natural
    /// (function) type).
    fn lambda_signature(&mut self, value: &Expr) -> Option<FunctionSignature> {
        self.lambda_signature_with_inputs(value, None)
    }

    fn enter_output_scope(
        &mut self,
        lambda: &Expr,
        known: Option<&[TypeSymbol]>,
        recover: bool,
    ) -> Option<(Vec<TypeSymbol>, Vec<ParameterMode>)> {
        let (is_async, discards): (bool, &[usize]) = match &lambda.kind {
            ExprKind::Lambda { is_async, discard_parameters, .. } => (*is_async, discard_parameters),
            ExprKind::AnonymousMethod { parameters, .. } if known.is_some() || parameters.is_some() => (false, &[]),
            _ => return None,
        };
        let parameters = callback_parameter_list(lambda).unwrap_or_default();
        let mut inputs = Vec::new();
        let mut modes = Vec::new();
        self.enter_scope();
        self.push_function_frame(None, false);
        if matches!(lambda.kind, ExprKind::AnonymousMethod { .. }) {
            self.lambda_frames.last_mut().unwrap().anonymous_method =
                Some((self.loop_depth, self.switch_depth));
        }
        self.enter_function_body();
        for (i, parameter) in parameters.iter().enumerate() {
            let ty = match known {
                Some(types) => types.get(i)?.clone(),
                None => self.resolve_type_ref(parameter.ty.as_ref()?),
            };
            if (!recover && ty.is_error()) || ty.is_void() {
                return None;
            }
            if !discards.contains(&i) {
                self.declare_local(&parameter.name, ty.clone());
            }
            let mode = match parameter.modifier {
                Some(lamella_syntax::ast::ParameterModifier::Ref) => ParameterMode::Ref,
                Some(lamella_syntax::ast::ParameterModifier::Out) => ParameterMode::Out,
                Some(lamella_syntax::ast::ParameterModifier::In) => ParameterMode::In,
                _ => ParameterMode::Value,
            };
            modes.push(mode);
            inputs.push(if mode == ParameterMode::Value {
                ty
            } else {
                TypeSymbol::ByRef(Box::new(ty))
            });
        }
        // The surrounding return type must not convert the results of
        // this body. An error target leaves each bound value as written.
        self.current_method = Some(MethodContext {
            name: INFERRED_DELEGATE.into(),
            return_type: TypeSymbol::Error,
            is_static: self.in_static_method(),
            is_vararg: false,
            is_async,
            ref_parameter_names: Vec::new(),
            out_parameter_names: Vec::new(),
            parameter_names: Vec::new(),
        });
        Some((inputs, modes))
    }

    fn lambda_signature_with_inputs(
        &mut self,
        value: &Expr,
        known: Option<&[TypeSymbol]>,
    ) -> Option<FunctionSignature> {
        use AnonymousFunctionBody::{Lambda, Method};
        let lambda = anonymous_function(value)?;
        let body = callback_body(lambda)?;
        let (inputs, modes) = self.enter_output_scope(lambda, known, false)?;
        let mut result = match body {
            Lambda(LambdaBody::Expression(value)) if anonymous_function(value).is_some() => {
                self.lambda_signature(value)?;
                inferred_delegate_type()
            }
            Lambda(LambdaBody::Expression(value)) => {
                if is_default_literal(value) || matches!(value.kind, ExprKind::Throw(_)) {
                    return None;
                }
                let result = self.bind_expression(value);
                self.natural_result(&result)?
            }
            Lambda(LambdaBody::Block(block)) | Method(block) => {
                self.merge_next_scope_into_current();
                let body = self.bind_statement(block);
                self.natural_block_result(&body, known.is_some())?
            }
        };
        if matches!(lambda.kind, ExprKind::Lambda { is_async: true, .. }) {
            let task = ["System", "Threading", "Tasks", "Task"]
                .map(Box::from)
                .into();
            result = if result.is_void() {
                TypeSymbol::Named(task)
            } else {
                TypeSymbol::Instantiation {
                    definition: task,
                    arguments: [result].into(),
                }
            };
        }
        Some(FunctionSignature {
            parameters: inputs,
            modes,
            result,
        })
    }

    fn natural_result(&self, result: &BoundExpr) -> Option<TypeSymbol> {
        if !result.ty.is_error() && supplies_natural_type(&result.ty) {
            Some(result.ty.clone())
        } else {
            self.group_signature(result)
                .map(|_| inferred_delegate_type())
        }
    }

    fn natural_block_result(&self, body: &BoundStmt, infer_output: bool) -> Option<TypeSymbol> {
        let mut values = Vec::new();
        let mut bare_return = false;
        crate::flow::visit_statements(body, &mut |statement| {
            if let BoundStmtKind::Return(value) = &statement.kind {
                match value {
                    Some(value) => values.push(value),
                    None => bare_return = true,
                }
            }
        });
        if values.is_empty() {
            return Some(TypeSymbol::Special(SpecialType::Void));
        }
        if bare_return || !crate::flow::method_body_always_exits(body, self.model()) {
            return None;
        }
        if let [only] = &values[..] {
            return self.natural_result(only);
        }
        if infer_output {
            return infer3::common_type(self, values.iter().map(|value| &value.ty));
        }
        if let Some(ty) = self.best_common_type(values.iter().copied()) {
            return Some(ty);
        }
        let groups: Vec<_> = values
            .iter()
            .filter(|v| !matches!(v.ty, TypeSymbol::Special(SpecialType::Null)))
            .map(|v| self.group_signature(v))
            .collect::<Option<_>>()?;
        groups
            .iter()
            .any(|target| groups.iter().all(|f| f.fits(target, self)))
            .then(inferred_delegate_type)
    }

    fn probe_output(&mut self, value: &Expr, inputs: &Vec<TypeSymbol>) -> Option<TypeSymbol> {
        self.cached_trial(value, inputs, |cache| &mut cache.outputs, |binder| {
            let before = binder.diagnostics.len();
            let signature = binder.with_call_probe(|b| b.lambda_signature_with_inputs(value, Some(inputs)));
            binder.diagnostics.truncate(before);
            let result = signature?.result;
            (!result.is_void() && !is_inferred_delegate_type(&result)).then_some(result)
        })
    }

    fn probe_conversion(&mut self, value: &Expr, target: &TypeSymbol) -> Conversion {
        self.cached_trial(value, target, |cache| &mut cache.answers, |binder| {
            binder.check_conversion(value, target)
        })
    }

    fn cached_trial<T: Clone + PartialEq, R: Clone>(
        &mut self,
        value: &Expr,
        target: &T,
        table: fn(&mut NestedTrials) -> &mut BTreeMap<Span, Vec<NestedConversion<T, R>>>,
        probe: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let Some(cache) = &mut self.nested_trials else {
            return probe(self);
        };
        let depth = self.scopes.len();
        if depth <= cache.floor {
            return probe(self);
        }
        let floor = cache.floor;
        if let Some(saved) = table(cache)
            .get(&value.span)
            .and_then(|entries| entries.iter().find(|entry| entry.target == *target))
            && saved.matches(&self.scopes[floor..], floor)
        {
            // The enclosing trial depends on every scope this answer reads.
            let (first_read, result) = (saved.first_read, saved.result.clone());
            cache.note_scope(first_read);
            return result;
        }

        let previous = cache.first_read.replace(depth);
        let result = probe(self);
        let cache = self.nested_trials.as_mut().unwrap();
        let first_read = cache.first_read.replace(previous);
        cache.note_scope(first_read);
        let entries = table(cache).entry(value.span).or_default();
        // Keep only the latest context for each target. Distinct bindings of
        // outer parameters can otherwise multiply the size of the table.
        entries.retain(|entry| entry.target != *target);
        entries.push(NestedConversion {
            target: target.clone(),
            scopes: self.scopes[floor..].to_vec(),
            first_read,
            result: result.clone(),
        });
        result
    }

    /// A body can produce a lambda node even when it reports a conversion
    /// error. The node's type alone cannot establish compatibility (C# 3.0
    /// spec, 6.5, Anonymous function conversions).
    fn check_conversion(&mut self, value: &Expr, target: &TypeSymbol) -> Conversion {
        let before = self.diagnostics.len();
        if self.language_version >= LanguageVersion::CSharp10 && function_type_target(target) {
            let inferred = self.with_call_probe(|binder| binder.lambda_signature(value));
            let invalid = self.diagnostics[before..].iter().any(|d| {
                d.severity() == Severity::Error
                    && !matches!(d.kind, DiagnosticKind::ReturnValueRequired { .. })
            });
            self.diagnostics.truncate(before);
            if let Some(signature) = inferred
                && !invalid
            {
                return Conversion::FunctionType(signature);
            }
            if *target == inferred_delegate_type() {
                return Conversion::Invalid(Vec::new());
            }
        }
        let trial = anonymous_trial_target(self.language_version, value, target);
        let bound = self.with_call_probe(|binder| binder.bind_target_typed(value, trial));
        self.classify_conversion(bound, before)
    }

    fn check_conditional_conversion(
        &mut self,
        argument: &BoundExpr,
        value: &Expr,
        target: &TypeSymbol,
    ) -> Conversion {
        let before = self.diagnostics.len();
        let bound = self.with_call_probe(|binder| {
            binder.finish_typeless(argument.clone(), value, target)
        });
        self.classify_conversion(Some(bound), before)
    }

    fn classify_conversion(&mut self, bound: Option<BoundExpr>, before: usize) -> Conversion {
        let mut diagnostics = self.diagnostics.split_off(before);
        diagnostics.retain(|d| d.severity() == Severity::Error);
        if bound.is_none_or(|expr| expr.ty.is_error())
            || diagnostics.iter().any(|d| {
                !matches!(
                    d.kind,
                    DiagnosticKind::FeatureNotInThisBuild { .. }
                        | DiagnosticKind::FeatureRequiresLaterVersion { .. }
                        | DiagnosticKind::ConditionalNeedsTargetTyping { .. }
                )
            })
        {
            return Conversion::Invalid(diagnostics);
        }
        diagnostics
            .into_iter()
            .find(|d| matches!(d.kind, DiagnosticKind::FeatureNotInThisBuild { .. }))
            .map_or(Conversion::Applicable, Conversion::Refused)
    }

    /// One operand supplies the delegate type for combination and removal
    /// (ECMA-334 4th ed 14.7.4, Addition operator, and 14.7.5, Subtraction
    /// operator). The result's context cannot supply that type.
    pub(super) fn bind_anonymous_operands(
        &mut self,
        operator: BinaryOperator,
        syntax: [&Expr; 2],
        index: usize,
        span: Span,
    ) -> BoundExpr {
        use BinaryOperator::{Add, Equal, NotEqual, Subtract};
        let method = without_parentheses(syntax[index]);
        let other = syntax[1 - index];
        let comparison = matches!(operator, Equal | NotEqual);
        let (other_name, natural) = if let Some(function) = anonymous_function(other) {
            let name = if matches!(function.kind, ExprKind::Lambda { .. }) {
                "lambda expression"
            } else {
                "anonymous method"
            };
            let inferred = comparison && self.language_version >= LanguageVersion::CSharp10
                && matches!(self.probe_conversion(function, &inferred_delegate_type()), Conversion::FunctionType(_));
            (name.into(), inferred)
        } else if is_default_literal(other) {
            ("default".into(), false)
        } else {
            let value = self.bind_value_operand(other);
            let group = matches!(value.kind, BoundExprKind::MethodGroup { .. });
            if value.ty.is_error() && !group {
                return error_expr();
            }
            // C# 2 provides == and != on each delegate type. C# 3 keeps
            // only the System.Delegate signatures (ECMA-334 4th ed 14.9.8
            // and C# 3.0 spec, 7.9.8, Delegate equality operators).
            if self.is_delegate_operator_operand(&value) {
                if (matches!(operator, Add | Subtract)
                    || (comparison && self.language_version == LanguageVersion::CSharp2))
                    && let Some(bound) = self.coalescing_callback(method, &value.ty)
                {
                    if bound.ty.is_error() {
                        return error_expr();
                    }
                    let ty = value.ty.clone();
                    let (left, right) = if index == 0 { (bound, value) } else { (value, bound) };
                    return if comparison {
                        self.bind_delegate_equality(operator, left, right)
                    } else {
                        self.bind_delegate_combination(operator, left, right, ty)
                    };
                }
            } else if !group && !is_delegate_base_class(&value.ty)
                && let Some(call) = self.anonymous_operator_call(operator, syntax, index, &value, span)
            {
                return call;
            }
            let null = value.ty == TypeSymbol::Special(SpecialType::Null);
            let name = if group {
                "method group".into()
            } else if null {
                "<null>".into()
            } else {
                self.short_type_display(&value.ty)
            };
            let inferred = self.language_version >= LanguageVersion::CSharp10
                && ((comparison && (null || is_delegate_base_class(&value.ty)
                    || self.has_natural_function_type(&value)))
                    || (operator == Add && value.ty == TypeSymbol::Special(SpecialType::String)));
            (name, inferred)
        };
        // Keep the gate for conversions that need a natural function type
        // (C# 10.0 proposal, Lambda improvements, Conversions).
        if natural && self.tuple_inferred_delegate(method, &inferred_delegate_type(), None) {
            return error_expr();
        }
        let mut names = [Box::from("anonymous method"), other_name];
        names.swap(0, index);
        let [left, right] = names;
        self.report(Diagnostic::new(
            DiagnosticKind::OperatorNotApplicable { operator: operator_symbol(operator).into(), left, right },
            span,
        ));
        error_expr()
    }

    pub(super) fn needs_anonymous_operator(&self, target: &TypeSymbol, rhs: &Expr) -> bool {
        self.language_version >= LanguageVersion::CSharp2
            && anonymous_method(rhs).is_some()
            && !target.is_error()
            && !is_delegate_base_class(target)
            && !self.is_delegate_type(target)
    }

    /// Resolve the binary operator against the saved left operand. Its
    /// second parameter supplies the delegate type for the method (ECMA-334
    /// 4th ed 14.14.2, Compound assignment, and 13.5, Anonymous method
    /// conversions).
    pub(super) fn bind_anonymous_compound_value(
        &mut self,
        operator: BinaryOperator,
        current: &BoundExpr,
        syntax: [&Expr; 2],
        span: Span,
    ) -> BoundExpr {
        if let Some(call) = self.anonymous_operator_call(operator, syntax, 1, current, span) {
            return self.convert_compound_call(call, &current.ty, span);
        }
        if operator == BinaryOperator::Add && current.ty == TypeSymbol::Special(SpecialType::String)
            && self.tuple_inferred_delegate(without_parentheses(syntax[1]), &inferred_delegate_type(), None)
        {
            return error_expr();
        }
        self.report(Diagnostic::new(
            DiagnosticKind::OperatorNotApplicable {
                operator: alloc::format!("{}=", operator_symbol(operator)).into(),
                left: self.short_type_display(&current.ty),
                right: "anonymous method".into(),
            },
            span,
        ));
        error_expr()
    }

    /// Only the typed operand supplies candidates. Stop at the first
    /// applicable tier and bind the method body to the winning signature
    /// (ECMA-334 4th ed 14.2.4, Binary operator overload resolution, and
    /// 14.2.5, Candidate user-defined operators).
    fn anonymous_operator_call(
        &mut self,
        operator: BinaryOperator,
        syntax: [&Expr; 2],
        index: usize,
        value: &BoundExpr,
        span: Span,
    ) -> Option<BoundExpr> {
        let name = operator.overload_method_name()?;
        let owner = crate::conversion::nullable_underlying(&value.ty).unwrap_or(&value.ty);
        let tiers = self.methods_in_chain_walk(owner, name, Some(2));
        if tiers.is_empty() {
            return None;
        }
        let written = syntax.map(|expr| Argument::positional(expr.clone()));
        let names = argument_names(&written);
        let mut trials = CallTrials::default();
        let mut arguments = [trials.bind_argument(self, index, syntax[index]), value.clone()];
        arguments.swap(0, index);
        for tier in tiers {
            let mut applicable = trials.applicable_members(self, &tier, &arguments, &names, &[]);
            if applicable.is_empty() {
                continue;
            }
            applicable.retain(|c| !trials.uses_function_type(index, &c.types[index]));
            if applicable.is_empty() {
                self.gate_feature(Feature::InferredDelegateType, syntax[index].span);
                return Some(error_expr());
            }
            let Some(best) = trials.best_candidate(self, &applicable, &arguments) else {
                let member = |method: &MethodSymbol| {
                    let declaring = self.operator_declaring_type(owner, method);
                    qualified_method_with_modes(&declaring, &format!("operator {}", operator_symbol(operator)), method)
                };
                let kind = DiagnosticKind::AmbiguousOperatorMembers {
                    first: member(applicable[0].method),
                    second: member(applicable[1].method),
                };
                let at = self.callback_operators.partition_point(|s| s.start < syntax[0].span.end);
                let token = self.callback_operators.get(at).filter(|s| s.end <= syntax[1].span.start);
                self.report(Diagnostic::new(kind, token.copied().unwrap_or(span)));
                return Some(error_expr());
            };
            let chosen = applicable.swap_remove(best);
            let Some(method) = trials.bind_chosen(self, name, chosen, &mut arguments, &names) else {
                return Some(error_expr());
            };
            let declaring_type = self.operator_declaring_type(owner, &method);
            let declaring_instantiation = self.chosen_declaring_instantiation(&declaring_type, &method, None);
            let reference = MethodReference {
                declaring_type,
                declaring_instantiation,
                name: name.into(),
                parameters: method.parameters,
                return_type: method.return_type,
                is_static: true,
                is_vararg: false,
                instantiation: None,
            };
            let converted = arguments.into_iter().zip(&reference.parameters).map(|(arg, param)| {
                self.check_assignable(&arg, param, span);
                self.convert(arg, param)
            }).collect();
            return Some(BoundExpr {
                ty: reference.return_type.clone(),
                kind: BoundExprKind::Call {
                    callee: Box::new(error_expr()),
                    arguments: converted,
                    method: Some(reference),
                },
            });
        }
        None
    }

    /// Bind the operand once. A conversion error makes the operator
    /// inapplicable (ECMA-334 4th ed 14.12, The null coalescing operator).
    /// Keep independent errors at their own locations.
    pub(super) fn coalescing_callback(
        &mut self,
        syntax: &Expr,
        target: &TypeSymbol,
    ) -> Option<BoundExpr> {
        let value = without_parentheses(syntax);
        if matches!(value.kind, ExprKind::Lambda { .. })
            && self.tuple_inferred_delegate(value, target, None)
        {
            return Some(error_expr());
        }
        let before = self.diagnostics.len();
        let bound = self.bind_target_typed(value, target)?;
        if !bound.ty.is_error()
            && !self.diagnostics[before..].iter().any(|d| d.severity() == Severity::Error)
        {
            return Some(bound);
        }
        let mut errors = self.diagnostics.split_off(before);
        errors.retain(|d| match d.kind {
            DiagnosticKind::FeatureNotInThisBuild { .. }
            | DiagnosticKind::FeatureRequiresLaterVersion { .. }
            | DiagnosticKind::LocalShadowsEnclosing { .. }
            | DiagnosticKind::DuplicateParameterName { .. } => true,
            DiagnosticKind::NameNotFound { .. }
            | DiagnosticKind::MemberNotFound { .. }
            | DiagnosticKind::TypeNotFound { .. } => !callback_contains(value, d.span),
            _ => false,
        });
        self.diagnostics.extend(errors);
        (self.diagnostics.len() > before).then(error_expr)
    }

    /// A function type can supply a tuple element even when its target
    /// is a base class of the delegate (C# 10.0 proposal, Lambda
    /// improvements, Conversions). Keep that candidate in lookup.
    pub(super) fn tuple_inferred_delegate(
        &mut self,
        syntax: &Expr,
        target: &TypeSymbol,
        group: Option<&BoundExpr>,
    ) -> bool {
        if self.language_version < LanguageVersion::CSharp10 || !function_type_target(target) {
            return false;
        }
        let inferred = match group {
            Some(value) => self.group_signature(value).is_some(),
            None => matches!(self.probe_conversion(syntax, target), Conversion::FunctionType(_)),
        };
        if inferred {
            self.gate_feature(Feature::InferredDelegateType, syntax.span);
        }
        inferred
    }

    fn tuple_conversion_error(
        &mut self,
        value: &Expr,
        target: &TypeSymbol,
        index: usize,
    ) -> Vec<Diagnostic> {
        let before = self.diagnostics.len();
        let from = self.with_call_probe(|binder| binder.tuple_argument_display(value));
        // Report a failed name lookup in an ordinary element at that
        // element. Only a failed conversion belongs to the whole tuple.
        let mut errors = self.diagnostics.split_off(before);
        errors.retain(|d| d.severity() == Severity::Error);
        if errors.is_empty() {
            errors.push(Diagnostic::new(
                DiagnosticKind::ArgumentConversion {
                    index: index as u32 + 1,
                    from,
                    to: self.tuple_target_display(target, false),
                },
                without_parentheses(value).span,
            ));
        }
        errors
    }

    /// Describe the tuple before conversion. Looking up the other elements
    /// for a diagnostic must not record a capture or change a local's scope.
    pub(crate) fn callback_tuple_display(&mut self, expr: &Expr) -> Box<str> {
        let before = self.diagnostics.len();
        let name = self.with_call_probe(|binder| binder.tuple_argument_display(expr));
        self.diagnostics.truncate(before);
        name
    }

    fn tuple_argument_display(&mut self, expr: &Expr) -> Box<str> {
        let element = without_parentheses(expr);
        match &element.kind {
            ExprKind::AnonymousMethod { .. } => "anonymous method".into(),
            ExprKind::Lambda { .. } => "lambda expression".into(),
            ExprKind::ObjectCreation { target: None, arguments, .. } => {
                let names: Vec<_> = arguments.iter()
                    .map(|a| self.tuple_argument_display(&a.value))
                    .collect();
                format!("new({})", names.join(", ")).into()
            }
            ExprKind::Tuple { elements } => {
                let names: Vec<_> = elements.iter()
                    .map(|e| self.tuple_argument_display(&e.value))
                    .collect();
                format!("({})", names.join(", ")).into()
            }
            ExprKind::DefaultValue(None) => "default".into(),
            _ => {
                let bound = self.bind_convertible(element);
                if matches!(bound.kind, BoundExprKind::MethodGroup { .. }) {
                    "method group".into()
                } else {
                    argument_display(&bound.ty)
                }
            }
        }
    }

    /// A trial shares the declaration model and type table with the enclosing
    /// body. Undo its changes to local scopes, capture records and warning
    /// inputs. The caller extracts any diagnostics before the next trial.
    fn with_call_probe<T>(&mut self, bind: impl FnOnce(&mut Self) -> T) -> T {
        macro_rules! restore {
            ($($field:ident),* $(,)?) => {{
                $(let $field = self.$field.clone();)*
                let value = bind(self);
                $(self.$field = $field;)*
                value
            }};
        }

        let functions = self.method_local_functions.len();
        let constructor = self.struct_constructor.take();
        let callback_scopes = core::mem::take(&mut self.callback_scopes);
        let anonymous_sites = core::mem::take(&mut self.anonymous_sites);
        let chain_reads = self.chain_reads.take();
        let exact_return = self.nested_trials.as_mut().and_then(|t| t.exact_return.take());
        let result = restore!(
            delegate_operand_span,
            compound_delegate_target,
            unresolved_constant_reads,
            reported_constant_cycles,
            fixed_addresses,
            scopes,
            for_declarators,
            output_declarations,
            simple_names,
            label_scopes,
            scope_ids,
            next_scope_id,
            scope_spans,
            scope_parents,
            method_body_scopes,
            lambda_frames,
            local_functions,
            duplicate_local_functions,
            next_local_function_id,
            converted_local_functions,
            lambda_captured_local_functions,
            function_scopes,
            scopes_declaring_names,
            merged_scopes,
            method_root,
            type_parameters_in_scope,
            constraint_checks_in_progress,
            resolving_type_header,
            access_from_enclosing_type,
            current_type,
            current_method,
            body_statement_contexts,
            body_initializer_statements,
            file_context_base,
            imported_namespaces,
            aliases,
            imported_static_types,
            case_label_uses,
            catch_uses,
            constant_declaration_spans,
            conditional_receivers,
            conditional_receiver_span,
            checked_context,
            unchecked_context,
            loop_depth,
            switch_depth,
            switch_governing_type,
            nullable_context,
            local_initializer_target,
            constraint_report,
            stackalloc_csharp73_positions,
            catch_depth,
            filter_depth,
            finally_depth,
            lock_depth,
            finally_floor,
            readonly_receiver,
            returns_readonly_ref,
            input_indexer,
            input_sites,
            volatile_read,
            buffer_initializer,
            compound_indexer,
            defined_symbols,
            field_reads,
            field_writes,
            fields_with_errors,
            in_field_initializer,
            in_constructor_initializer,
            in_nameof,
            naming_member,
            subscription_target,
            address_place,
            property_place,
        );
        self.method_local_functions.truncate(functions);
        self.struct_constructor = constructor;
        self.callback_scopes = callback_scopes;
        self.anonymous_sites = anonymous_sites;
        self.chain_reads = chain_reads;
        if let Some(trials) = &mut self.nested_trials {
            trials.exact_return = exact_return;
        }
        result
    }
}
