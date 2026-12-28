//! Method type inference from C# 3 onward (C# 3.0 spec, 7.4.2, Type inference).

use super::arguments::{LambdaInputs, is_inferred_delegate_type};
use super::{
    Binder, BoundExprKind, InferenceArguments, Judged, LanguageVersion, MethodSymbol, own_type, supplies_natural_type,
    tuple_expression_elements, tuple_expression_type, tuple_parameter_elements,
};
use crate::conversion::{array_interface, nullable_underlying};
use crate::infer::involves;
use crate::special::SpecialType;
use crate::symbols::{Variance, definition_symbol, substitute};
use crate::types::{TypeArguments, TypeParameterSymbol, TypeSymbol};
use alloc::{boxed::Box, vec::Vec};

mod function_bounds;
use function_bounds::fix_function_bounds;

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundKind {
    Exact,
    Lower,
    Upper,
    Function,
}

use BoundKind::{Exact, Lower, Upper};

struct InferenceState<'a> {
    binder: &'a Binder,
    variables: &'a [TypeParameterSymbol],
    bounds: Vec<Vec<(BoundKind, TypeSymbol)>>,
    pending: Vec<OutputInference>,
}

enum OutputSource {
    Lambda(Vec<TypeSymbol>),
    Group(TypeSymbol),
}

struct OutputInference {
    index: usize,
    source: OutputSource,
    result: TypeSymbol,
    inputs: Vec<usize>,
    outputs: Vec<usize>,
}

/// The delegate supplies only input types. Each contributes a lower bound,
/// and every variable is fixed from those bounds (C# 3.0 spec, 7.4.2.12,
/// Type inference for conversion of method groups).
pub(super) fn infer_delegate_inputs(
    binder: &Binder,
    method: &MethodSymbol,
    inputs: &[TypeSymbol],
) -> Option<Vec<TypeSymbol>> {
    let mut state = InferenceState::new(binder, &method.type_parameters);
    for (input, parameter) in inputs.iter().zip(&method.parameters) {
        match (input, parameter) {
            (TypeSymbol::ByRef(from), TypeSymbol::ByRef(to)) => state.relate_bound(from, to, Lower),
            _ => state.relate_bound(input, parameter, Lower),
        }
    }
    state.bounds.iter().map(|bounds| fix_variable(binder, bounds)).collect()
}

/// Check the receiver before a delegate supplies the other inputs.
/// Type parameters that occur only in those inputs can wait for the
/// full inference (C# 3.0 spec, 7.4.2.12, Type inference for conversion
/// of method groups).
pub(super) fn inferred_receiver_parameter(
    binder: &Binder,
    method: &MethodSymbol,
    receiver: &TypeSymbol,
) -> Option<TypeSymbol> {
    let parameter = method.parameters.first()?;
    let variables: Vec<_> = method.type_parameters.iter()
        .filter(|p| involves(parameter, core::slice::from_ref(*p)))
        .cloned()
        .collect();
    if variables.is_empty() {
        return Some(parameter.clone());
    }
    let mut state = InferenceState::new(binder, &variables);
    match parameter {
        TypeSymbol::ByRef(inner) => state.relate_bound(receiver, inner, Exact),
        _ => state.relate_bound(receiver, parameter, Lower),
    }
    let arguments = state.bounds.iter().map(|bounds| fix_variable(binder, bounds))
        .collect::<Option<Vec<_>>>()?;
    Some(substitute(parameter, &variables, &arguments))
}

/// An argument without a modifier gives an input parameter a value, so it bounds the element type
/// (ECMA-334 7th ed 12.6.3.2, The first phase). An extension call's receiver has its own rule.
fn input_target<'p>(
    method: &MethodSymbol,
    call: &InferenceArguments<'_>,
    index: usize,
    slot: usize,
    ty: &'p TypeSymbol,
) -> &'p TypeSymbol {
    let value = call.types.get(index).is_some_and(|argument| !matches!(argument, TypeSymbol::ByRef(_)))
        && !call.inferred_out.contains(&index);
    match ty {
        TypeSymbol::ByRef(element)
            if value
                && method.parameter_mode(slot) == Some(crate::symbols::ParameterMode::In)
                && !(index == 0 && call.trials.is_extension()) => element,
        _ => ty,
    }
}

pub(super) fn infer_call(
    binder: &Binder,
    method: &MethodSymbol,
    call: &InferenceArguments<'_>,
    mapping: Option<&[Option<usize>]>,
    normal: bool,
) -> Option<Vec<TypeSymbol>> {
    let count = call.types.len();
    if normal {
        if count > method.parameters.len()
            || (method.is_params && mapping.is_some_and(|m| m.last() == Some(&None)))
            || (mapping.is_none() && !method.accepts_normal_count(count))
        {
            return None;
        }
    } else if !method.accepts_expanded_count(count) {
        return None;
    }
    let mut state = InferenceState::new(binder, &method.type_parameters);
    if let Some(filled) = mapping {
        let mapped = Judged::mapped(method, filled, count, normal);
        if mapped.types.len() != count {
            return None;
        }
        state.first_phase(call, mapped.types.iter().enumerate().map(|(index, ty)| {
            input_target(method, call, index, mapped.parameter_order[index], ty)
        }));
    } else if normal {
        state.first_phase(call, method.parameters.iter().enumerate().map(|(index, ty)| {
            input_target(method, call, index, index, ty)
        }));
    } else {
        let (TypeSymbol::Array { element, rank: 1 }, fixed) = method.parameters.split_last()? else {
            return None;
        };
        let fixed = fixed.iter().enumerate().map(|(index, ty)| input_target(method, call, index, index, ty));
        state.first_phase(call, fixed.chain(core::iter::repeat(element.as_ref())));
    }
    let types = state.second_phase(call)?;
    // The single set of bounds can suggest a conversion for a reference
    // or output argument. The argument must have the identical type
    // (C# 3.0 spec, 7.4.3.1, Applicable function member). Keep CS0411
    // when the inferred substitution cannot meet that requirement.
    if binder.language_version == LanguageVersion::CSharp3
        && call.types.iter().zip(&method.parameters).enumerate().any(|(index, (arg, param))| {
            !call.inferred_out.contains(&index)
                && matches!((arg, param), (TypeSymbol::ByRef(_), TypeSymbol::ByRef(_)))
                && involves(param, state.variables)
                && *arg != substitute(param, state.variables, &types)
        })
    {
        return None;
    }
    Some(types)
}

impl<'a> InferenceState<'a> {
    fn new(binder: &'a Binder, variables: &'a [TypeParameterSymbol]) -> Self {
        Self {
            binder,
            variables,
            bounds: alloc::vec![Vec::new(); variables.len()],
            pending: Vec::new(),
        }
    }

    fn first_phase<'p>(
        &mut self,
        call: &InferenceArguments<'_>,
        parameters: impl Iterator<Item = &'p TypeSymbol>,
    ) {
        for (index, (argument, parameter)) in call.types.iter().zip(parameters).enumerate() {
            if call.inferred_out.contains(&index) {
                continue;
            }
            if (call.trials.pending(index)
                || (call.group_output && matches!(call.arguments[index].kind, BoundExprKind::MethodGroup { .. })))
                && !is_inferred_delegate_type(argument)
            {
                self.add_function(call, index, parameter);
                continue;
            }
            let source = match argument {
                TypeSymbol::ByRef(ty) => ty.as_ref(),
                ty => ty,
            };
            // A typed expression supplies a lower bound (C# 3.0 spec, 7.4.2.6,
            // Output type inferences). Reference and output parameters require
            // exact inference from C# 4 (C# 4.0 spec, 7.5.2.1, The first phase).
            let (target, kind) = match parameter {
                TypeSymbol::ByRef(ty) if self.binder.language_version >= LanguageVersion::CSharp4 => {
                    (ty.as_ref(), Exact)
                }
                TypeSymbol::ByRef(ty) => (ty.as_ref(), Lower),
                ty => (ty, Lower),
            };
            self.relate_argument(source, target, kind);
        }
    }

    /// The bound that an argument's type, or the type of an element of a tuple expression, supplies for `target`. An
    /// expression with no type of its own supplies none.
    fn relate_argument(&mut self, source: &TypeSymbol, target: &TypeSymbol, kind: BoundKind) {
        if let Some(elements) = tuple_expression_elements(source) {
            self.relate_tuple_expression(source, &elements, target, kind);
            return;
        }
        if !supplies_natural_type(source) || source.is_error() || source.is_void() {
            return;
        }
        self.relate_bound(source, target, kind);
    }

    /// A tuple expression offers the types of its elements, one by one, to a tuple type of as many elements, and the type that
    /// they give it to any other parameter. An element without a type offers nothing.
    fn relate_tuple_expression(&mut self, tuple: &TypeSymbol, elements: &[TypeSymbol], target: &TypeSymbol, kind: BoundKind) {
        if let Some(parameters) = tuple_parameter_elements(target, elements.len(), self.binder.language_version) {
            for (element, parameter) in elements.iter().zip(parameters) {
                self.relate_argument(element, parameter, kind);
            }
            return;
        }
        if let Some(own) = tuple_expression_type(tuple) {
            self.relate_bound(&own, target, kind);
        }
    }

    // An expression tree supplies the delegate's result type in C# 3
    // (C# 3.0 spec, 7.4.2.6, Output type inferences). Exact inferences
    // from written parameter types apply only to delegate targets in C# 3
    // and extend to trees in C# 4 (C# 3.0 spec, 7.4.2.7, and C# 4.0 spec,
    // 7.5.2.7, Explicit parameter type inferences).
    fn add_function(&mut self, call: &InferenceArguments<'_>, index: usize, parameter: &TypeSymbol) {
        if !involves(parameter, self.variables) {
            return;
        }
        let version = self.binder.language_version;
        self.function_bound(call, index, parameter);
        let tree = call.trials.anonymous_tree_delegate(index, parameter);
        let Some(invoke) = self.binder.delegate_invoke_signature(tree.unwrap_or(parameter)) else {
            return;
        };
        let parameters = call.trials.lambda_inputs(index);
        let source = match parameters {
            Some(LambdaInputs::Omitted) => OutputSource::Lambda(Vec::new()),
            Some(LambdaInputs::Explicit(types)) if types.len() == invoke.parameters.len() => {
                for (ty, target) in types.iter().zip(&invoke.parameters) {
                    if (tree.is_none() || version >= LanguageVersion::CSharp4) && !ty.is_error() && !ty.is_void() {
                        let target = match target {
                            TypeSymbol::ByRef(inner) => inner.as_ref(),
                            other => other,
                        };
                        self.relate_bound(ty, target, Exact);
                    }
                }
                OutputSource::Lambda(types.clone())
            }
            Some(LambdaInputs::Implicit(n)) if *n == invoke.parameters.len() => {
                OutputSource::Lambda(invoke.parameters.clone())
            }
            None if matches!(call.arguments[index].kind, BoundExprKind::MethodGroup { .. }) => {
                OutputSource::Group(parameter.clone())
            }
            _ => return,
        };
        if self.binder.language_version >= LanguageVersion::CSharp8
            && matches!(invoke.return_type, TypeSymbol::Pointer(_))
        {
            return;
        }
        let occurs = |ty: &TypeSymbol, i| involves(ty, core::slice::from_ref(&self.variables[i]));
        let outputs: Vec<_> = (0..self.variables.len()).filter(|&i| occurs(&invoke.return_type, i)).collect();
        if outputs.is_empty() {
            return;
        }
        // Omitting the list leaves no parameter whose type must be
        // inferred (C# 3.0 spec, 7.4.2.3, Input types).
        let inputs = if matches!(parameters, Some(LambdaInputs::Explicit(_)))
            || (matches!(parameters, Some(LambdaInputs::Omitted)) && version < LanguageVersion::CSharp8)
        {
            Vec::new()
        } else {
            (0..self.variables.len())
                .filter(|&i| invoke.parameters.iter().any(|p| occurs(p, i)))
                .collect()
        };
        self.pending.push(OutputInference { index, source, result: invoke.return_type, inputs, outputs });
    }

    // Collect ready results before fixing, including when the input list
    // is empty. Otherwise a call such as Call(() => 42) would have no
    // bound to fix (C# 3.0 spec, 7.4.2.2, The second phase, and 7.4.2.6,
    // Output type inferences).
    fn second_phase(&mut self, call: &InferenceArguments<'_>) -> Option<Vec<TypeSymbol>> {
        let mut pending = core::mem::take(&mut self.pending);
        if pending.is_empty() {
            return self.bounds.iter().map(|bounds| fix_variable(self.binder, bounds)).collect();
        }
        let mut types: Vec<_> = self.variables.iter().cloned().map(|p| TypeSymbol::Parameter(p.into())).collect();
        let mut fixed = alloc::vec![false; types.len()];
        while fixed.contains(&false) {
            pending.retain(|job| job.outputs.iter().any(|&i| !fixed[i]));
            let mut waiting = false;
            for job in pending.extract_if(.., |job| job.inputs.iter().all(|&i| fixed[i])) {
                let result = match job.source {
                    OutputSource::Lambda(inputs) => {
                        let inputs = inputs.iter().map(|p| substitute(p, self.variables, &types)).collect();
                        let Some(result) = call.trials.output_type(job.index, inputs) else {
                            waiting = true;
                            continue;
                        };
                        result
                    }
                    OutputSource::Group(delegate) => {
                        let delegate = substitute(&delegate, self.variables, &types);
                        self.binder.method_group_output(&call.arguments[job.index], &delegate)
                    }
                };
                if let Some(source) = result {
                    let target = substitute(&job.result, self.variables, &types);
                    let source = call.trials.inferred_task_output(self.binder, job.index, source, &target);
                    let (source, target) = super::reference_delegates::reference_output_pair(source, target);
                    self.relate_bound(&source, &target, Lower);
                }
            }
            if waiting {
                return None;
            }
            // Each remaining output depends on at least one unfixed input.
            // A direct edge suffices to tell whether a variable depends on
            // another or has a dependent (C# 3.0 spec, 7.4.2.5, Dependence).
            let mut ready: Vec<_> = (0..types.len())
                .filter(|i| !fixed[*i] && !pending.iter().any(|job| job.outputs.contains(i)))
                .collect();
            if ready.is_empty() {
                ready.extend((0..types.len()).filter(|i| {
                    !fixed[*i] && !self.bounds[*i].is_empty() && pending.iter().any(|job| job.inputs.contains(i))
                }));
            }
            if ready.is_empty() {
                return None;
            }
            for i in ready {
                types[i] = fix_variable(self.binder, &self.bounds[i])?;
                fixed[i] = true;
            }
        }
        Some(types)
    }

    fn relate_bound(&mut self, source: &TypeSymbol, target: &TypeSymbol, kind: BoundKind) {
        if let TypeSymbol::Parameter(p) = target {
            if let Some(slot) = self.variables.iter().position(|v| v == p.as_ref()) {
                // C# 3.0 spec, 7.4.2.8, Exact inferences, and 7.4.2.9,
                // Lower-bound inferences, add to the same set of bounds.
                let kind = if self.binder.language_version == LanguageVersion::CSharp3 {
                    Lower
                } else {
                    kind
                };
                let bounds = &mut self.bounds[slot];
                // Two tuple types that differ in element names alone are one bound, with the names that both have.
                match bounds.iter_mut().find(|(k, ty)| *k == kind && ty == source) {
                    Some((_, same)) => *same = same.merge_tuple_names(source),
                    None => bounds.push((kind, source.clone())),
                }
            }
            return;
        }
        if !involves(target, self.variables) {
            return;
        }
        // The cases in ECMA-334 7th ed 12.6.3.9, Exact inferences, and
        // 12.6.3.10, Lower-bound inferences, do not descend into pointers.
        if self.binder.language_version >= LanguageVersion::CSharp8
            && let (TypeSymbol::Pointer(from), TypeSymbol::Pointer(to)) = (source, target)
        {
            self.relate_bound(from, to, Exact);
            return;
        }
        if let Some(to) = nullable_underlying(target) {
            self.relate_nullable_bound(source, to, kind);
            return;
        }
        if matches!(source, TypeSymbol::Array { .. }) || matches!(target, TypeSymbol::Array { .. }) {
            self.relate_array_bound(source, target, kind);
            return;
        }
        self.relate_constructed_bound(source, target, kind);
    }

    fn relate_nullable_bound(&mut self, source: &TypeSymbol, to: &TypeSymbol, kind: BoundKind) {
        let version = self.binder.language_version;
        let underlying = nullable_underlying(source);
        if version == LanguageVersion::CSharp3 && kind == Lower {
            // Nullable<T> must be unique (C# 3.0 spec, 7.4.2.9, Lower-bound
            // inferences). Each numeric widening also reaches another nullable
            // type (6.1.2, Implicit numeric conversions, and 6.1.4, Implicit
            // nullable conversions).
            let from = underlying.unwrap_or(source);
            if self.binder.satisfies_value_type_constraint(from)
                && !matches!(from, TypeSymbol::Special(s) if s.is_integral() || *s == SpecialType::Single)
            {
                self.relate_bound(from, to, Exact);
            }
        } else if let Some(from) = underlying {
            // ECMA-334 5th ed 12.6.3.10, Lower-bound inferences, allows
            // widening between the underlying types of two nullable types.
            let nested = if kind == Lower && version >= LanguageVersion::CSharp5 {
                Lower
            } else {
                Exact
            };
            self.relate_bound(from, to, nested);
        }
    }

    fn relate_array_bound(&mut self, source: &TypeSymbol, target: &TypeSymbol, kind: BoundKind) {
        use TypeSymbol::Array;
        let (from, to) = match (source, target) {
            (Array { element: a, rank: r }, Array { element: b, rank: s }) if r == s => {
                (a.as_ref(), b.as_ref())
            }
            (Array { element, rank: 1 }, other) if kind == Lower => {
                let Some(to) = vector_interface_element(self.binder, other) else { return };
                (element.as_ref(), to)
            }
            (other, Array { element, rank: 1 }) if kind == Upper => {
                let Some(from) = vector_interface_element(self.binder, other) else { return };
                (from, element.as_ref())
            }
            _ => return,
        };
        let nested = if kind != Exact && self.binder.satisfies_reference_type_constraint(from) {
            kind
        } else {
            Exact
        };
        self.relate_bound(from, to, nested);
    }

    fn relate_constructed_bound(&mut self, source: &TypeSymbol, target: &TypeSymbol, kind: BoundKind) {
        // Upper-bound inference looks for the source definition among the
        // target's bases (C# 4.0 spec, 7.5.2.10, Upper-bound inferences).
        let (pattern, root) = if kind == Upper { (source, target) } else { (target, source) };
        let TypeSymbol::Instantiation { definition, arguments } = pattern else {
            return;
        };
        let inherited;
        let related = match root {
            TypeSymbol::Instantiation { definition: name, arguments: args }
                if name == definition && args.len() == arguments.len() => args,
            _ if kind == Exact => return,
            _ => {
                let Some(found) = unique_construction(self.binder, root, definition, arguments.len()) else {
                    return;
                };
                inherited = found;
                &inherited
            }
        };
        let (sources, targets) = if kind == Upper {
            (arguments, related)
        } else {
            (related, arguments)
        };
        let info = (kind != Exact && self.binder.language_version >= LanguageVersion::CSharp4)
            .then(|| self.binder.model().get_by_symbol(&definition_symbol(definition, arguments.len())))
            .flatten();
        for (index, (from, to)) in sources.iter().zip(targets.iter()).enumerate() {
            // A contravariant component reverses the direction only when the
            // argument is known to be a reference type (C# 4.0 spec, 7.5.2.9,
            // Lower-bound inferences, and 7.5.2.10, Upper-bound inferences).
            let variance = info.as_ref().and_then(|ty| ty.type_parameter_variance.get(index));
            let nested = match variance {
                Some(Variance::Covariant) if self.binder.satisfies_reference_type_constraint(from) => kind,
                Some(Variance::Contravariant) if self.binder.satisfies_reference_type_constraint(from) => {
                    if kind == Upper { Lower } else { Upper }
                }
                _ => Exact,
            };
            self.relate_bound(from, to, nested);
        }
    }
}

fn vector_interface_element<'a>(binder: &Binder, ty: &'a TypeSymbol) -> Option<&'a TypeSymbol> {
    if let TypeSymbol::Instantiation { definition, arguments } = ty
        && let [element] = arguments.as_ref()
        && array_interface(binder.model(), definition, binder.language_version)
    {
        return Some(element);
    }
    None
}

/// Two paths to the same construction supply one inference. Distinct
/// constructions supply none (C# 3.0 spec, 7.4.2.9, Lower-bound inferences).
fn unique_construction(
    binder: &Binder,
    root: &TypeSymbol,
    name: &[Box<str>],
    arity: usize,
) -> Option<TypeArguments> {
    let mut found = None;
    let mut pending = alloc::vec![(root.clone(), None::<usize>)];
    let mut visited: Vec<(TypeSymbol, Option<usize>)> = Vec::new();
    while let Some((ty, parent)) = pending.pop() {
        if visited.iter().any(|(seen, _)| *seen == ty) {
            continue;
        }
        if let TypeSymbol::Instantiation { definition, arguments } = &ty {
            if definition.as_ref() == name && arguments.len() == arity {
                if found.as_ref().is_some_and(|first| first != arguments) {
                    return None;
                }
                found = Some(arguments.clone());
                continue;
            }
            // A malformed base can revisit a declaration with ever larger
            // arguments. Comparing full types alone cannot stop that cycle.
            let mut ancestor = parent;
            while let Some(i) = ancestor {
                let (base, next) = &visited[i];
                if matches!(base, TypeSymbol::Instantiation { definition: d, arguments: a }
                    if d == definition && a.len() == arguments.len())
                {
                    return None;
                }
                ancestor = *next;
            }
        }
        let index = visited.len();
        let mut enqueue = |base: &TypeSymbol| pending.push((base.clone(), Some(index)));
        if let Some(constraints) = binder.constraints_of_type_parameter(&ty) {
            constraints.types.iter().for_each(enqueue);
        } else if let Some(info) = binder.model().get_by_symbol(&ty) {
            if let Some(base) = &info.base {
                enqueue(base);
            }
            info.bases.iter().for_each(enqueue);
        }
        visited.push((ty, parent));
    }
    found
}

// Each typed expression supplies a lower bound for one fresh
// variable (C# 3.0 spec, 7.4.2.13, Finding the best common type of a
// set of expressions). Fix it with the same conversions as a method
// type variable at this language version.
pub(super) fn common_type<'a>(
    binder: &Binder,
    types: impl Iterator<Item = &'a TypeSymbol>,
) -> Option<TypeSymbol> {
    let mut bounds: Vec<(BoundKind, TypeSymbol)> = Vec::new();
    for ty in types {
        // A tuple expression offers the tuple type its elements give it; `null` and an
        // expression with no type of its own offer none.
        let Some(ty) = own_type(ty) else { continue };
        if ty.is_error() || ty.is_void() {
            continue;
        }
        // Two tuple types that differ in element names alone are one candidate, with the names that both have.
        match bounds.iter_mut().find(|(_, bound)| *bound == ty) {
            Some((_, same)) => *same = same.merge_tuple_names(&ty),
            None => bounds.push((Lower, ty)),
        }
    }
    fix_variable(binder, &bounds)
}

fn fix_variable(binder: &Binder, bounds: &[(BoundKind, TypeSymbol)]) -> Option<TypeSymbol> {
    if let Some(fixed) = fix_function_bounds(binder, bounds) { return fixed; }
    if let [(_, ty)] = bounds {
        return Some(ty.clone());
    }
    let converts = |from: &TypeSymbol, to: &TypeSymbol| {
        if binder.language_version == LanguageVersion::CSharp3 {
            binder.standard_implicit_conversion(from, to)
        } else {
            binder.converts(from, to)
        }
    };
    let mut candidates = Vec::new();
    for (_, ty) in bounds {
        if !candidates.contains(&ty)
            && bounds.iter().all(|(kind, bound)| match kind {
                Exact => bound == ty,
                Lower | BoundKind::Function => converts(bound, ty),
                Upper => converts(ty, bound),
            })
        {
            candidates.push(ty);
        }
    }
    // C# 3.0 spec, 7.4.2.10, Fixing, selects the candidate that converts
    // to every other survivor. ECMA-334 5th ed 12.6.3.12, Fixing, reverses
    // that test.
    let mut winners = candidates.iter().copied().filter(|ty| {
        candidates.iter().all(|other| {
            if binder.language_version >= LanguageVersion::CSharp5 {
                converts(other, ty)
            } else {
                converts(ty, other)
            }
        })
    });
    let winner = winners.next()?;
    if winners.next().is_some() {
        return None;
    }
    // An exact bound and a lower one can be one type with other element names: the type keeps the names that all have.
    Some(bounds.iter().filter(|(_, bound)| bound == winner).fold(winner.clone(), |ty, (_, bound)| ty.merge_tuple_names(bound)))
}
